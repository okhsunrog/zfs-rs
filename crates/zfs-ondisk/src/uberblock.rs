//! Uberblocks: the root of the pool at a given txg, stored in a ring of
//! slots in each vdev label.

use crate::blkptr::BlockPtr;
use crate::{Error, Result};

pub const UBERBLOCK_MAGIC: u64 = 0x00bab10c;
/// Minimum uberblock slot shift (1 KiB); actual slot size is
/// `1 << clamp(ashift, 10, 13)`.
pub const UBERBLOCK_SHIFT: u32 = 10;
pub const MAX_UBERBLOCK_SHIFT: u32 = 13;
pub const MMP_MAGIC: u64 = 0xa11cea11;

#[derive(Debug, Clone, PartialEq)]
pub struct Uberblock {
    pub version: u64,
    /// txg of the sync that wrote this uberblock.
    pub txg: u64,
    /// Sum of all vdev guids; must match the config for import.
    pub guid_sum: u64,
    /// UTC seconds of last sync.
    pub timestamp: u64,
    /// Points to the MOS `objset_phys_t`. `None` if embedded (never in
    /// practice) or a hole (freshly initialized slot).
    pub rootbp: Option<BlockPtr>,
    pub software_version: u64,
    /// Multihost (MMP) delay in ns; 0 with valid mmp magic = MMP off.
    pub mmp_delay: Option<u64>,
    pub checkpoint_txg: u64,
}

impl Uberblock {
    /// Parse one uberblock slot. Returns `BadMagic` for empty/foreign slots
    /// (the ring is mostly uninitialized slots on young pools).
    pub fn parse(bytes: &[u8]) -> Result<Uberblock> {
        if bytes.len() < 208 {
            return Err(Error::Truncated);
        }
        let word =
            |i: usize| u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
        let magic = word(0);
        if magic != UBERBLOCK_MAGIC {
            if magic.swap_bytes() == UBERBLOCK_MAGIC {
                return Err(Error::ByteswappedUnsupported);
            }
            return Err(Error::BadMagic(magic));
        }
        let mmp_magic = word(22);
        Ok(Uberblock {
            version: word(1),
            txg: word(2),
            guid_sum: word(3),
            timestamp: word(4),
            rootbp: BlockPtr::parse(&bytes[40..168])?,
            software_version: word(21),
            mmp_delay: (mmp_magic == MMP_MAGIC).then(|| word(23)),
            checkpoint_txg: word(25),
        })
    }
}
