//! SPA layer: turning block pointers into verified, decompressed data.
//!
//! `no_std + alloc`. I/O goes through the [`Vdev`] trait so the backend can
//! be a `File` (userspace tools), an in-memory image (tests), or a kernel
//! block device (the kmod). Supports striped pools over multiple top-level
//! vdevs, mirrors (with per-copy retry), and raidz1/2/3 (healthy-path
//! reads; parity reconstruction not yet). Reads try every DVA copy before
//! giving up. Gang blocks: not yet.

#![deny(clippy::disallowed_methods, clippy::disallowed_macros)]
#![cfg_attr(not(any(test, feature = "std")), no_std)]

extern crate alloc;

pub mod config;
#[cfg(feature = "std")]
pub mod file;

use alloc::vec::Vec;

use zfs_alloc::{TrySlice, TryVec, try_vec};
use zfs_ondisk::blkptr::{BlockPtr, Bp, ChecksumType, CompressType, Dva, EmbeddedBp};
use zfs_ondisk::checksum::{self, ZecStatus};

/// Old-style gang header size (`SPA_OLD_GANGBLOCKSIZE`). Dynamic gang
/// headers (a recent pool feature) are not handled.
const GANG_HEADER_SIZE: usize = 512;
const BP_SIZE: usize = 128;

/// Byte offset of the allocatable region on every leaf vdev: two front
/// labels (2 x 256 KiB) plus the 3.5 MiB boot region. DVA offsets are
/// relative to this.
pub const VDEV_LABEL_START_SIZE: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpaError {
    /// Backend I/O failed (offset, length).
    Io { offset: u64, len: usize },
    /// All DVAs empty or the bp is a hole where data was required.
    NoData,
    /// Every DVA copy failed checksum (or I/O).
    BadChecksum,
    /// A DVA points at a vdev id we don't have.
    NoSuchVdev(u32),
    /// Unsupported feature was encountered (gang block, checksum or
    /// compression algorithm we don't implement yet, unaligned raidz io).
    Unsupported(&'static str),
    /// Decompression failed or produced the wrong size.
    Decompress,
    /// Memory allocation failed.
    Alloc,
}

impl From<zfs_alloc::AllocError> for SpaError {
    fn from(_: zfs_alloc::AllocError) -> Self {
        SpaError::Alloc
    }
}

pub type Result<T> = core::result::Result<T, SpaError>;

/// A leaf vdev backend: absolute-offset reads.
pub trait Vdev {
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
}

/// One top-level vdev of a pool. Mirror children may be a subset of the
/// real children (degraded open); raidz needs all of them.
pub enum TopVdev<V: Vdev> {
    Leaf(V),
    Mirror(Vec<V>),
    Raidz { children: Vec<V>, nparity: u32, ashift: u32 },
}

impl<V: Vdev> TopVdev<V> {
    /// How many independent full copies a read can try.
    fn candidates(&self) -> usize {
        match self {
            TopVdev::Leaf(_) => 1,
            TopVdev::Mirror(children) => children.len().max(1),
            TopVdev::Raidz { .. } => 1,
        }
    }

    /// Read `buf.len()` physical bytes at DVA byte offset `offset`,
    /// using copy/candidate `cand`.
    fn read_at(&self, offset: u64, buf: &mut [u8], cand: usize) -> Result<()> {
        match self {
            TopVdev::Leaf(v) => v.read(VDEV_LABEL_START_SIZE + offset, buf),
            TopVdev::Mirror(children) => children
                .get(cand)
                .ok_or(SpaError::NoData)?
                .read(VDEV_LABEL_START_SIZE + offset, buf),
            TopVdev::Raidz { children, nparity, ashift } => {
                raidz_read(children, *nparity as u64, *ashift, offset, buf)
            }
        }
    }
}

/// One column of a raidz row: which child, where on it, and how big.
struct RaidzCol {
    dev: usize,
    coff: u64,
    size: usize,
}

/// Read the data sectors of one raidz block. Port of `vdev_raidz_map_alloc`
/// geometry. When a single data column is missing/unreadable it is
/// reconstructed from the P parity column (XOR); this covers a one-disk
/// degraded read for raidz1/2/3. Two or more failures (needing the GF(2^8)
/// Q/R solver) are not yet handled.
fn raidz_read<V: Vdev>(
    children: &[V],
    nparity: u64,
    ashift: u32,
    offset: u64,
    out: &mut [u8],
) -> Result<()> {
    let dcols = children.len() as u64;
    let unit = 1u64 << ashift;
    if dcols <= nparity {
        return Err(SpaError::Unsupported("raidz with too few children"));
    }
    if !offset.is_multiple_of(unit) {
        return Err(SpaError::Unsupported("unaligned raidz offset"));
    }
    // The zio layer pads sub-ashift I/O up to the vdev's alignment before
    // the raidz map sees it (zio_vdev_io_start); do the same and hand back
    // the prefix.
    if !(out.len() as u64).is_multiple_of(unit) {
        let padded = (out.len() as u64).next_multiple_of(unit) as usize;
        let mut tmp = try_vec![0u8; padded]?;
        raidz_read(children, nparity, ashift, offset, &mut tmp)?;
        out.copy_from_slice(&tmp[..out.len()]);
        return Ok(());
    }

    // Geometry, names as in vdev_raidz.c.
    let b = offset >> ashift;
    let s = (out.len() as u64) >> ashift;
    let f = b % dcols;
    let o = (b / dcols) << ashift;
    let q = s / (dcols - nparity);
    let r = s % (dcols - nparity);
    let bc = if r == 0 { 0 } else { r + nparity };
    let acols = if q == 0 { bc } else { dcols };

    let mut cols: Vec<RaidzCol> = Vec::try_with_cap(acols as usize)?;
    for c in 0..acols {
        let mut col = f + c;
        let mut coff = o;
        if col >= dcols {
            col -= dcols;
            coff += unit;
        }
        let size = if c < bc { (q + 1) << ashift } else { q << ashift };
        cols.try_push(RaidzCol { dev: col as usize, coff, size: size as usize })?;
    }

    // The eternal RAID-Z1 wart: parity and first data column swap places
    // every other megabyte of the vdev offset space.
    if nparity == 1 && cols.len() > 1 && (offset & (1 << 20)) != 0 {
        let (d0, o0) = (cols[0].dev, cols[0].coff);
        cols[0].dev = cols[1].dev;
        cols[0].coff = cols[1].coff;
        cols[1].dev = d0;
        cols[1].coff = o0;
    }

    let np = nparity as usize;
    // Read every data column; remember which ones failed.
    let mut data: Vec<Option<Vec<u8>>> = Vec::try_with_cap(cols.len() - np)?;
    let mut missing = Vec::new();
    for (i, col) in cols[np..].iter().enumerate() {
        let mut buf = try_vec![0u8; col.size]?;
        match children[col.dev].read(VDEV_LABEL_START_SIZE + col.coff, &mut buf) {
            Ok(()) => data.try_push(Some(buf))?,
            Err(_) => {
                missing.try_push(i)?;
                data.try_push(None)?;
            }
        }
    }

    match missing.as_slice() {
        [] => {}
        &[m] => reconstruct_p(children, &cols, np, m, &mut data)?,
        _ => return Err(SpaError::Unsupported("raidz: >1 failed column")),
    }

    let mut at = 0usize;
    for col in data {
        let col = col.ok_or(SpaError::BadChecksum)?;
        out[at..at + col.len()].copy_from_slice(&col);
        at += col.len();
    }
    if at != out.len() {
        return Err(SpaError::Unsupported("raidz geometry mismatch"));
    }
    Ok(())
}

/// Reconstruct data column `m` from the P parity column: P is the XOR of
/// all data columns, so `data[m] = P XOR (other data columns)`. P is
/// column 0 and is at least as long as any data column.
fn reconstruct_p<V: Vdev>(
    children: &[V],
    cols: &[RaidzCol],
    np: usize,
    m: usize,
    data: &mut [Option<Vec<u8>>],
) -> Result<()> {
    let p = &cols[0];
    let mut recon = try_vec![0u8; p.size]?;
    children[p.dev]
        .read(VDEV_LABEL_START_SIZE + p.coff, &mut recon)
        .map_err(|_| SpaError::BadChecksum)?;
    for (i, col) in data.iter().enumerate() {
        if i == m {
            continue;
        }
        let col = col.as_ref().ok_or(SpaError::BadChecksum)?;
        for (r, &c) in recon.iter_mut().zip(col.iter()) {
            *r ^= c;
        }
    }
    // The reconstructed column keeps its own (possibly shorter) length.
    recon.truncate(cols[np + m].size);
    data[m] = Some(recon);
    Ok(())
}

/// A pool: the top-level vdev list, indexed by DVA vdev id.
pub struct Spa<V: Vdev> {
    tops: Vec<TopVdev<V>>,
}

impl<V: Vdev> Spa<V> {
    pub fn from_tops(tops: Vec<TopVdev<V>>) -> Self {
        Spa { tops }
    }

    /// Read, verify, and decompress the block behind any bp, trying every
    /// DVA copy (and every mirror child) until one verifies.
    pub fn read_bp(&self, bp: &Bp) -> Result<Vec<u8>> {
        match bp {
            Bp::Hole => Err(SpaError::NoData),
            Bp::Embedded(ebp) => read_embedded(ebp),
            Bp::Normal(bp) => self.read_normal(bp),
        }
    }

    fn read_normal(&self, bp: &BlockPtr) -> Result<Vec<u8>> {
        let phys = self.read_physical(bp)?;
        decompress(&phys, bp.compress_type(), bp.lsize as usize)
    }

    /// The physical (compressed, still-encoded) bytes a bp points to,
    /// trying every DVA copy. Handles gang blocks; does not decompress.
    fn read_physical(&self, bp: &BlockPtr) -> Result<Vec<u8>> {
        let mut last = SpaError::NoData;
        for dva in bp.dvas.iter().flatten() {
            let r = if dva.gang {
                self.read_gang(bp, dva)
            } else {
                self.read_dva_leaf(bp, dva)
            };
            match r {
                Ok(buf) => return Ok(buf),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Read and checksum-verify a single (non-gang) DVA copy, trying every
    /// mirror candidate.
    fn read_dva_leaf(&self, bp: &BlockPtr, dva: &Dva) -> Result<Vec<u8>> {
        let top = self.tops.get(dva.vdev as usize).ok_or(SpaError::NoSuchVdev(dva.vdev))?;
        let psize = bp.psize as usize;
        let mut last = SpaError::BadChecksum;
        for cand in 0..top.candidates() {
            let mut buf = try_vec![0u8; psize]?;
            if let Err(e) = top.read_at(dva.offset, &mut buf, cand) {
                last = e;
                continue;
            }
            // Checksums cover the physical (compressed) bytes as written.
            let actual = match bp.checksum_type() {
                Some(ChecksumType::Fletcher4) => checksum::fletcher4(&buf),
                Some(ChecksumType::Fletcher2) => checksum::fletcher2(&buf),
                Some(ChecksumType::Sha256) => checksum::sha256(&buf),
                Some(ChecksumType::Off) => bp.cksum,
                _ => return Err(SpaError::Unsupported("checksum algorithm")),
            };
            if actual == bp.cksum {
                return Ok(buf);
            }
            last = SpaError::BadChecksum;
        }
        Err(last)
    }

    /// Assemble a gang block: read the self-checksummed gang header, then
    /// concatenate the physical bytes of its child bps (each recursively,
    /// as a child may itself be a gang).
    fn read_gang(&self, bp: &BlockPtr, dva: &Dva) -> Result<Vec<u8>> {
        let top = self.tops.get(dva.vdev as usize).ok_or(SpaError::NoSuchVdev(dva.vdev))?;
        // Gang header is self-checksummed with verifier [vdev, offset, txg];
        // txg is the block's physical birth (falling back to logical).
        let txg = if bp.phys_birth != 0 { bp.phys_birth } else { bp.birth };
        let verifier = [dva.vdev as u64, dva.offset, txg, 0];

        let mut hdr = try_vec![0u8; GANG_HEADER_SIZE]?;
        let mut ok = false;
        for cand in 0..top.candidates() {
            if top.read_at(dva.offset, &mut hdr, cand).is_ok()
                && checksum::verify_zec(&hdr, verifier).map_err(|_| SpaError::Alloc)?
                    == ZecStatus::Good
            {
                ok = true;
                break;
            }
        }
        if !ok {
            return Err(SpaError::BadChecksum);
        }

        let nptrs = (GANG_HEADER_SIZE - checksum::ZEC_SIZE) / BP_SIZE;
        let mut out = Vec::new();
        for g in 0..nptrs {
            let child = Bp::parse(&hdr[g * BP_SIZE..])
                .map_err(|_| SpaError::Unsupported("bad gang child bp"))?;
            match child {
                Bp::Hole => continue,
                Bp::Normal(cbp) => out.try_extend_from_slice(&self.read_physical(&cbp)?)?,
                Bp::Embedded(_) => {
                    return Err(SpaError::Unsupported("embedded gang child"));
                }
            }
        }
        Ok(out)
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
        Some(CompressType::Off) => Ok(data.try_to_vec()?),
        Some(CompressType::Empty) => Ok(try_vec![0u8; lsize]?),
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
        Some(CompressType::Zstd) => {
            // zfs_zstdhdr_t: u32 BE compressed length, u32 BE
            // version/level, then a *magicless* zstd frame (ZFS strips the
            // 4-byte magic; reconstruct a standard frame for the decoder).
            if data.len() < 8 {
                return Err(SpaError::Decompress);
            }
            let clen = u32::from_be_bytes(data[0..4].try_into().unwrap()) as usize;
            let body = data.get(8..8 + clen).ok_or(SpaError::Decompress)?;
            let mut frame = Vec::try_with_cap(4 + body.len())?;
            frame.try_extend_from_slice(&[0x28, 0xB5, 0x2F, 0xFD])?;
            frame.try_extend_from_slice(body)?;
            let mut out = try_vec![0u8; lsize]?;
            let n = ruzstd::decoding::FrameDecoder::new()
                .decode_all(&frame, &mut out)
                .map_err(|_| SpaError::Decompress)?;
            if n != lsize {
                return Err(SpaError::Decompress);
            }
            Ok(out)
        }
        Some(
            CompressType::Gzip1
            | CompressType::Gzip2
            | CompressType::Gzip3
            | CompressType::Gzip4
            | CompressType::Gzip5
            | CompressType::Gzip6
            | CompressType::Gzip7
            | CompressType::Gzip8
            | CompressType::Gzip9,
        ) => {
            // ZFS "gzip" is a plain zlib stream.
            let out = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, lsize)
                .map_err(|_| SpaError::Decompress)?;
            if out.len() != lsize {
                return Err(SpaError::Decompress);
            }
            Ok(out)
        }
        Some(CompressType::Lzjb) => lzjb_decompress(data, lsize),
        Some(CompressType::Zle) => zle_decompress(data, lsize),
        _ => Err(SpaError::Unsupported("compression algorithm")),
    }
}

/// Port of `zfs_lzjb_decompress_buf`.
//
// `dst` is pre-reserved to `lsize` and every write is guarded by
// `dst.len() < lsize`, so the pushes below never reallocate and cannot
// abort — hence the allow of the otherwise-infallible Vec::push.
#[allow(clippy::disallowed_methods)]
fn lzjb_decompress(src: &[u8], lsize: usize) -> Result<Vec<u8>> {
    const MATCH_BITS: u32 = 6;
    const MATCH_MIN: usize = 3;
    const OFFSET_MASK: usize = (1 << (16 - MATCH_BITS)) - 1;

    let mut dst = Vec::try_with_cap(lsize)?;
    let mut s = 0usize;
    let mut copymap = 0u8;
    let mut copymask = 1u16 << 7;
    while dst.len() < lsize {
        copymask <<= 1;
        if copymask == 1 << 8 {
            copymask = 1;
            copymap = *src.get(s).ok_or(SpaError::Decompress)?;
            s += 1;
        }
        if copymap & copymask as u8 != 0 {
            let b0 = *src.get(s).ok_or(SpaError::Decompress)? as usize;
            let b1 = *src.get(s + 1).ok_or(SpaError::Decompress)? as usize;
            s += 2;
            let mut mlen = (b0 >> (8 - MATCH_BITS as usize)) + MATCH_MIN;
            let offset = ((b0 << 8) | b1) & OFFSET_MASK;
            let mut cpy = dst.len().checked_sub(offset).ok_or(SpaError::Decompress)?;
            while mlen > 0 && dst.len() < lsize {
                let byte = dst[cpy];
                dst.push(byte);
                cpy += 1;
                mlen -= 1;
            }
        } else {
            dst.push(*src.get(s).ok_or(SpaError::Decompress)?);
            s += 1;
        }
    }
    Ok(dst)
}

/// Port of `zfs_zle_decompress_buf` (ZFS uses level 64).
//
// As in `lzjb_decompress`, `dst` is pre-reserved to `lsize` and every
// write is bounds-checked against it, so these never reallocate.
#[allow(clippy::disallowed_methods)]
fn zle_decompress(src: &[u8], lsize: usize) -> Result<Vec<u8>> {
    const N: usize = 64;
    let mut dst = Vec::try_with_cap(lsize)?;
    let mut s = 0usize;
    while s < src.len() && dst.len() < lsize {
        let len = 1 + src[s] as usize;
        s += 1;
        if len <= N {
            let lit = src.get(s..s + len).ok_or(SpaError::Decompress)?;
            if dst.len() + len > lsize {
                return Err(SpaError::Decompress);
            }
            dst.extend_from_slice(lit);
            s += len;
        } else {
            let zeros = len - N;
            if dst.len() + zeros > lsize {
                return Err(SpaError::Decompress);
            }
            dst.resize(dst.len() + zeros, 0);
        }
    }
    if dst.len() != lsize {
        return Err(SpaError::Decompress);
    }
    Ok(dst)
}
