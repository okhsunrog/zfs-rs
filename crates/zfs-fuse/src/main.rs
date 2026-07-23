#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]
//! zfs-fuse: mount a ZFS dataset read-only in userspace via FUSE.
//!
//! Same core crates as the kernel module, driven through `fuser` instead of
//! the VFS — a way to exercise the full read path (and browse real pools)
//! without QEMU. Read-only.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::Parser;
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, ReplyOpen,
    ReplyXattr, Request,
};
use zfs_dmu::{Objset, dsl};
use zfs_spa::file;
use zfs_zpl::{self, FileType as ZType, Zpl};

#[derive(Parser)]
#[command(name = "zfs-fuse", about = "Mount a ZFS dataset read-only via FUSE")]
struct Cli {
    /// Any device file of the pool (siblings are found automatically).
    device: PathBuf,
    /// Mountpoint.
    mountpoint: PathBuf,
    /// Dataset relative to the pool (e.g. `data/sub`); default = root dataset.
    #[arg(long, default_value = "")]
    dataset: String,
    /// Stay in the foreground (do not daemonize; Ctrl-C to unmount).
    #[arg(short, long)]
    foreground: bool,
}

/// A generous attribute/entry TTL: the pool is read-only and immutable while
/// mounted, so the kernel may cache metadata indefinitely.
const FUSE_ROOT_ID: u64 = 1;
const TTL: Duration = Duration::from_secs(3600);

struct ZfsFuse {
    // `Zpl` borrows the `Spa`, which we leak so the borrow is 'static for
    // the process lifetime (read-only, freed at exit).
    zpl: Zpl<'static, file::FileVdev>,
}

impl ZfsFuse {
    /// Map a FUSE inode to a ZFS object number (FUSE root inode 1 is the
    /// dataset's root directory object).
    fn zobj(&self, ino: u64) -> u64 {
        if ino == FUSE_ROOT_ID { self.zpl.root_obj } else { ino }
    }

    /// The FUSE inode for a ZFS object (root object shows as inode 1).
    fn ino(&self, obj: u64) -> u64 {
        if obj == self.zpl.root_obj { FUSE_ROOT_ID } else { obj }
    }

    fn attr(&self, obj: u64) -> Option<FileAttr> {
        let z = self.zpl.stat(obj).ok()?;
        let kind = mode_to_kind(z.mode);
        Some(FileAttr {
            ino: INodeNo(self.ino(obj)),
            size: z.size,
            blocks: z.size.div_ceil(512),
            atime: to_systime(z.mtime),
            mtime: to_systime(z.mtime),
            ctime: to_systime(z.mtime),
            crtime: to_systime(z.crtime),
            kind,
            perm: (z.mode & 0o7777) as u16,
            nlink: z.links.max(1) as u32,
            uid: z.uid as u32,
            gid: z.gid as u32,
            rdev: 0,
            blksize: 131072,
            flags: 0,
        })
    }
}

fn mode_to_kind(mode: u64) -> FileType {
    match mode & 0o170000 {
        0o040000 => FileType::Directory,
        0o100000 => FileType::RegularFile,
        0o120000 => FileType::Symlink,
        0o060000 => FileType::BlockDevice,
        0o020000 => FileType::CharDevice,
        0o010000 => FileType::NamedPipe,
        0o140000 => FileType::Socket,
        _ => FileType::RegularFile,
    }
}

fn ztype_to_kind(t: ZType) -> FileType {
    match t {
        ZType::Dir => FileType::Directory,
        ZType::Regular => FileType::RegularFile,
        ZType::Symlink => FileType::Symlink,
        ZType::Block => FileType::BlockDevice,
        ZType::Char => FileType::CharDevice,
        ZType::Fifo => FileType::NamedPipe,
        ZType::Socket => FileType::Socket,
        ZType::Other(_) => FileType::RegularFile,
    }
}

fn to_systime([sec, nsec]: [u64; 2]) -> SystemTime {
    UNIX_EPOCH + Duration::new(sec, nsec.min(999_999_999) as u32)
}

impl Filesystem for ZfsFuse {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(name) = name.to_str() else {
            return reply.error(Errno::EINVAL);
        };
        let dir = self.zobj(parent.0);
        match self.zpl.lookup(dir, name) {
            Ok((obj, _)) => match self.attr(obj) {
                Some(attr) => reply.entry(&TTL, &attr, Generation(0)),
                None => reply.error(Errno::EIO),
            },
            Err(zfs_zpl::ZplError::NotFound) => reply.error(Errno::ENOENT),
            Err(_) => reply.error(Errno::EIO),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.attr(self.zobj(ino.0)) {
            Some(attr) => reply.attr(&TTL, &attr),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn open(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        // Contents are immutable while mounted, so the page cache is safe.
        reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE);
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let mut buf = vec![0u8; size as usize];
        match self.zpl.read_at(self.zobj(ino.0), offset, &mut buf) {
            Ok(n) => reply.data(&buf[..n]),
            Err(_) => reply.error(Errno::EIO),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let dir = self.zobj(ino.0);
        let entries = match self.zpl.readdir(dir) {
            Ok(e) => e,
            Err(_) => return reply.error(Errno::EIO),
        };
        // Synthesize "." and ".." ahead of the real entries; `offset` is the
        // cookie of the last entry already sent (1-based).
        let mut all: Vec<(u64, FileType, String)> = Vec::with_capacity(entries.len() + 2);
        all.push((ino.0, FileType::Directory, ".".into()));
        all.push((ino.0, FileType::Directory, "..".into()));
        for e in entries {
            all.push((self.ino(e.obj), ztype_to_kind(e.ftype), e.name));
        }
        for (i, (child_ino, kind, name)) in all.into_iter().enumerate().skip(offset as usize) {
            // Buffer full: stop; the kernel will call again with this offset.
            if reply.add(INodeNo(child_ino), (i + 1) as u64, kind, &name) {
                break;
            }
        }
        reply.ok();
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.zpl.readlink(self.zobj(ino.0)) {
            Ok(target) => reply.data(&target),
            Err(_) => reply.error(Errno::EIO),
        }
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let Some(name) = name.to_str() else {
            return reply.error(Errno::ENODATA);
        };
        match self.zpl.get_xattr(self.zobj(ino.0), name) {
            Ok(Some(val)) if size == 0 => reply.size(val.len() as u32),
            Ok(Some(val)) if (val.len() as u32) <= size => reply.data(&val),
            Ok(Some(_)) => reply.error(Errno::ERANGE),
            Ok(None) => reply.error(Errno::ENODATA),
            Err(_) => reply.error(Errno::EIO),
        }
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        match self.zpl.list_xattr(self.zobj(ino.0)) {
            Ok(names) => {
                // The list is the NUL-terminated names concatenated.
                let mut buf = Vec::new();
                for n in names {
                    buf.extend_from_slice(n.as_bytes());
                    buf.push(0);
                }
                if size == 0 {
                    reply.size(buf.len() as u32);
                } else if (buf.len() as u32) <= size {
                    reply.data(&buf);
                } else {
                    reply.error(Errno::ERANGE);
                }
            }
            Err(_) => reply.error(Errno::EIO),
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let pool = file::open_pool(&cli.device, &[])
        .with_context(|| format!("opening pool from {}", cli.device.display()))?;
    let pool_name =
        pool.config.get_str("name").context("pool config has no name")?.to_string();

    // Leak the Spa so the Zpl can borrow it for 'static (read-only mount).
    let spa: &'static _ = Box::leak(Box::new(pool.spa));
    let mos = Objset::open(spa, &pool.uberblock.rootbp)
        .map_err(|e| anyhow::anyhow!("opening MOS: {e:?}"))?;
    let datasets = dsl::list_datasets(&mos, &pool_name)
        .map_err(|e| anyhow::anyhow!("listing datasets: {e:?}"))?;
    // `--dataset name@snapshot` mounts a snapshot read-only.
    let arg = cli.dataset.trim_matches('/');
    let (target, snap) = match arg.split_once('@') {
        Some((d, s)) => (d, Some(s)),
        None => (arg, None),
    };
    let entry = datasets
        .iter()
        .find(|d| {
            d.name == target
                || d.name.strip_prefix(&pool_name).map(|s| s.trim_start_matches('/'))
                    == Some(target)
        })
        .with_context(|| format!("dataset '{target}' not found in pool '{pool_name}'"))?;
    let head = entry.head.as_ref().context("target dataset has no head")?;
    let bp = match snap {
        None => head.bp.clone(),
        Some(name) => {
            let snaps = dsl::list_snapshots(&mos, head)
                .map_err(|e| anyhow::anyhow!("listing snapshots: {e:?}"))?;
            snaps
                .into_iter()
                .find(|(n, _)| n == name)
                .with_context(|| format!("snapshot '@{name}' not found"))?
                .1
                .bp
        }
    };
    let os = Objset::open(spa, &bp).map_err(|e| anyhow::anyhow!("opening objset: {e:?}"))?;
    let zpl = Zpl::open(os).map_err(|e| anyhow::anyhow!("mounting dataset: {e:?}"))?;

    if !cli.mountpoint.is_dir() {
        bail!("mountpoint {} is not a directory", cli.mountpoint.display());
    }

    let fsname = format!("{pool_name}/{target}");
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::RO,
        MountOption::FSName(fsname),
        MountOption::Subtype("zfs-rs".into()),
        MountOption::DefaultPermissions,
    ];

    eprintln!(
        "mounting {pool_name}/{target} at {} (Ctrl-C to unmount)",
        cli.mountpoint.display()
    );
    let fs = ZfsFuse { zpl };
    // Both foreground and background block here; the process exits (and the
    // kernel unmounts) on Ctrl-C or `fusermount -u`.
    fuser::mount(fs, &cli.mountpoint, &config)?;
    let _ = cli.foreground;
    Ok(())
}