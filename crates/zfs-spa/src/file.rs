//! File-backed pool opener for userspace tools (`std` feature).
//!
//! Handles the "small `zpool import`" a label alone can't: a label only
//! describes its own top-level vdev, so the full pool is assembled by
//! scanning the bootstrap device's directory for other members with the
//! same `pool_guid`.
//!
//! This module is userspace-only (never compiled into the kernel module),
//! so infallible allocation is fine here — the fallible-allocation
//! discipline only matters for the in-kernel read path.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use zfs_ondisk::label;
use zfs_ondisk::nvlist::NvList;
use zfs_ondisk::uberblock::Uberblock;

use crate::config::{self, LeafSpec, TopSpec};
use crate::{SpaError, TopVdev, Vdev};

/// A plain file (or block device) as a leaf vdev. `faulted` simulates a
/// dead device (every read fails) to exercise degraded reads.
pub struct FileVdev {
    file: File,
    faulted: bool,
}

impl Vdev for FileVdev {
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), SpaError> {
        if self.faulted {
            return Err(SpaError::Io { offset, len: buf.len() });
        }
        self.file
            .read_exact_at(buf, offset)
            .map_err(|_| SpaError::Io { offset, len: buf.len() })
    }
}

#[derive(Debug)]
pub enum OpenError {
    Io(std::io::Error),
    /// No checksum-valid uberblock in any label of the bootstrap device.
    NoUberblock,
    /// The config lacked something required (pool_guid, vdev_tree, ...).
    BadConfig(&'static str),
    /// A required member device was not found or could not be opened.
    MissingDevice(u64),
    Spa(SpaError),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Io(e) => write!(f, "io error: {e}"),
            OpenError::NoUberblock => write!(f, "no checksum-valid uberblock found"),
            OpenError::BadConfig(w) => write!(f, "bad pool config: {w}"),
            OpenError::MissingDevice(g) => write!(f, "member device {g:#x} not found"),
            OpenError::Spa(e) => write!(f, "spa error: {e:?}"),
        }
    }
}

impl std::error::Error for OpenError {}
impl From<std::io::Error> for OpenError {
    fn from(e: std::io::Error) -> Self {
        OpenError::Io(e)
    }
}

/// An opened pool: its config, best uberblock, and the assembled vdev tree.
pub struct Pool {
    pub config: NvList,
    pub uberblock: Uberblock,
    pub spa: crate::Spa<FileVdev>,
}

/// Best (highest-txg, checksum-valid) uberblock + its label config from one
/// device.
pub fn best_uberblock(file: &File) -> Result<(NvList, Uberblock), OpenError> {
    let psize = file.metadata()?.len();
    let mut best: Option<(NvList, Uberblock)> = None;
    let mut buf = vec![0u8; label::LABEL_SIZE as usize];
    for (index, offset) in label::label_offsets(psize).into_iter().enumerate() {
        if file.read_exact_at(&mut buf, offset).is_err() {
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
    best.ok_or(OpenError::NoUberblock)
}

/// Open every device of the pool `bootstrap` belongs to. Sibling members
/// are discovered by scanning `bootstrap`'s directory for labels with the
/// same `pool_guid`. `faults` lists leaf guids to simulate as dead.
pub fn open_pool(bootstrap: &Path, faults: &[u64]) -> Result<Pool, OpenError> {
    let boot = File::open(bootstrap)?;
    let (config, uberblock) = best_uberblock(&boot)?;
    let pool_guid = config.get_u64("pool_guid").ok_or(OpenError::BadConfig("no pool_guid"))?;
    let vdev_children = config.get_u64("vdev_children").unwrap_or(1);

    let dir = match bootstrap.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };

    let mut tops_by_id: BTreeMap<u64, TopSpec> = BTreeMap::new();
    let mut leaf_paths: BTreeMap<u64, PathBuf> = BTreeMap::new();
    for entry in std::fs::read_dir(&dir)? {
        let p = entry?.path();
        if !p.is_file() {
            continue;
        }
        let Ok(f) = File::open(&p) else { continue };
        let Ok((cfg, _)) = best_uberblock(&f) else { continue };
        if cfg.get_u64("pool_guid") != Some(pool_guid) {
            continue;
        }
        if let Some(g) = cfg.get_u64("guid") {
            leaf_paths.insert(g, p.clone());
        }
        if let Some(tree) = cfg.get_list("vdev_tree")
            && let Ok(entries) = config::parse_vdev_tree(tree)
        {
            for e in entries {
                tops_by_id.entry(e.id).or_insert(e.spec);
            }
        }
    }

    let open_leaf = |l: &LeafSpec| -> Result<FileVdev, OpenError> {
        let p = leaf_paths
            .get(&l.guid)
            .cloned()
            .or_else(|| l.path.as_ref().map(PathBuf::from))
            .ok_or(OpenError::MissingDevice(l.guid))?;
        Ok(FileVdev { file: File::open(&p)?, faulted: faults.contains(&l.guid) })
    };

    let mut tops = Vec::new();
    for id in 0..vdev_children {
        let spec = tops_by_id.get(&id).ok_or(OpenError::BadConfig("missing top-level vdev"))?;
        tops.push(match spec {
            TopSpec::Leaf(l) => TopVdev::Leaf(open_leaf(l)?),
            TopSpec::Mirror { children } => {
                let avail: Vec<_> = children.iter().filter_map(|l| open_leaf(l).ok()).collect();
                if avail.is_empty() {
                    return Err(OpenError::BadConfig("no mirror child opened"));
                }
                TopVdev::Mirror(avail)
            }
            TopSpec::Raidz { children, nparity, ashift } => TopVdev::Raidz {
                children: children.iter().map(&open_leaf).collect::<Result<Vec<_>, _>>()?,
                nparity: *nparity,
                ashift: *ashift,
            },
        });
    }

    Ok(Pool { config, uberblock, spa: crate::Spa::from_tops(tops) })
}
