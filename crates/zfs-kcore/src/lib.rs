//! zfs-kcore: the kernel-side entry into the core crates.
//!
//! Built as a `staticlib` with `-Zbuild-std=core,alloc` against the
//! kernel's own target spec and linked into `zfs_rs.ko` (see
//! `kmod/Makefile` and docs/kmod-vfs.md). Exposes the `zfsrs_*` C ABI the
//! VFS shim calls; memory and panics are routed back to the shim through
//! `kalloc`. All functions are process-context and may sleep.

#![deny(clippy::disallowed_methods, clippy::disallowed_macros)]
#![no_std]

extern crate alloc;

mod kalloc;

use alloc::boxed::Box;
use alloc::string::String;

use zfs_alloc::{SortedMap, TryCollect, TryString, TryVec, try_box, try_vec};
use core::ffi::{CStr, c_char, c_int, c_void};

use zfs_dmu::{Objset, dsl};
use zfs_ondisk::label;
use zfs_spa::{Spa, SpaError, TopVdev, Vdev};
use zfs_zpl::{Zpl, ZplError};

const EIO: c_int = 5;
const ENOENT: c_int = 2;
const ENOTDIR: c_int = 20;
const EINVAL: c_int = 22;
const ENXIO: c_int = 6;
const ENOMEM: c_int = 12;

type ReadFn = unsafe extern "C" fn(dev: *mut c_void, off: u64, buf: *mut u8, len: usize) -> c_int;
type EmitFn = unsafe extern "C" fn(ctx: *mut c_void, name: *const u8, len: c_int, obj: u64, dtype: u8) -> c_int;

/// One candidate block device the shim has opened. `handle` is opaque to
/// us (a `struct file *`); `read` is the shim's uniform reader.
#[repr(C)]
pub struct ZfsrsDev {
    handle: *mut c_void,
    size: u64,
}

/// A leaf vdev backed by one shim device. Copyable (just a handle + fn
/// pointer); the shim owns device lifetimes and closes them on unmount.
#[derive(Clone, Copy)]
struct KVdev {
    handle: *mut c_void,
    read: ReadFn,
}

unsafe impl Send for KVdev {}
unsafe impl Sync for KVdev {}

impl Vdev for KVdev {
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), SpaError> {
        // A null handle is a missing/absent device (e.g. a raidz child not
        // supplied); report I/O failure so raidz can reconstruct it.
        if self.handle.is_null() {
            return Err(SpaError::Io { offset, len: buf.len() });
        }
        let ret = unsafe { (self.read)(self.handle, offset, buf.as_mut_ptr(), buf.len()) };
        if ret != 0 {
            return Err(SpaError::Io { offset, len: buf.len() });
        }
        Ok(())
    }
}

/// One mounted filesystem, handed to C as an opaque pointer.
pub struct ZfsrsFs {
    /// Leaked so `zpl` can borrow it for 'static; reboxed in `umount`.
    spa: *mut Spa<KVdev>,
    zpl: Zpl<'static, KVdev>,
    /// Total pool bytes (sum of top-level vdev asizes) and the mounted
    /// dataset's referenced bytes, for statfs.
    total_bytes: u64,
    referenced_bytes: u64,
}

/// Sum of the top-level vdev asizes in a pool config.
fn pool_asize(config: &zfs_ondisk::nvlist::NvList) -> u64 {
    let Some(tree) = config.get_list("vdev_tree") else { return 0 };
    match tree.get_list_array("children") {
        Some(children) => children.iter().filter_map(|c| c.get_u64("asize")).sum(),
        None => tree.get_u64("asize").unwrap_or(0),
    }
}

fn errno_zpl(e: &ZplError) -> c_int {
    match e {
        ZplError::NotFound => -ENOENT,
        ZplError::NotADirectory => -ENOTDIR,
        _ => -EIO,
    }
}

/// Mount `dataset` (path relative to the pool: "" or "data/sub") from a set
/// of candidate devices. The pool's members are matched to `devs` by the
/// leaf guids in the config, exactly like a userspace `zpool import` scan,
/// so the device order and the config's original paths don't matter.
/// Returns null and sets `*errp` on failure.
///
/// # Safety
/// `devs` points to `ndevs` valid entries; `read_fn` is valid for each
/// `handle` for the mount lifetime; `dataset` is NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_mount(
    devs: *const ZfsrsDev,
    ndevs: usize,
    read_fn: ReadFn,
    dataset: *const c_char,
    errp: *mut c_int,
) -> *mut ZfsrsFs {
    use zfs_spa::config::{LeafSpec, TopSpec};

    let err = |e: c_int| -> *mut ZfsrsFs {
        unsafe { *errp = -e };
        core::ptr::null_mut()
    };
    let Ok(dataset) = unsafe { CStr::from_ptr(dataset) }.to_str() else {
        return err(EINVAL);
    };
    if devs.is_null() || ndevs == 0 {
        return err(EINVAL);
    }
    let devs = unsafe { core::slice::from_raw_parts(devs, ndevs) };

    // Read each device's labels: map leaf guid -> KVdev, and track the
    // best uberblock + its config across all devices.
    let mut by_guid: SortedMap<u64, KVdev> = SortedMap::new();
    let mut best: Option<(zfs_ondisk::nvlist::NvList, zfs_ondisk::uberblock::Uberblock)> = None;
    let Ok(mut buf) = try_vec![0u8; label::LABEL_SIZE as usize] else { return err(ENOMEM) };
    for dev in devs {
        let vdev = KVdev { handle: dev.handle, read: read_fn };
        let mut this_guid = None;
        for (index, offset) in label::label_offsets(dev.size).into_iter().enumerate() {
            if vdev.read(offset, &mut buf).is_err() {
                continue;
            }
            let Ok(parsed) = label::parse_label(&buf, index, offset) else {
                continue;
            };
            this_guid = this_guid.or_else(|| parsed.config.get_u64("guid"));
            if let Some(slot) = parsed.best_uberblock()
                && best.as_ref().is_none_or(|(_, b)| b.txg < slot.uberblock.txg)
            {
                best = Some((parsed.config.clone(), slot.uberblock.clone()));
            }
        }
        if let Some(g) = this_guid
            && by_guid.try_insert(g, vdev).is_err()
        {
            return err(ENOMEM);
        }
    }
    let Some((pool_config, ub)) = best else { return err(EIO) };
    let Some(pool_name) = pool_config.get_str("name") else { return err(EIO) };
    let Ok(pool_name) = String::try_from_str(pool_name) else { return err(ENOMEM) };

    // Assemble the vdev tree, resolving each leaf to its opened device.
    let Some(tree) = pool_config.get_list("vdev_tree") else { return err(EIO) };
    let Ok(specs) = zfs_spa::config::parse_vdev_tree(tree) else { return err(EIO) };
    let open_leaf = |l: &LeafSpec| by_guid.get(&l.guid).copied();
    let assemble = || -> core::result::Result<_, c_int> {
        let mut tops = alloc::vec::Vec::try_with_cap(specs.len()).map_err(|_| ENOMEM)?;
        for entry in &specs {
            let top = match &entry.spec {
                TopSpec::Leaf(l) => TopVdev::Leaf(open_leaf(l).ok_or(ENXIO)?),
                TopSpec::Mirror { children } => {
                    let avail = children
                        .iter()
                        .filter_map(open_leaf)
                        .try_collect_vec()
                        .map_err(|_| ENOMEM)?;
                    if avail.is_empty() {
                        return Err(ENXIO);
                    }
                    TopVdev::Mirror(avail)
                }
                TopSpec::Raidz { children, nparity, ashift } => {
                    // Missing children become null-handle placeholders so a
                    // degraded read can reconstruct them from parity;
                    // raidz_read fails cleanly if too many are absent.
                    let kids = children
                        .iter()
                        .map(|c| {
                            open_leaf(c).unwrap_or(KVdev {
                                handle: core::ptr::null_mut(),
                                read: read_fn,
                            })
                        })
                        .try_collect_vec()
                        .map_err(|_| ENOMEM)?;
                    TopVdev::Raidz { children: kids, nparity: *nparity, ashift: *ashift }
                }
            };
            tops.try_push(top).map_err(|_| ENOMEM)?;
        }
        Ok(tops)
    };
    let tops = match assemble() {
        Ok(t) => t,
        Err(e) => return err(e),
    };

    let spa = match try_box(Spa::from_tops(tops)) {
        Ok(b) => alloc::boxed::Box::leak(b),
        Err(_) => return err(ENOMEM),
    };
    let spa_ptr = spa as *mut Spa<KVdev>;
    let spa: &'static Spa<KVdev> = unsafe { &*spa_ptr };

    let fs = (|| -> Result<ZfsrsFs, c_int> {
        // `dataset@snapshot` mounts a snapshot read-only.
        let (ds_name, snap) = match dataset.split_once('@') {
            Some((d, s)) => (d, Some(s)),
            None => (dataset, None),
        };
        let mos = Objset::open(spa, &ub.rootbp).map_err(|_| EIO)?;
        let all = dsl::list_datasets(&mos, &pool_name).map_err(|_| EIO)?;
        let entry = all
            .iter()
            .find(|d| {
                let rel = d
                    .name
                    .strip_prefix(pool_name.as_str())
                    .map(|s| s.trim_start_matches('/'))
                    .unwrap_or(&d.name);
                d.name == ds_name || rel == ds_name
            })
            .ok_or(ENOENT)?;
        let head = entry.head.as_ref().ok_or(ENOENT)?;
        let (bp, referenced_bytes) = match snap {
            None => (head.bp.clone(), head.referenced_bytes),
            Some(name) => {
                let snaps = dsl::list_snapshots(&mos, head).map_err(|_| EIO)?;
                let ds = snaps.into_iter().find(|(n, _)| n == name).ok_or(ENOENT)?.1;
                (ds.bp.clone(), ds.referenced_bytes)
            }
        };
        let os = Objset::open(spa, &bp).map_err(|_| EIO)?;
        let zpl = Zpl::open(os).map_err(|e| -errno_zpl(&e))?;
        Ok(ZfsrsFs {
            spa: spa_ptr,
            zpl,
            total_bytes: pool_asize(&pool_config),
            referenced_bytes,
        })
    })();

    match fs {
        Ok(fs) => match try_box(fs) {
            Ok(b) => Box::into_raw(b),
            Err(_) => {
                drop(unsafe { Box::from_raw(spa_ptr) });
                err(ENOMEM)
            }
        },
        Err(e) => {
            drop(unsafe { Box::from_raw(spa_ptr) });
            err(e)
        }
    }
}

/// # Safety
/// `fs` must come from `zfsrs_mount` and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_umount(fs: *mut ZfsrsFs) {
    let fs = unsafe { Box::from_raw(fs) };
    let spa = fs.spa;
    drop(fs); // drops zpl (which borrows the leaked spa) first
    drop(unsafe { Box::from_raw(spa) });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_root_obj(fs: *const ZfsrsFs) -> u64 {
    unsafe { &*fs }.zpl.root_obj
}

/// Approximate space accounting for statfs: pool size and how much the
/// mounted dataset references. Free space treats other datasets' usage as
/// free (we don't read space maps), so it is an upper bound.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_statfs(
    fs: *const ZfsrsFs,
    total: *mut u64,
    used: *mut u64,
) {
    let fs = unsafe { &*fs };
    unsafe {
        *total = fs.total_bytes;
        *used = fs.referenced_bytes.min(fs.total_bytes);
    }
}

/// Mirrors `struct zfsrs_attr` in the shim.
#[repr(C)]
pub struct ZfsrsAttr {
    pub mode: u64,
    pub size: u64,
    pub uid: u64,
    pub gid: u64,
    pub nlink: u64,
    pub mtime_sec: u64,
    pub mtime_nsec: u64,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_stat(fs: *const ZfsrsFs, obj: u64, out: *mut ZfsrsAttr) -> c_int {
    match unsafe { &*fs }.zpl.stat(obj) {
        Ok(z) => {
            unsafe {
                *out = ZfsrsAttr {
                    mode: z.mode,
                    size: z.size,
                    uid: z.uid,
                    gid: z.gid,
                    nlink: z.links,
                    mtime_sec: z.mtime[0],
                    mtime_nsec: z.mtime[1],
                };
            }
            0
        }
        Err(e) => errno_zpl(&e),
    }
}

/// # Safety
/// `name` must be NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_lookup(
    fs: *const ZfsrsFs,
    dir_obj: u64,
    name: *const c_char,
    out_obj: *mut u64,
) -> c_int {
    let fs = unsafe { &*fs };
    let Ok(name) = unsafe { CStr::from_ptr(name) }.to_str() else {
        return -EINVAL;
    };
    match fs.zpl.lookup(dir_obj, name) {
        Ok((obj, _)) => {
            unsafe { *out_obj = obj };
            0
        }
        Err(e) => errno_zpl(&e),
    }
}

/// Emit every entry of `dir_obj` through `emit`; a nonzero return from
/// `emit` stops the walk (not an error).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_readdir(
    fs: *const ZfsrsFs,
    dir_obj: u64,
    ctx: *mut c_void,
    emit: EmitFn,
) -> c_int {
    let fs = unsafe { &*fs };
    let entries = match fs.zpl.readdir(dir_obj) {
        Ok(entries) => entries,
        Err(e) => return errno_zpl(&e),
    };
    for e in &entries {
        let stop = unsafe {
            emit(ctx, e.name.as_ptr(), e.name.len() as c_int, e.obj, e.ftype.as_dtype())
        };
        if stop != 0 {
            break;
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_read(
    fs: *const ZfsrsFs,
    obj: u64,
    off: u64,
    buf: *mut u8,
    len: usize,
) -> i64 {
    let fs = unsafe { &*fs };
    let buf = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    match fs.zpl.read_at(obj, off, buf) {
        Ok(n) => n as i64,
        Err(e) => errno_zpl(&e) as i64,
    }
}

/// Read a symlink's target into `buf` (not NUL-terminated). Returns the
/// byte length, or a negative errno. `EOVERFLOW` if the target is longer
/// than `len`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_readlink(
    fs: *const ZfsrsFs,
    obj: u64,
    buf: *mut u8,
    len: usize,
) -> i64 {
    const EOVERFLOW: c_int = 75;
    let fs = unsafe { &*fs };
    match fs.zpl.readlink(obj) {
        Ok(target) => {
            if target.len() > len {
                return -EOVERFLOW as i64;
            }
            unsafe { core::ptr::copy_nonoverlapping(target.as_ptr(), buf, target.len()) };
            target.len() as i64
        }
        Err(e) => errno_zpl(&e) as i64,
    }
}

/// Get an extended attribute's value into `buf`. Returns the length,
/// `-ENODATA` if absent, or `-ERANGE` if it doesn't fit (`len == 0`
/// queries the size without copying).
///
/// # Safety
/// `name` is NUL-terminated; `buf` is valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_getxattr(
    fs: *const ZfsrsFs,
    obj: u64,
    name: *const c_char,
    buf: *mut u8,
    len: usize,
) -> i64 {
    const ENODATA: c_int = 61;
    const ERANGE: c_int = 34;
    let fs = unsafe { &*fs };
    let Ok(name) = unsafe { CStr::from_ptr(name) }.to_str() else {
        return -EINVAL as i64;
    };
    match fs.zpl.get_xattr(obj, name) {
        Ok(Some(val)) => {
            if len == 0 {
                return val.len() as i64;
            }
            if val.len() > len {
                return -ERANGE as i64;
            }
            unsafe { core::ptr::copy_nonoverlapping(val.as_ptr(), buf, val.len()) };
            val.len() as i64
        }
        Ok(None) => -ENODATA as i64,
        Err(e) => errno_zpl(&e) as i64,
    }
}

/// List an object's xattr names as NUL-terminated strings into `buf`.
/// Returns the total length, or `-ERANGE` if it doesn't fit (`len == 0`
/// queries the size).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_listxattr(
    fs: *const ZfsrsFs,
    obj: u64,
    buf: *mut u8,
    len: usize,
) -> i64 {
    const ERANGE: c_int = 34;
    let fs = unsafe { &*fs };
    match fs.zpl.list_xattr(obj) {
        Ok(names) => {
            let mut out = alloc::vec::Vec::new();
            for n in names {
                if out.try_extend_from_slice(n.as_bytes()).is_err() || out.try_push(0).is_err() {
                    return -ENOMEM as i64;
                }
            }
            if len == 0 {
                return out.len() as i64;
            }
            if out.len() > len {
                return -ERANGE as i64;
            }
            unsafe { core::ptr::copy_nonoverlapping(out.as_ptr(), buf, out.len()) };
            out.len() as i64
        }
        Err(e) => errno_zpl(&e) as i64,
    }
}

/// Kept for the shim's early-loading sanity print.
#[unsafe(no_mangle)]
pub extern "C" fn zfsrs_core_version() -> c_int {
    1
}
