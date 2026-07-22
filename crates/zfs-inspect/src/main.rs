//! zfs-inspect: a baby `zdb` for zfs-rs — dumps on-disk structures from
//! vdev files. Doubles as the integration harness that validates zfs-ondisk
//! against pools written by real OpenZFS.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use zfs_dmu::{Objset, dsl};
use zfs_ondisk::blkptr::Bp;
use zfs_ondisk::label::{self, CksumStatus, Label};
use zfs_ondisk::nvlist::{NvList, NvValue};
use zfs_ondisk::uberblock::Uberblock;
use zfs_spa::{Spa, SpaError, Vdev};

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
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Labels { path, all_uberblocks } => labels(&path, all_uberblocks),
        Command::Datasets { path } => datasets(&path),
    }
}

/// A plain file (or block device) as a leaf vdev.
struct FileVdev(File);

impl Vdev for FileVdev {
    fn read(&self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), SpaError> {
        use std::os::unix::fs::FileExt;
        self.0
            .read_exact_at(buf, offset)
            .map_err(|_| SpaError::Io { offset, len: buf.len() })
    }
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

fn datasets(path: &PathBuf) -> Result<()> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let (config, ub) = best_uberblock(&mut file)?;
    let pool_name = config.get_str("name").context("pool config has no name")?;
    println!("pool '{pool_name}' txg {} (uberblock timestamp {})", ub.txg, ub.timestamp);

    let spa = Spa::new(FileVdev(file));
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
