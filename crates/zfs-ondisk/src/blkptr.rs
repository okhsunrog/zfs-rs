//! Block pointers (`blkptr_t`): 128 bytes locating up to three copies of a
//! block, plus size/compression/checksum/type metadata packed in bit fields.
//!
//! Only little-endian-written ("native" on x86/arm) pointers are decoded;
//! `parse` reports the byte order so callers can reject swapped pools.

use crate::{Error, Result};

pub const SPA_BLKPTR_SIZE: usize = 128;
/// Sizes and offsets in DVAs/props are stored in units of 512-byte sectors.
pub const SPA_MINBLOCKSHIFT: u32 = 9;

fn bf64(word: u64, low: u32, len: u32) -> u64 {
    (word >> low) & ((1u64 << len) - 1)
}

/// Data Virtual Address: one copy's location (vdev, byte offset, allocated
/// size).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dva {
    pub vdev: u32,
    /// Byte offset on the vdev, *excluding* the 4M label start area
    /// (callers add `VDEV_LABEL_START_SIZE` when reading).
    pub offset: u64,
    /// Allocated bytes (for gang blocks: total for all segments).
    pub asize: u64,
    pub gang: bool,
}

impl Dva {
    fn parse(bytes: &[u8; 16]) -> Option<Dva> {
        let w0 = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let w1 = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let asize = bf64(w0, 0, 24) << SPA_MINBLOCKSHIFT;
        if asize == 0 {
            return None; // unallocated DVA slot
        }
        Some(Dva {
            vdev: bf64(w0, 32, 24) as u32,
            offset: bf64(w1, 0, 63) << SPA_MINBLOCKSHIFT,
            asize,
            gang: bf64(w1, 63, 1) != 0,
        })
    }
}

/// `dmu_object_type_t` — kept as a raw id plus a name lookup for now; the
/// full enum comes with the DMU layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjType(pub u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ChecksumType {
    Inherit = 0,
    On = 1,
    Off = 2,
    Label = 3,
    GangHeader = 4,
    Zilog = 5,
    Fletcher2 = 6,
    Fletcher4 = 7,
    Sha256 = 8,
    Zilog2 = 9,
    NoParity = 10,
    Sha512 = 11,
    Skein = 12,
    Edonr = 13,
    Blake3 = 14,
}

impl ChecksumType {
    pub fn from_raw(raw: u8) -> Option<ChecksumType> {
        use ChecksumType::*;
        Some(match raw {
            0 => Inherit,
            1 => On,
            2 => Off,
            3 => Label,
            4 => GangHeader,
            5 => Zilog,
            6 => Fletcher2,
            7 => Fletcher4,
            8 => Sha256,
            9 => Zilog2,
            10 => NoParity,
            11 => Sha512,
            12 => Skein,
            13 => Edonr,
            14 => Blake3,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CompressType {
    Inherit = 0,
    On = 1,
    Off = 2,
    Lzjb = 3,
    Empty = 4,
    Gzip1 = 5,
    Gzip2 = 6,
    Gzip3 = 7,
    Gzip4 = 8,
    Gzip5 = 9,
    Gzip6 = 10,
    Gzip7 = 11,
    Gzip8 = 12,
    Gzip9 = 13,
    Zle = 14,
    Lz4 = 15,
    Zstd = 16,
}

impl CompressType {
    pub fn from_raw(raw: u8) -> Option<CompressType> {
        use CompressType::*;
        Some(match raw {
            0 => Inherit,
            1 => On,
            2 => Off,
            3 => Lzjb,
            4 => Empty,
            5 => Gzip1,
            6 => Gzip2,
            7 => Gzip3,
            8 => Gzip4,
            9 => Gzip5,
            10 => Gzip6,
            11 => Gzip7,
            12 => Gzip8,
            13 => Gzip9,
            14 => Zle,
            15 => Lz4,
            16 => Zstd,
            _ => return None,
        })
    }
}

/// Any parsed block pointer: a hole (no data written), a normal pointer to
/// on-disk data, or an embedded pointer carrying its payload inline.
#[derive(Debug, Clone, PartialEq)]
pub enum Bp {
    Hole,
    Normal(BlockPtr),
    Embedded(EmbeddedBp),
}

impl Bp {
    /// Parse a 128-byte blkptr written by a little-endian system.
    pub fn parse(bytes: &[u8]) -> Result<Bp> {
        let bytes: &[u8; SPA_BLKPTR_SIZE] =
            bytes.get(..SPA_BLKPTR_SIZE).ok_or(Error::Truncated)?.try_into().unwrap();
        let prop = u64::from_le_bytes(bytes[48..56].try_into().unwrap());
        if bf64(prop, 39, 1) != 0 {
            return Ok(Bp::Embedded(EmbeddedBp::parse(bytes)?));
        }
        match BlockPtr::parse(bytes)? {
            Some(bp) if bp.dvas.iter().any(|d| d.is_some()) => Ok(Bp::Normal(bp)),
            _ => Ok(Bp::Hole),
        }
    }

    pub fn as_normal(&self) -> Option<&BlockPtr> {
        match self {
            Bp::Normal(bp) => Some(bp),
            _ => None,
        }
    }
}

/// An embedded block pointer: up to 112 bytes of (possibly compressed)
/// payload stored in the blkptr itself instead of on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddedBp {
    /// Logical size in bytes (max `1 << 25`).
    pub lsize: u32,
    /// Payload length in bytes (max 112).
    pub psize: u8,
    pub compress: u8,
    /// BP_EMBEDDED_TYPE_*: 0 = data.
    pub etype: u8,
    /// The raw payload: `psize` bytes gathered from the payload words.
    pub payload: [u8; 112],
}

impl EmbeddedBp {
    fn parse(bytes: &[u8; SPA_BLKPTR_SIZE]) -> Result<EmbeddedBp> {
        let prop = u64::from_le_bytes(bytes[48..56].try_into().unwrap());
        // Payload lives in every word except blk_prop (word 6) and the
        // logical-birth word (word 10).
        let mut payload = [0u8; 112];
        payload[0..48].copy_from_slice(&bytes[0..48]);
        payload[48..72].copy_from_slice(&bytes[56..80]);
        payload[72..112].copy_from_slice(&bytes[88..128]);
        let psize = bf64(prop, 25, 7) as u8 + 1;
        if psize as usize > 112 {
            return Err(Error::Corrupt("embedded bp psize > payload capacity"));
        }
        Ok(EmbeddedBp {
            lsize: bf64(prop, 0, 25) as u32 + 1,
            psize,
            compress: bf64(prop, 32, 7) as u8,
            etype: bf64(prop, 40, 8) as u8,
            payload,
        })
    }

    pub fn compress_type(&self) -> Option<CompressType> {
        CompressType::from_raw(self.compress)
    }
}

/// A decoded, non-embedded block pointer.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockPtr {
    pub dvas: [Option<Dva>; 3],
    /// Logical (uncompressed) size in bytes.
    pub lsize: u64,
    /// Physical (compressed) size in bytes.
    pub psize: u64,
    pub compress: u8,
    pub checksum: u8,
    /// DMU object type of the pointed-to block.
    pub obj_type: ObjType,
    /// Indirection level (0 = data block).
    pub level: u8,
    pub dedup: bool,
    pub encrypted: bool,
    /// txg the physical block was born (0 = same as `birth`).
    pub phys_birth: u64,
    /// txg the logical block was born.
    pub birth: u64,
    /// Number of non-hole blkptrs below this one.
    pub fill: u64,
    pub cksum: [u64; 4],
}

impl BlockPtr {
    /// Whether all DVA slots are empty and birth is zero (a hole).
    pub fn is_hole(&self) -> bool {
        self.birth == 0 && self.dvas.iter().all(|d| d.is_none())
    }

    pub fn checksum_type(&self) -> Option<ChecksumType> {
        ChecksumType::from_raw(self.checksum)
    }

    pub fn compress_type(&self) -> Option<CompressType> {
        CompressType::from_raw(self.compress)
    }

    /// Parse a 128-byte blkptr written by a little-endian system.
    ///
    /// Returns `Ok(None)` for embedded blkptrs (payload stored in the bp
    /// itself; decoding those comes with the DMU layer).
    pub fn parse(bytes: &[u8]) -> Result<Option<BlockPtr>> {
        let bytes: &[u8; SPA_BLKPTR_SIZE] =
            bytes.get(..SPA_BLKPTR_SIZE).ok_or(Error::Truncated)?.try_into().unwrap();
        let word = |i: usize| u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());

        let prop = word(6);
        if bf64(prop, 39, 1) != 0 {
            return Ok(None); // embedded
        }
        // BYTEORDER bit set means little-endian writer; our LE word reads
        // only make sense in that case. An all-zero bp (hole) is fine.
        if prop != 0 && bf64(prop, 63, 1) == 0 {
            return Err(Error::ByteswappedUnsupported);
        }

        let mut dvas = [None; 3];
        for (i, dva) in dvas.iter_mut().enumerate() {
            *dva = Dva::parse(bytes[i * 16..(i + 1) * 16].try_into().unwrap());
        }

        Ok(Some(BlockPtr {
            dvas,
            lsize: (bf64(prop, 0, 16) + 1) << SPA_MINBLOCKSHIFT,
            psize: (bf64(prop, 16, 16) + 1) << SPA_MINBLOCKSHIFT,
            compress: bf64(prop, 32, 7) as u8,
            checksum: bf64(prop, 40, 8) as u8,
            obj_type: ObjType(bf64(prop, 48, 8) as u8),
            level: bf64(prop, 56, 5) as u8,
            encrypted: bf64(prop, 61, 1) != 0,
            dedup: bf64(prop, 62, 1) != 0,
            phys_birth: word(9),
            birth: word(10),
            fill: word(11),
            cksum: [word(12), word(13), word(14), word(15)],
        }))
    }
}
