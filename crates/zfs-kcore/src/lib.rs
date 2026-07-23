//! zfs-kcore: the kernel-side entry into the core crates.
//!
//! Built as a `staticlib` with `-Zbuild-std=core,alloc` against the
//! kernel's own target spec and linked into `zfs_rs.ko` (see
//! `kmod/Makefile` and docs/kmod-vfs.md). Exposes the `zfsrs_*` C ABI the
//! VFS shim calls; memory and panics are routed back to the shim through
//! `kalloc`. All functions are process-context and may sleep.

#![no_std]

extern crate alloc;

mod kalloc;

use alloc::boxed::Box;
use alloc::string::String;
use core::ffi::{CStr, c_char, c_int, c_void};

use zfs_dmu::{Objset, dsl};
use zfs_ondisk::label;
use zfs_spa::{Spa, SpaError, Vdev};
use zfs_zpl::{Zpl, ZplError};

const EIO: c_int = 5;
const ENOENT: c_int = 2;
const ENOTDIR: c_int = 20;
const EINVAL: c_int = 22;
const EOPNOTSUPP: c_int = 95;

type ReadFn = unsafe extern "C" fn(dev: *mut c_void, off: u64, buf: *mut u8, len: usize) -> c_int;
type EmitFn = unsafe extern "C" fn(ctx: *mut c_void, name: *const u8, len: c_int, obj: u64, dtype: u8) -> c_int;

/// The C shim's block device, used as our `Vdev` backend. The shim
/// guarantees `read` is thread-safe and may sleep.
struct KVdev {
    dev: *mut c_void,
    read: ReadFn,
}

unsafe impl Send for KVdev {}
unsafe impl Sync for KVdev {}

impl Vdev for KVdev {
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), SpaError> {
        let ret = unsafe { (self.read)(self.dev, offset, buf.as_mut_ptr(), buf.len()) };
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

/// Mount `dataset` (path relative to the pool: "" or "data/sub") from the
/// device. Returns null and sets `*errp` on failure.
///
/// # Safety
/// `read_fn` must be valid for `dev` for the lifetime of the mount;
/// `dataset` must be a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zfsrs_mount(
    dev: *mut c_void,
    read_fn: ReadFn,
    size: u64,
    dataset: *const c_char,
    errp: *mut c_int,
) -> *mut ZfsrsFs {
    let err = |e: c_int| -> *mut ZfsrsFs {
        unsafe { *errp = -e };
        core::ptr::null_mut()
    };
    let Ok(dataset) = unsafe { CStr::from_ptr(dataset) }.to_str() else {
        return err(EINVAL);
    };

    let vdev = KVdev { dev, read: read_fn };

    // Find the best uberblock + config across all four labels.
    let mut best: Option<(zfs_ondisk::nvlist::NvList, zfs_ondisk::uberblock::Uberblock)> = None;
    let mut buf = alloc::vec![0u8; label::LABEL_SIZE as usize];
    for (index, offset) in label::label_offsets(size).into_iter().enumerate() {
        if vdev.read(offset, &mut buf).is_err() {
            continue;
        }
        let Ok(parsed) = label::parse_label(&buf, index, offset) else {
            continue;
        };
        if let Some(slot) = parsed.best_uberblock()
            && best.as_ref().is_none_or(|(_, b)| b.txg < slot.uberblock.txg)
        {
            best = Some((parsed.config.clone(), slot.uberblock.clone()));
        }
    }
    let Some((pool_config, ub)) = best else { return err(EIO) };
    let Some(pool_name) = pool_config.get_str("name").map(String::from) else {
        return err(EIO);
    };

    // The kernel mount has exactly one block device, so only pools whose
    // data is fully readable from one device are supported: a single leaf
    // top-level vdev, or a single mirror (any one child suffices).
    use zfs_spa::config::{TopEntry, TopSpec};
    let single_dev_ok = pool_config.get_u64("vdev_children").unwrap_or(1) == 1
        && matches!(
            pool_config
                .get_list("vdev_tree")
                .ok_or(())
                .and_then(|t| zfs_spa::config::parse_vdev_tree(t).map_err(|_| ()))
                .as_deref(),
            Ok([TopEntry { spec: TopSpec::Leaf(_), .. }])
                | Ok([TopEntry { spec: TopSpec::Mirror { .. }, .. }])
        );
    if !single_dev_ok {
        return err(EOPNOTSUPP);
    }

    let spa = Box::leak(Box::new(Spa::new(vdev)));
    let spa_ptr = spa as *mut Spa<KVdev>;
    let spa: &'static Spa<KVdev> = unsafe { &*spa_ptr };

    let fs = (|| -> Result<ZfsrsFs, c_int> {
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
                rel == dataset
            })
            .ok_or(ENOENT)?;
        let head = entry.head.as_ref().ok_or(ENOENT)?;
        let os = Objset::open(spa, &head.bp).map_err(|_| EIO)?;
        let referenced_bytes = head.referenced_bytes;
        let zpl = Zpl::open(os).map_err(|e| -errno_zpl(&e))?;
        Ok(ZfsrsFs {
            spa: spa_ptr,
            zpl,
            total_bytes: pool_asize(&pool_config),
            referenced_bytes,
        })
    })();

    match fs {
        Ok(fs) => Box::into_raw(Box::new(fs)),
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

/// Kept for the shim's early-loading sanity print.
#[unsafe(no_mangle)]
pub extern "C" fn zfsrs_core_version() -> c_int {
    1
}
