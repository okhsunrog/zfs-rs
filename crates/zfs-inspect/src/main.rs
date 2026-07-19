//! zfs-inspect: a baby `zdb` for zfs-rs — dumps on-disk structures from
//! vdev files. Doubles as the integration harness that validates zfs-ondisk
//! against pools written by real OpenZFS.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use zfs_ondisk::label::{self, CksumStatus, Label};
use zfs_ondisk::nvlist::{NvList, NvValue};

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
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Labels { path, all_uberblocks } => labels(&path, all_uberblocks),
    }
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
            if let Some(bp) = &ub.rootbp {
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
