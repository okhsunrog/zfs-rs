//! Vdev labels: four 256 KiB copies per vdev (two at the front, two at the
//! back), each holding the pool config as an XDR nvlist plus a ring of
//! uberblocks. This is where pool import starts.
//!
//! Layout of one label:
//! ```text
//!   0 KiB   +--------------------+
//!           | blank (8 KiB)      |  vl_pad1
//!   8 KiB   | boot env (8 KiB)   |  vl_be
//!  16 KiB   | nvlist config      |  vl_vdev_phys (112 KiB, ZEC-tailed)
//! 128 KiB   | uberblock ring     |  (128 KiB, per-slot ZEC)
//! 256 KiB   +--------------------+
//! ```

use alloc::vec::Vec;

use crate::checksum::{ZioCksum, sha256};
use crate::nvlist::NvList;
use crate::uberblock::{MAX_UBERBLOCK_SHIFT, UBERBLOCK_SHIFT, Uberblock};
use crate::{Error, Result};

pub const LABEL_SIZE: u64 = 256 * 1024;
pub const LABEL_COUNT: usize = 4;
pub const VDEV_PHYS_OFFSET: usize = 16 * 1024;
pub const VDEV_PHYS_SIZE: usize = 112 * 1024;
pub const UB_RING_OFFSET: usize = 128 * 1024;
pub const UB_RING_SIZE: usize = 128 * 1024;

/// `zio_eck_t`: embedded checksum tail (magic + zio_cksum_t).
pub const ZEC_SIZE: usize = 40;
pub const ZEC_MAGIC: u64 = 0x0210da7ab10c7a11;

/// Whether an embedded (ZEC) label checksum verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CksumStatus {
    Good,
    Bad,
    /// No ZEC magic present (slot never written).
    Missing,
}

#[derive(Debug, Clone)]
pub struct UbSlot {
    pub index: usize,
    pub uberblock: Uberblock,
    pub cksum: CksumStatus,
}

/// One parsed vdev label.
#[derive(Debug, Clone)]
pub struct Label {
    /// Which of the four label copies this is (0..=3).
    pub index: usize,
    /// Byte offset of the label on the vdev.
    pub offset: u64,
    pub config: NvList,
    pub config_cksum: CksumStatus,
    /// Valid uberblocks found in the ring, in slot order.
    pub uberblocks: Vec<UbSlot>,
}

/// Byte offsets of the four label copies on a vdev of `psize` bytes
/// (psize is aligned down to the label size, as the kernel does).
pub fn label_offsets(psize: u64) -> [u64; LABEL_COUNT] {
    let aligned = psize & !(LABEL_SIZE - 1);
    [0, LABEL_SIZE, aligned - 2 * LABEL_SIZE, aligned - LABEL_SIZE]
}

/// Verify a ZEC-tailed block: the checksum is SHA-256 over the whole buffer
/// with the cksum words replaced by a verifier holding the block's absolute
/// byte offset on the vdev.
fn verify_zec(buf: &[u8], disk_offset: u64) -> CksumStatus {
    let eck_at = buf.len() - ZEC_SIZE;
    let magic = u64::from_le_bytes(buf[eck_at..eck_at + 8].try_into().unwrap());
    if magic != ZEC_MAGIC {
        return CksumStatus::Missing;
    }
    let mut expected: ZioCksum = [0; 4];
    for (i, word) in expected.iter_mut().enumerate() {
        let at = eck_at + 8 + i * 8;
        *word = u64::from_le_bytes(buf[at..at + 8].try_into().unwrap());
    }
    let mut work = buf.to_vec();
    work[eck_at + 8..eck_at + 16].copy_from_slice(&disk_offset.to_le_bytes());
    work[eck_at + 16..eck_at + 40].fill(0);
    if sha256(&work) == expected {
        CksumStatus::Good
    } else {
        CksumStatus::Bad
    }
}

/// Parse one 256 KiB label copy. `offset` is where this copy sits on the
/// vdev (needed as the checksum verifier).
pub fn parse_label(buf: &[u8], index: usize, offset: u64) -> Result<Label> {
    if buf.len() < LABEL_SIZE as usize {
        return Err(Error::Truncated);
    }
    let phys = &buf[VDEV_PHYS_OFFSET..VDEV_PHYS_OFFSET + VDEV_PHYS_SIZE];
    let config_cksum = verify_zec(phys, offset + VDEV_PHYS_OFFSET as u64);
    let config = NvList::parse(&phys[..VDEV_PHYS_SIZE - ZEC_SIZE])?;

    // Uberblock slot size depends on the vdev's ashift, from the config.
    let ashift = config
        .get_list("vdev_tree")
        .and_then(|vt| vt.get_u64("ashift"))
        .unwrap_or(12) as u32;
    let ub_shift = ashift.clamp(UBERBLOCK_SHIFT, MAX_UBERBLOCK_SHIFT);
    let slot_size = 1usize << ub_shift;

    let ring = &buf[UB_RING_OFFSET..UB_RING_OFFSET + UB_RING_SIZE];
    let mut uberblocks = Vec::new();
    for (i, slot) in ring.chunks_exact(slot_size).enumerate() {
        match Uberblock::parse(slot) {
            Ok(ub) => {
                let slot_offset = offset + (UB_RING_OFFSET + i * slot_size) as u64;
                uberblocks.push(UbSlot {
                    index: i,
                    uberblock: ub,
                    cksum: verify_zec(slot, slot_offset),
                });
            }
            Err(Error::BadMagic(_)) => continue,
            Err(e) => return Err(e),
        }
    }

    Ok(Label { index, offset, config, config_cksum, uberblocks })
}

impl Label {
    /// The best (highest-txg, checksum-verified) uberblock in this label.
    pub fn best_uberblock(&self) -> Option<&UbSlot> {
        self.uberblocks
            .iter()
            .filter(|s| s.cksum == CksumStatus::Good)
            .max_by_key(|s| s.uberblock.txg)
    }
}
