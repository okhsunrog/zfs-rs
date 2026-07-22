//! SPA layer: turning block pointers into verified, decompressed data.
//!
//! `no_std + alloc`. I/O goes through the [`Vdev`] trait so the backend can
//! be a `File` (userspace tools), an in-memory image (tests), or a kernel
//! block device (the kmod). Currently supports a single top-level vdev,
//! first-DVA reads only; mirrors/raidz/gang blocks come later.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

use zfs_ondisk::blkptr::{BlockPtr, Bp, ChecksumType, CompressType, EmbeddedBp};
use zfs_ondisk::checksum;

/// Byte offset of the allocatable region on every vdev: two front labels
/// (2 x 256 KiB) plus the 3.5 MiB boot region. DVA offsets are relative to
/// this.
pub const VDEV_LABEL_START_SIZE: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpaError {
    /// Backend I/O failed (offset, length).
    Io { offset: u64, len: usize },
    /// All DVAs empty or the bp is a hole where data was required.
    NoData,
    /// Checksum mismatch reading a block.
    BadChecksum,
    /// Unsupported feature was encountered (gang block, checksum or
    /// compression algorithm we don't implement yet).
    Unsupported(&'static str),
    /// Decompression failed or produced the wrong size.
    Decompress,
}

pub type Result<T> = core::result::Result<T, SpaError>;

/// A leaf vdev backend: absolute-offset reads.
pub trait Vdev {
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
}

/// Single-vdev pool view.
pub struct Spa<V: Vdev> {
    vdev: V,
}

impl<V: Vdev> Spa<V> {
    pub fn new(vdev: V) -> Self {
        Spa { vdev }
    }

    /// Read, verify, and decompress the block behind any bp.
    pub fn read_bp(&self, bp: &Bp) -> Result<Vec<u8>> {
        match bp {
            Bp::Hole => Err(SpaError::NoData),
            Bp::Embedded(ebp) => read_embedded(ebp),
            Bp::Normal(bp) => self.read_normal(bp),
        }
    }

    fn read_normal(&self, bp: &BlockPtr) -> Result<Vec<u8>> {
        let dva = bp.dvas.iter().flatten().next().ok_or(SpaError::NoData)?;
        if dva.gang {
            return Err(SpaError::Unsupported("gang block"));
        }
        let offset = VDEV_LABEL_START_SIZE + dva.offset;
        let psize = bp.psize as usize;
        let mut buf = vec![0u8; psize];
        self.vdev
            .read(offset, &mut buf)
            .map_err(|_| SpaError::Io { offset, len: psize })?;

        // Checksums cover the physical (compressed) bytes as written.
        let actual = match bp.checksum_type() {
            Some(ChecksumType::Fletcher4) => checksum::fletcher4(&buf),
            Some(ChecksumType::Fletcher2) => checksum::fletcher2(&buf),
            Some(ChecksumType::Sha256) => checksum::sha256(&buf),
            Some(ChecksumType::Off) => bp.cksum,
            _ => return Err(SpaError::Unsupported("checksum algorithm")),
        };
        if actual != bp.cksum {
            return Err(SpaError::BadChecksum);
        }

        decompress(&buf, bp.compress_type(), bp.lsize as usize)
    }
}

fn read_embedded(ebp: &EmbeddedBp) -> Result<Vec<u8>> {
    if ebp.etype != 0 {
        return Err(SpaError::Unsupported("non-data embedded bp"));
    }
    let payload = &ebp.payload[..ebp.psize as usize];
    decompress(payload, ebp.compress_type(), ebp.lsize as usize)
}

fn decompress(
    data: &[u8],
    comp: Option<CompressType>,
    lsize: usize,
) -> Result<Vec<u8>> {
    match comp {
        Some(CompressType::Off) => Ok(data.to_vec()),
        Some(CompressType::Empty) => Ok(vec![0u8; lsize]),
        Some(CompressType::Lz4) => {
            // ZFS lz4 blocks: 4-byte big-endian compressed length, then a
            // raw lz4 block stream.
            if data.len() < 4 {
                return Err(SpaError::Decompress);
            }
            let clen = u32::from_be_bytes(data[0..4].try_into().unwrap()) as usize;
            let stream = data.get(4..4 + clen).ok_or(SpaError::Decompress)?;
            let out = lz4_flex::block::decompress(stream, lsize)
                .map_err(|_| SpaError::Decompress)?;
            if out.len() != lsize {
                return Err(SpaError::Decompress);
            }
            Ok(out)
        }
        _ => Err(SpaError::Unsupported("compression algorithm")),
    }
}
