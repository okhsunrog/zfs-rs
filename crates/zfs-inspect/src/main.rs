//! zfs-inspect: a baby `zdb` for zfs-rs — dumps on-disk structures from
//! vdev files. Doubles as the integration harness that validates zfs-ondisk
//! against pools written by real OpenZFS.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use zfs_dmu::{Objset, dsl};
use zfs_zpl::{FileType, Zpl};
use zfs_ondisk::blkptr::Bp;
use zfs_ondisk::label::{self, CksumStatus, Label};
use zfs_ondisk::nvlist::{NvList, NvValue};
use zfs_ondisk::uberblock::Uberblock;
use zfs_spa::config::{LeafSpec, TopSpec};
use zfs_spa::{Spa, SpaError, TopVdev, Vdev, config};

#[derive(Parser)]
#[command(name = "zfs-inspect", about = "Inspect ZFS on-disk structures")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Dump the four vdev labels of a vdev (file or block device).
    Labels {
        path: PathBuf,
        /// Print every valid uberblock slot, not just the best one.
        #[arg(long)]
        all_uberblocks: bool,
    },
    /// Import the pool read-only and list its datasets (like `zdb -d`).
    Datasets { path: PathBuf },
    /// List a directory inside a dataset.
    Ls {
        path: PathBuf,
        /// Dataset name, with or without the pool prefix (e.g. `data/sub`).
        dataset: String,
        #[arg(default_value = "/")]
        dir: String,
    },
    /// Write a file's contents to stdout.
    Cat {
        path: PathBuf,
        dataset: String,
        file: String,
    },
    /// Show a file's level-0 block pointers (like `zdb -ddddd`).
    Blocks {
        path: PathBuf,
        dataset: String,
        file: String,
        /// Dump this block's raw physical bytes (embedded payload) to stdout.
        #[arg(long)]
        dump: Option<u64>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Labels { path, all_uberblocks } => labels(&path, all_uberblocks),
        Command::Datasets { path } => datasets(&path),
        Command::Ls { path, dataset, dir } => ls(&path, &dataset, &dir),
        Command::Cat { path, dataset, file } => cat(&path, &dataset, &file),
        Command::Blocks { path, dataset, file, dump } => blocks(&path, &dataset, &file, dump),
    }
}

fn blocks(path: &PathBuf, dataset: &str, file: &str, dump: Option<u64>) -> Result<()> {
    with_zpl(path, dataset, |zpl| {
        let (obj, _) = zpl
            .resolve(file)
            .map_err(|e| anyhow::anyhow!("resolving '{file}': {e:?}"))?;
        let (os, dn) = zpl
            .object(obj)
            .map_err(|e| anyhow::anyhow!("reading dnode: {e:?}"))?;
        if let Some(blkid) = dump {
            let bp = os.block_bp(&dn, blkid).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let raw = match &bp {
                Bp::Embedded(e) => e.payload[..e.psize as usize].to_vec(),
                _ => bail!("--dump currently supports embedded blocks only"),
            };
            use std::io::Write;
            std::io::stdout().lock().write_all(&raw)?;
            return Ok(());
        }
        println!(
            "obj {obj}: levels {} datablksz {:#x} maxblkid {}",
            dn.nlevels,
            dn.datablksz(),
            dn.maxblkid
        );
        for blkid in 0..=dn.maxblkid {
            match os.block_bp(&dn, blkid) {
                Ok(Bp::Hole) => println!("  L0[{blkid}] HOLE"),
                Ok(Bp::Embedded(e)) => println!(
                    "  L0[{blkid}] EMBEDDED lsize {:#x} psize {:#x} comp {:?}",
                    e.lsize,
                    e.psize,
                    e.compress_type()
                ),
                Ok(Bp::Normal(bp)) => println!(
                    "  L0[{blkid}] lsize {:#x} psize {:#x} comp {:?} cksum {:?} dva0 {:?}",
                    bp.lsize,
                    bp.psize,
                    bp.compress_type(),
                    bp.checksum_type(),
                    bp.dvas[0]
                ),
                Err(e) => println!("  L0[{blkid}] error: {e:?}"),
            }
        }
        Ok(())
    })
}

/// Open a dataset by name and hand a mounted `Zpl` view to `f`.
fn with_zpl(
    path: &PathBuf,
    dataset: &str,
    f: impl FnOnce(&Zpl<'_, FileVdev>) -> Result<()>,
) -> Result<()> {
    let (config, ub, spa) = open_spa(path)?;
    let pool_name = config.get_str("name").context("pool config has no name")?;
    let mos = Objset::open(&spa, &ub.rootbp)
        .map_err(|e| anyhow::anyhow!("opening MOS: {e:?}"))?;
    let all = dsl::list_datasets(&mos, pool_name)
        .map_err(|e| anyhow::anyhow!("walking DSL tree: {e:?}"))?;
    let entry = all
        .iter()
        .find(|d| {
            d.name == dataset
                || d.name.strip_prefix(pool_name).map(|s| s.trim_start_matches('/'))
                    == Some(dataset)
        })
        .with_context(|| format!("dataset '{dataset}' not found"))?;
    let head = entry
        .head
        .as_ref()
        .with_context(|| format!("'{}' has no head dataset", entry.name))?;
    let os = Objset::open(&spa, &head.bp)
        .map_err(|e| anyhow::anyhow!("opening dataset objset: {e:?}"))?;
    let zpl = Zpl::open(os).map_err(|e| anyhow::anyhow!("mounting dataset: {e:?}"))?;
    f(&zpl)
}

fn ls(path: &PathBuf, dataset: &str, dir: &str) -> Result<()> {
    with_zpl(path, dataset, |zpl| {
        let (obj, ftype) = zpl
            .resolve(dir)
            .map_err(|e| anyhow::anyhow!("resolving '{dir}': {e:?}"))?;
        if ftype != FileType::Dir {
            bail!("'{dir}' is not a directory");
        }
        for entry in zpl.readdir(obj).map_err(|e| anyhow::anyhow!("readdir: {e:?}"))? {
            let znode = zpl
                .stat(entry.obj)
                .map_err(|e| anyhow::anyhow!("stat obj {}: {e:?}", entry.obj))?;
            let tchar = match entry.ftype {
                FileType::Dir => 'd',
                FileType::Regular => '-',
                FileType::Symlink => 'l',
                _ => '?',
            };
            println!(
                "{tchar}{:03o} {:>4}:{:<4} {:>10} obj {:>6}  {}",
                znode.mode & 0o7777,
                znode.uid,
                znode.gid,
                znode.size,
                entry.obj,
                entry.name
            );
        }
        Ok(())
    })
}

fn cat(path: &PathBuf, dataset: &str, file: &str) -> Result<()> {
    with_zpl(path, dataset, |zpl| {
        let (obj, ftype) = zpl
            .resolve(file)
            .map_err(|e| anyhow::anyhow!("resolving '{file}': {e:?}"))?;
        if ftype != FileType::Regular {
            bail!("'{file}' is not a regular file");
        }
        let data = zpl
            .read_file(obj)
            .map_err(|e| anyhow::anyhow!("reading '{file}': {e:?}"))?;
        use std::io::Write;
        std::io::stdout().lock().write_all(&data)?;
        Ok(())
    })
}

/// A plain file (or block device) as a leaf vdev. `faulted` simulates a
/// dead device (every read fails) for testing degraded reads.
struct FileVdev {
    file: File,
    faulted: bool,
}

impl FileVdev {
    fn open(path: &std::path::Path) -> Result<FileVdev> {
        Ok(FileVdev { file: File::open(path)?, faulted: false })
    }
}

impl Vdev for FileVdev {
    fn read(&self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), SpaError> {
        use std::os::unix::fs::FileExt;
        if self.faulted {
            return Err(SpaError::Io { offset, len: buf.len() });
        }
        self.file
            .read_exact_at(buf, offset)
            .map_err(|_| SpaError::Io { offset, len: buf.len() })
    }
}

/// Guids of devices to simulate as faulted, from the `ZFSRS_FAULT_GUID`
/// env var (comma-separated hex). Exercises raidz/mirror degraded reads.
fn fault_guids() -> Vec<u64> {
    std::env::var("ZFSRS_FAULT_GUID")
        .ok()
        .into_iter()
        .flat_map(|s| {
            s.split(',')
                .filter_map(|g| u64::from_str_radix(g.trim().trim_start_matches("0x"), 16).ok())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Best checksum-valid uberblock across all labels, plus the pool config.
fn best_uberblock(file: &mut File) -> Result<(NvList, Uberblock)> {
    let psize = file.seek(SeekFrom::End(0))?;
    let mut best: Option<(NvList, Uberblock)> = None;
    for (index, offset) in label::label_offsets(psize).into_iter().enumerate() {
        let mut buf = vec![0u8; label::LABEL_SIZE as usize];
        file.seek(SeekFrom::Start(offset))?;
        if file.read_exact(&mut buf).is_err() {
            continue;
        }
        let Ok(label) = label::parse_label(&buf, index, offset) else {
            continue;
        };
        if let Some(slot) = label.best_uberblock()
            && best.as_ref().is_none_or(|(_, b)| b.txg < slot.uberblock.txg)
        {
            best = Some((label.config.clone(), slot.uberblock.clone()));
        }
    }
    best.context("no checksum-valid uberblock found in any label")
}

/// Open every device of the pool. A label only describes the top-level
/// vdev its device belongs to, so sibling devices are discovered by
/// scanning the bootstrap file's directory for labels with the same
/// pool_guid (a small `zpool import`). Mirrors tolerate missing children;
/// leaves and raidz require all devices present.
fn open_spa(path: &PathBuf) -> Result<(NvList, Uberblock, Spa<FileVdev>)> {
    use std::collections::BTreeMap;

    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let (pool_config, ub) = best_uberblock(&mut file)?;
    let pool_guid = pool_config.get_u64("pool_guid").context("config has no pool_guid")?;
    let vdev_children = pool_config.get_u64("vdev_children").unwrap_or(1);

    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut tops_by_id: BTreeMap<u64, TopSpec> = BTreeMap::new();
    let mut leaf_paths: BTreeMap<u64, PathBuf> = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).with_context(|| format!("scan {}", dir.display()))? {
        let p = entry?.path();
        if !p.is_file() {
            continue;
        }
        let Ok(mut f) = File::open(&p) else { continue };
        let Ok((cfg, _)) = best_uberblock(&mut f) else { continue };
        if cfg.get_u64("pool_guid") != Some(pool_guid) {
            continue;
        }
        // Top-level "guid" in a label config is this device's leaf guid.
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

    let faults = fault_guids();
    let open_leaf = |l: &LeafSpec| -> Result<FileVdev> {
        let p = leaf_paths
            .get(&l.guid)
            .cloned()
            .or_else(|| l.path.as_ref().map(PathBuf::from))
            .with_context(|| format!("no device found for leaf guid {:#x}", l.guid))?;
        let mut v = FileVdev::open(&p).with_context(|| format!("open {}", p.display()))?;
        if faults.contains(&l.guid) {
            eprintln!("note: simulating faulted device guid {:#x}", l.guid);
            v.faulted = true;
        }
        Ok(v)
    };

    let mut tops = Vec::new();
    for id in 0..vdev_children {
        let spec = tops_by_id.get(&id).with_context(|| {
            format!("top-level vdev {id} not found among devices in {}", dir.display())
        })?;
        tops.push(match spec {
            TopSpec::Leaf(l) => TopVdev::Leaf(open_leaf(l)?),
            TopSpec::Mirror { children } => {
                let avail: Vec<_> =
                    children.iter().filter_map(|l| open_leaf(l).ok()).collect();
                if avail.is_empty() {
                    bail!("no mirror children could be opened");
                }
                if avail.len() < children.len() {
                    eprintln!(
                        "note: mirror degraded, {}/{} children opened",
                        avail.len(),
                        children.len()
                    );
                }
                TopVdev::Mirror(avail)
            }
            TopSpec::Raidz { children, nparity, ashift } => TopVdev::Raidz {
                children: children.iter().map(open_leaf).collect::<Result<Vec<_>>>()?,
                nparity: *nparity,
                ashift: *ashift,
            },
        });
    }
    Ok((pool_config, ub, Spa::from_tops(tops)))
}

fn datasets(path: &PathBuf) -> Result<()> {
    let (config, ub, spa) = open_spa(path)?;
    let pool_name = config.get_str("name").context("pool config has no name")?;
    println!("pool '{pool_name}' txg {} (uberblock timestamp {})", ub.txg, ub.timestamp);

    let mos = Objset::open(&spa, &ub.rootbp)
        .map_err(|e| anyhow::anyhow!("opening MOS: {e:?}"))?;
    println!("MOS os_type {} meta-dnode levels {}", mos.os_type, mos.meta_dnode.nlevels);

    let datasets = dsl::list_datasets(&mos, pool_name)
        .map_err(|e| anyhow::anyhow!("walking DSL tree: {e:?}"))?;
    println!("{:<28} {:>7} {:>9} {:>12} {:>10}", "NAME", "DIR", "HEAD_TXG", "REFERENCED", "GUID");
    for ds in &datasets {
        match &ds.head {
            Some(head) => println!(
                "{:<28} {:>7} {:>9} {:>12} {:>10x}",
                ds.name, ds.dir_obj, head.creation_txg, head.referenced_bytes, head.guid
            ),
            None => println!("{:<28} {:>7} {:>9} {:>12} {:>10}", ds.name, ds.dir_obj, "-", "-", "-"),
        }
    }
    Ok(())
}

fn labels(path: &PathBuf, all_uberblocks: bool) -> Result<()> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let psize = file.seek(SeekFrom::End(0))?;
    if psize < 4 * label::LABEL_SIZE {
        bail!("{} is too small ({psize} bytes) to hold vdev labels", path.display());
    }

    let mut any_ok = false;
    for (index, offset) in label::label_offsets(psize).into_iter().enumerate() {
        println!("------------------------------------");
        println!("LABEL {index} (offset {offset:#x})");
        println!("------------------------------------");
        let mut buf = vec![0u8; label::LABEL_SIZE as usize];
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut buf)?;
        match label::parse_label(&buf, index, offset) {
            Ok(label) => {
                print_label(&label, all_uberblocks);
                any_ok = true;
            }
            Err(e) => println!("    failed to parse: {e}"),
        }
    }
    if !any_ok {
        bail!("no valid label found");
    }
    Ok(())
}

fn print_label(label: &Label, all_uberblocks: bool) {
    println!("    config checksum: {}", cksum_str(label.config_cksum));
    print_nvlist(&label.config, 1);
    println!("    uberblocks: {} valid", label.uberblocks.len());
    match label.best_uberblock() {
        Some(best) => {
            let ub = &best.uberblock;
            println!(
                "    best uberblock: slot {} txg {} version {} timestamp {} cksum {}",
                best.index,
                ub.txg,
                ub.version,
                ub.timestamp,
                cksum_str(best.cksum),
            );
            if let Bp::Normal(bp) = &ub.rootbp {
                let dva = bp.dvas[0].map(|d| format!("<{}:{:#x}:{:#x}>", d.vdev, d.offset, d.asize));
                println!(
                    "    rootbp: {} lsize {:#x} psize {:#x} birth {} cksum {:?} comp {:?} fill {}",
                    dva.as_deref().unwrap_or("<none>"),
                    bp.lsize,
                    bp.psize,
                    bp.birth,
                    bp.checksum_type(),
                    bp.compress_type(),
                    bp.fill,
                );
            }
        }
        None => println!("    best uberblock: none (no checksum-valid slots)"),
    }
    if all_uberblocks {
        for slot in &label.uberblocks {
            println!(
                "        slot {:3}: txg {} timestamp {} cksum {}",
                slot.index,
                slot.uberblock.txg,
                slot.uberblock.timestamp,
                cksum_str(slot.cksum),
            );
        }
    }
}

fn cksum_str(status: CksumStatus) -> &'static str {
    match status {
        CksumStatus::Good => "OK",
        CksumStatus::Bad => "BAD",
        CksumStatus::Missing => "missing",
    }
}

fn print_nvlist(nv: &NvList, depth: usize) {
    let pad = "    ".repeat(depth);
    for (name, value) in &nv.pairs {
        match value {
            NvValue::Flag => println!("{pad}{name}"),
            NvValue::Bool(v) => println!("{pad}{name}: {v}"),
            NvValue::U64(v) => println!("{pad}{name}: {v}"),
            NvValue::I64(v) => println!("{pad}{name}: {v}"),
            NvValue::U32(v) => println!("{pad}{name}: {v}"),
            NvValue::I32(v) => println!("{pad}{name}: {v}"),
            NvValue::String(s) => println!("{pad}{name}: '{s}'"),
            NvValue::U64Array(a) => println!("{pad}{name}: {a:?}"),
            NvValue::StringArray(a) => println!("{pad}{name}: {a:?}"),
            NvValue::List(l) => {
                println!("{pad}{name}:");
                print_nvlist(l, depth + 1);
            }
            NvValue::ListArray(ls) => {
                for (i, l) in ls.iter().enumerate() {
                    println!("{pad}{name}[{i}]:");
                    print_nvlist(l, depth + 1);
                }
            }
            NvValue::Unknown { ty, nelem } => {
                println!("{pad}{name}: <undecoded type {ty}, {nelem} elem>")
            }
        }
    }
}
