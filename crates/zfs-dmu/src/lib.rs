//! DMU layer: objects sets, dnodes, ZAP, and DSL dataset traversal.
//!
//! `no_std + alloc`; all I/O is delegated to `zfs-spa`. This is enough of
//! the DMU to import a pool: open the MOS from the uberblock's rootbp, read
//! objects through their indirect trees, look names up in (micro) ZAPs, and
//! walk the DSL directory tree to enumerate datasets.

#![deny(clippy::disallowed_methods, clippy::disallowed_macros)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

use zfs_alloc::{TryCollect, TrySlice, TryString, TryVec, try_vec};
use zfs_ondisk::blkptr::Bp;
use zfs_spa::{Spa, SpaError, Vdev};

pub const DNODE_SIZE: usize = 512;
pub const DNODE_CORE_SIZE: usize = 64;
/// `os_type` offset in `objset_phys_t`: meta dnode (512) + zil header (192).
const OS_TYPE_OFFSET: usize = 704;

#[derive(Debug, Clone, PartialEq)]
pub enum DmuError {
    Spa(SpaError),
    Ondisk(zfs_ondisk::Error),
    Corrupt(&'static str),
    Unsupported(&'static str),
    /// Object number beyond the object set, or ZAP name not present.
    NotFound,
    /// Memory allocation failed.
    Alloc,
}

impl From<zfs_alloc::AllocError> for DmuError {
    fn from(_: zfs_alloc::AllocError) -> Self {
        DmuError::Alloc
    }
}

impl From<SpaError> for DmuError {
    fn from(e: SpaError) -> Self {
        DmuError::Spa(e)
    }
}

impl From<zfs_ondisk::Error> for DmuError {
    fn from(e: zfs_ondisk::Error) -> Self {
        DmuError::Ondisk(e)
    }
}

pub type Result<T> = core::result::Result<T, DmuError>;

/// Parsed `dnode_phys_t`.
#[derive(Debug, Clone)]
pub struct DnodePhys {
    pub obj_type: u8,
    pub indblkshift: u8,
    pub nlevels: u8,
    pub nblkptr: u8,
    pub bonustype: u8,
    pub flags: u8,
    pub datablkszsec: u16,
    pub bonuslen: u16,
    pub extra_slots: u8,
    pub maxblkid: u64,
    pub used: u64,
    pub blkptrs: Vec<Bp>,
    pub bonus: Vec<u8>,
    /// The spill blkptr (`DN_SPILL_BLKPTR`), present when the SA data
    /// overflowed the bonus (`DNODE_FLAG_SPILL_BLKPTR`).
    pub spill: Option<Bp>,
}

/// `DNODE_FLAG_SPILL_BLKPTR`.
const DNODE_FLAG_SPILL_BLKPTR: u8 = 1 << 2;

impl DnodePhys {
    pub fn parse(bytes: &[u8]) -> Result<DnodePhys> {
        if bytes.len() < DNODE_SIZE {
            return Err(DmuError::Corrupt("dnode buffer too short"));
        }
        let nblkptr = bytes[3];
        if !(1..=3).contains(&nblkptr) {
            return Err(DmuError::Corrupt("dnode nblkptr out of range"));
        }
        // Bound the fields later used as shift amounts / loop extents so a
        // corrupted dnode can't overflow shifts or run the walker wild.
        if bytes[1] > 24 {
            return Err(DmuError::Corrupt("dnode indblkshift out of range"));
        }
        if bytes[2] > 30 {
            return Err(DmuError::Corrupt("dnode nlevels out of range"));
        }
        let bonuslen = u16::from_le_bytes(bytes[10..12].try_into().unwrap());
        let bonus_off = DNODE_CORE_SIZE + nblkptr as usize * 128;
        let extra_slots = bytes[12];
        let dnode_len = DNODE_SIZE * (1 + extra_slots as usize);
        // The bonus must fit both the logical dnode and the buffer we were
        // handed (extra_slots may claim more space than is present).
        let bonus_end = bonus_off + bonuslen as usize;
        if bonus_end > dnode_len || bonus_end > bytes.len() {
            return Err(DmuError::Corrupt("dnode bonus overflows dnode"));
        }
        let mut blkptrs = Vec::try_with_cap(nblkptr as usize)?;
        for i in 0..nblkptr as usize {
            blkptrs.try_push(Bp::parse(&bytes[DNODE_CORE_SIZE + i * 128..])?)?;
        }
        let flags = bytes[7];
        // The spill bp is the last 128 bytes of the (possibly multi-slot)
        // dnode. We only have the slots present in `bytes`.
        let spill = if flags & DNODE_FLAG_SPILL_BLKPTR != 0 && dnode_len >= 128 {
            let at = dnode_len - 128;
            (at + 128 <= bytes.len()).then(|| Bp::parse(&bytes[at..])).transpose()?
        } else {
            None
        };
        Ok(DnodePhys {
            obj_type: bytes[0],
            indblkshift: bytes[1],
            nlevels: bytes[2],
            nblkptr,
            bonustype: bytes[4],
            flags,
            datablkszsec: u16::from_le_bytes(bytes[8..10].try_into().unwrap()),
            bonuslen,
            extra_slots,
            maxblkid: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            used: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
            blkptrs,
            bonus: bytes[bonus_off..bonus_off + bonuslen as usize].try_to_vec()?,
            spill,
        })
    }

    pub fn is_allocated(&self) -> bool {
        self.obj_type != 0
    }

    /// Data block size in bytes.
    pub fn datablksz(&self) -> usize {
        self.datablkszsec as usize * 512
    }
}

/// An open object set (the MOS or a dataset's objset).
pub struct Objset<'a, V: Vdev> {
    spa: &'a Spa<V>,
    pub meta_dnode: DnodePhys,
    pub os_type: u64,
}

impl<'a, V: Vdev> Objset<'a, V> {
    /// Open an object set from the bp of its `objset_phys_t` (e.g. an
    /// uberblock rootbp or a DSL dataset's `ds_bp`).
    pub fn open(spa: &'a Spa<V>, bp: &Bp) -> Result<Objset<'a, V>> {
        let phys = spa.read_bp(bp)?;
        if phys.len() < OS_TYPE_OFFSET + 8 {
            return Err(DmuError::Corrupt("objset_phys too short"));
        }
        Ok(Objset {
            spa,
            meta_dnode: DnodePhys::parse(&phys[0..DNODE_SIZE])?,
            os_type: u64::from_le_bytes(
                phys[OS_TYPE_OFFSET..OS_TYPE_OFFSET + 8].try_into().unwrap(),
            ),
        })
    }

    /// Resolve the level-0 bp of logical block `blkid`, descending the
    /// indirect tree.
    pub fn block_bp(&self, dn: &DnodePhys, blkid: u64) -> Result<Bp> {
        if dn.nlevels == 0 {
            return Err(DmuError::Corrupt("dnode with zero levels"));
        }
        // Bits of blkid covered per indirect level: blkptrs per block.
        let epbs = dn.indblkshift.saturating_sub(7) as u64;
        let top_shift = epbs * (dn.nlevels as u64 - 1);
        let top_idx = (blkid >> top_shift) as usize;
        if top_idx >= dn.nblkptr as usize {
            return Err(DmuError::NotFound);
        }
        let mut bp = dn.blkptrs[top_idx].clone();
        for level in (1..dn.nlevels as u64).rev() {
            if matches!(bp, Bp::Hole) {
                return Ok(Bp::Hole);
            }
            let ind = self.spa.read_bp(&bp)?;
            let idx = ((blkid >> (epbs * (level - 1))) & ((1 << epbs) - 1)) as usize;
            bp = Bp::parse(ind.get(idx * 128..).ok_or(DmuError::Corrupt(
                "indirect block too short",
            ))?)?;
        }
        Ok(bp)
    }

    /// Read logical block `blkid` of an object. Holes read back as zeros.
    pub fn read_block(&self, dn: &DnodePhys, blkid: u64) -> Result<Vec<u8>> {
        match self.block_bp(dn, blkid)? {
            Bp::Hole => Ok(try_vec![0u8; dn.datablksz()]?),
            bp => Ok(self.spa.read_bp(&bp)?),
        }
    }

    /// Read (verify + decompress) the block behind a bp — e.g. a dnode's
    /// spill block.
    pub fn read_bp(&self, bp: &Bp) -> Result<Vec<u8>> {
        Ok(self.spa.read_bp(bp)?)
    }

    /// Read object `obj`'s dnode out of this object set's dnode array.
    pub fn read_dnode(&self, obj: u64) -> Result<DnodePhys> {
        let per_block = (self.meta_dnode.datablksz() / DNODE_SIZE) as u64;
        let block = self.read_block(&self.meta_dnode, obj / per_block)?;
        let slot = (obj % per_block) as usize;
        DnodePhys::parse(
            block
                .get(slot * DNODE_SIZE..)
                .ok_or(DmuError::Corrupt("dnode slot beyond block"))?,
        )
    }
}

pub mod zap {
    //! ZAP (name -> value) objects: micro ZAP (single block of fixed
    //! 64-byte entries) and fat ZAP (hashed leaf blocks of 24-byte chunks).
    //! Enumeration only reads u64-valued entries, which is all the MOS/DSL
    //! traversal needs.

    use super::*;

    const ZBT_MICRO: u64 = (1 << 63) + 3;
    const ZBT_HEADER: u64 = (1 << 63) + 1;
    const ZBT_LEAF: u64 = 1 << 63;
    const MZAP_ENT_LEN: usize = 64;

    const ZAP_LEAF_MAGIC: u32 = 0x2AB1EAF;
    const ZAP_LEAF_CHUNKSIZE: usize = 24;
    const ZAP_LEAF_ARRAY_BYTES: usize = ZAP_LEAF_CHUNKSIZE - 3;
    const ZAP_CHUNK_ENTRY: u8 = 252;
    const ZAP_CHUNK_ARRAY: u8 = 251;
    const CHAIN_END: u16 = 0xffff;

    /// A ZAP value in raw form: `intlen`-sized big-endian integers.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct RawValue {
        pub intlen: u8,
        pub data: Vec<u8>,
    }

    impl RawValue {
        /// The value as a single u64, when it is one.
        pub fn as_u64(&self) -> Option<u64> {
            (self.intlen == 8 && self.data.len() >= 8)
                .then(|| u64::from_be_bytes(self.data[0..8].try_into().unwrap()))
        }

        /// The value as a u16 array (e.g. SA layout attribute lists).
        /// `Ok(None)` if the value isn't a u16 array.
        pub fn as_u16s(&self) -> Result<Option<Vec<u16>>> {
            if self.intlen != 2 {
                return Ok(None);
            }
            let v = self
                .data
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes(c.try_into().unwrap()))
                .try_collect_vec()?;
            Ok(Some(v))
        }
    }

    /// Enumerate all entries of a ZAP object with raw values.
    pub fn raw_entries<V: Vdev>(
        os: &Objset<'_, V>,
        dn: &DnodePhys,
    ) -> Result<Vec<(String, RawValue)>> {
        let block = os.read_block(dn, 0)?;
        if block.len() < MZAP_ENT_LEN {
            return Err(DmuError::Corrupt("zap block too short"));
        }
        match u64::from_le_bytes(block[0..8].try_into().unwrap()) {
            ZBT_MICRO => micro_entries(&block),
            ZBT_HEADER => fat_entries(os, dn),
            _ => Err(DmuError::Corrupt("bad zap block type")),
        }
    }

    /// Enumerate the u64-valued entries of a ZAP object (non-u64 values are
    /// skipped), which is all the MOS/DSL/directory walks need.
    pub fn entries<V: Vdev>(
        os: &Objset<'_, V>,
        dn: &DnodePhys,
    ) -> Result<Vec<(String, u64)>> {
        raw_entries(os, dn)?
            .into_iter()
            .filter_map(|(name, v)| v.as_u64().map(|v| (name, v)))
            .try_collect_vec()
            .map_err(Into::into)
    }

    fn micro_entries(block: &[u8]) -> Result<Vec<(String, RawValue)>> {
        let mut out = Vec::new();
        for chunk in block[MZAP_ENT_LEN..].chunks_exact(MZAP_ENT_LEN) {
            let value = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
            let name = &chunk[14..];
            let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
            if len == 0 {
                continue;
            }
            let name = core::str::from_utf8(&name[..len])
                .map_err(|_| DmuError::Corrupt("non-UTF-8 zap name"))?;
            out.try_push((
                String::try_from_str(name)?,
                RawValue { intlen: 8, data: value.to_be_bytes().as_slice().try_to_vec()? },
            ))?;
        }
        Ok(out)
    }

    /// Fat ZAP: scan every block after the header for ZBT_LEAF blocks
    /// (pointer-table blocks have a different type and are skipped) and
    /// collect their ENTRY chunks.
    fn fat_entries<V: Vdev>(
        os: &Objset<'_, V>,
        dn: &DnodePhys,
    ) -> Result<Vec<(String, RawValue)>> {
        let mut out = Vec::new();
        for blkid in 1..=dn.maxblkid {
            let block = os.read_block(dn, blkid)?;
            if block.len() < 48
                || u64::from_le_bytes(block[0..8].try_into().unwrap()) != ZBT_LEAF
            {
                continue;
            }
            leaf_entries(&block, &mut out)?;
        }
        Ok(out)
    }

    fn leaf_entries(block: &[u8], out: &mut Vec<(String, RawValue)>) -> Result<()> {
        // The layout math below assumes a power-of-two block of at least
        // 512 bytes; anything else is a corrupted zap object.
        if block.len() < 512 || !block.len().is_power_of_two() {
            return Err(DmuError::Corrupt("bad zap leaf block size"));
        }
        if u32::from_le_bytes(block[24..28].try_into().unwrap()) != ZAP_LEAF_MAGIC {
            return Err(DmuError::Corrupt("bad zap leaf magic"));
        }
        let bs = block.len().trailing_zeros();
        // Header (2 chunks worth), then the u16 hash table, then chunks.
        let hash_entries = 1usize << (bs - 5);
        let chunks_off = 48 + 2 * hash_entries;
        let nchunks = (block.len() - chunks_off) / ZAP_LEAF_CHUNKSIZE;
        let chunks = Chunks { block, chunks_off, nchunks };

        for i in 0..nchunks {
            let c = chunks.get(i)?;
            if c[0] != ZAP_CHUNK_ENTRY {
                continue;
            }
            let value_intlen = c[1];
            let name_chunk = u16::from_le_bytes(c[4..6].try_into().unwrap());
            let name_numints = u16::from_le_bytes(c[6..8].try_into().unwrap());
            let value_chunk = u16::from_le_bytes(c[8..10].try_into().unwrap());
            let value_numints = u16::from_le_bytes(c[10..12].try_into().unwrap());

            let name_bytes =
                read_array(&chunks, name_chunk, name_numints as usize)?;
            let name_len =
                name_bytes.iter().position(|&b| b == 0).unwrap_or(name_bytes.len());
            let name = core::str::from_utf8(&name_bytes[..name_len])
                .map_err(|_| DmuError::Corrupt("non-UTF-8 zap name"))?;

            // Fat ZAP array values are stored big-endian.
            let value_len = value_intlen as usize * value_numints as usize;
            let data = read_array(&chunks, value_chunk, value_len)?;
            out.try_push((String::try_from_str(name)?, RawValue { intlen: value_intlen, data }))?;
        }
        Ok(())
    }

    /// The chunk region of one leaf block.
    struct Chunks<'a> {
        block: &'a [u8],
        chunks_off: usize,
        nchunks: usize,
    }

    impl<'a> Chunks<'a> {
        fn get(&self, i: usize) -> Result<&'a [u8]> {
            if i >= self.nchunks {
                return Err(DmuError::Corrupt("zap chunk index out of range"));
            }
            let at = self.chunks_off + i * ZAP_LEAF_CHUNKSIZE;
            Ok(&self.block[at..at + ZAP_LEAF_CHUNKSIZE])
        }
    }

    /// Fuzzing entry point: exercise raw ZAP block parsers on arbitrary
    /// bytes. Not part of the API.
    #[doc(hidden)]
    pub fn fuzz_zap_block(block: &[u8]) {
        if block.len() >= MZAP_ENT_LEN {
            let _ = micro_entries(block);
        }
        let mut out = Vec::new();
        let _ = leaf_entries(block, &mut out);
    }

    /// Read `len` bytes from a chain of ARRAY chunks.
    // `bytes` is pre-reserved to `len` and the loop stops at `len`, so the
    // extend below stays within capacity and never reallocates.
    #[allow(clippy::disallowed_methods)]
    fn read_array(chunks: &Chunks<'_>, first: u16, len: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::try_with_cap(len)?;
        let mut next = first;
        while bytes.len() < len {
            if next == CHAIN_END {
                return Err(DmuError::Corrupt("zap array chain ends early"));
            }
            let c = chunks.get(next as usize)?;
            if c[0] != ZAP_CHUNK_ARRAY {
                return Err(DmuError::Corrupt("zap array chain hits non-array"));
            }
            let take = ZAP_LEAF_ARRAY_BYTES.min(len - bytes.len());
            // Within the reserved `len`, so this cannot reallocate.
            bytes.extend_from_slice(&c[1..1 + take]);
            next = u16::from_le_bytes(c[22..24].try_into().unwrap());
        }
        Ok(bytes)
    }

    /// Look one name up in a ZAP object, returning its u64 value.
    ///
    /// Micro ZAPs are a single-block scan. Fat ZAPs use the hash path
    /// (salt+CRC64 hash -> pointer table -> one leaf -> hash chain), which
    /// is O(1) instead of scanning every leaf; anything the fast path
    /// doesn't handle falls back to a full scan, so correctness never
    /// depends on it.
    pub fn lookup<V: Vdev>(
        os: &Objset<'_, V>,
        dn: &DnodePhys,
        name: &str,
    ) -> Result<u64> {
        let block = os.read_block(dn, 0)?;
        if block.len() < MZAP_ENT_LEN {
            return Err(DmuError::Corrupt("zap block too short"));
        }
        match u64::from_le_bytes(block[0..8].try_into().unwrap()) {
            ZBT_MICRO => micro_entries(&block)?
                .into_iter()
                .find(|(n, _)| n == name)
                .and_then(|(_, v)| v.as_u64())
                .ok_or(DmuError::NotFound),
            ZBT_HEADER => match fat_lookup(os, dn, &block, name)? {
                Some(v) => v.as_u64().ok_or(DmuError::NotFound),
                None => Err(DmuError::NotFound),
            },
            _ => Err(DmuError::Corrupt("bad zap block type")),
        }
    }

    // CRC64 (ECMA-182, reflected) used by the ZAP hash, poly ZFS_CRC64_POLY.
    const CRC64_POLY: u64 = 0xC96C5795D7870F42;

    const fn crc64_table() -> [u64; 256] {
        let mut t = [0u64; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u64;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 { (c >> 1) ^ CRC64_POLY } else { c >> 1 };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    }
    static CRC64: [u64; 256] = crc64_table();

    /// `zap_hash`: CRC64 over salt then the name bytes (excluding the NUL),
    /// keeping only the top `hashbits` bits.
    fn zap_hash(salt: u64, name: &str, hashbits: u32) -> u64 {
        let mut h = salt;
        for &b in name.as_bytes() {
            h = (h >> 8) ^ CRC64[((h ^ b as u64) & 0xff) as usize];
        }
        h & !((1u64 << (64 - hashbits)) - 1)
    }

    /// Fat ZAP hash lookup with a scan fallback. `block` is block 0.
    fn fat_lookup<V: Vdev>(
        os: &Objset<'_, V>,
        dn: &DnodePhys,
        block: &[u8],
        name: &str,
    ) -> Result<Option<RawValue>> {
        let scan = || -> Result<Option<RawValue>> {
            Ok(fat_entries(os, dn)?.into_iter().find(|(n, _)| n == name).map(|(_, v)| v))
        };
        let bsz = dn.datablksz();
        if !bsz.is_power_of_two() || block.len() < 104 {
            return scan();
        }
        let bshift = bsz.trailing_zeros();
        let u = |o: usize| u64::from_le_bytes(block[o..o + 8].try_into().unwrap());
        let zt_blk = u(16);
        let zt_numblks = u(24);
        let zt_shift = u(32) as u32;
        let salt = u(80);
        let flags = u(96);
        // Uint64/pre-hashed keys don't take a string name; leave to scan.
        if flags & 0b110 != 0 || zt_shift == 0 || zt_shift > 48 {
            return scan();
        }
        let hashbits = if flags & 1 != 0 { 48 } else { 28 };
        let h = zap_hash(salt, name, hashbits);
        let idx = (h >> (64 - zt_shift)) as usize;

        // Resolve idx -> leaf block id via the pointer table.
        let leaf_blk = if zt_numblks == 0 {
            // Embedded in block 0's second half.
            let word = (1usize << (bshift - 4)) + idx;
            let at = word * 8;
            if at + 8 > block.len() {
                return scan();
            }
            u64::from_le_bytes(block[at..at + 8].try_into().unwrap())
        } else {
            let per_blk = bsz / 8;
            let pblk = zt_blk + (idx / per_blk) as u64;
            if pblk > dn.maxblkid {
                return scan();
            }
            let pt = os.read_block(dn, pblk)?;
            let at = (idx % per_blk) * 8;
            if at + 8 > pt.len() {
                return scan();
            }
            u64::from_le_bytes(pt[at..at + 8].try_into().unwrap())
        };

        if leaf_blk == 0 || leaf_blk > dn.maxblkid {
            return scan();
        }
        let leaf = os.read_block(dn, leaf_blk)?;
        if leaf.len() != bsz || u64::from_le_bytes(leaf[0..8].try_into().unwrap()) != ZBT_LEAF {
            return scan();
        }
        match leaf_hash_lookup(&leaf, h, name)? {
            Some(v) => Ok(Some(v)),
            // Not in the expected leaf: fall back rather than trust our math.
            None => scan(),
        }
    }

    /// Search one leaf block's hash bucket chain for `name` (hash `h`).
    fn leaf_hash_lookup(leaf: &[u8], h: u64, name: &str) -> Result<Option<RawValue>> {
        let bshift = leaf.len().trailing_zeros();
        let leaf_hash_shift = bshift - 5;
        let n_hash = 1usize << leaf_hash_shift;
        let prefix_len = u16::from_le_bytes(leaf[32..34].try_into().unwrap()) as u32;
        let chunks_off = 48 + 2 * n_hash;
        if chunks_off > leaf.len() {
            return Err(DmuError::Corrupt("zap leaf hash table too large"));
        }
        let nchunks = (leaf.len() - chunks_off) / ZAP_LEAF_CHUNKSIZE;
        let chunks = Chunks { block: leaf, chunks_off, nchunks };

        let shift = 64 - leaf_hash_shift - prefix_len;
        let hashidx = ((n_hash as u64 - 1) & (h >> shift)) as usize;
        let mut chunk = u16::from_le_bytes(
            leaf[48 + hashidx * 2..48 + hashidx * 2 + 2].try_into().unwrap(),
        );

        let mut guard = 0;
        while chunk != CHAIN_END {
            guard += 1;
            if guard > nchunks {
                return Err(DmuError::Corrupt("zap leaf chain loops"));
            }
            let c = chunks.get(chunk as usize)?;
            if c[0] != ZAP_CHUNK_ENTRY {
                return Err(DmuError::Corrupt("zap chain hits non-entry"));
            }
            let le_next = u16::from_le_bytes(c[2..4].try_into().unwrap());
            let name_chunk = u16::from_le_bytes(c[4..6].try_into().unwrap());
            let name_numints = u16::from_le_bytes(c[6..8].try_into().unwrap());
            let value_chunk = u16::from_le_bytes(c[8..10].try_into().unwrap());
            let value_numints = u16::from_le_bytes(c[10..12].try_into().unwrap());
            let value_intlen = c[1];
            let le_hash = u64::from_le_bytes(c[16..24].try_into().unwrap());

            if le_hash == h {
                let nm = read_array(&chunks, name_chunk, name_numints as usize)?;
                let nlen = nm.iter().position(|&b| b == 0).unwrap_or(nm.len());
                if nm[..nlen] == *name.as_bytes() {
                    let vlen = value_intlen as usize * value_numints as usize;
                    let data = read_array(&chunks, value_chunk, vlen)?;
                    return Ok(Some(RawValue { intlen: value_intlen, data }));
                }
            }
            chunk = le_next;
        }
        Ok(None)
    }
}

pub mod dsl {
    //! DSL directory/dataset structures (dnode bonus payloads) and the
    //! dataset tree walk.

    use super::*;

    /// The MOS object directory is always object 1.
    pub const OBJECT_DIRECTORY: u64 = 1;

    /// Subset of `dsl_dir_phys_t` we need.
    #[derive(Debug, Clone, Copy)]
    pub struct DslDir {
        pub head_dataset_obj: u64,
        pub parent_obj: u64,
        pub child_dir_zapobj: u64,
        pub used_bytes: u64,
    }

    impl DslDir {
        pub fn parse(bonus: &[u8]) -> Result<DslDir> {
            if bonus.len() < 48 {
                return Err(DmuError::Corrupt("dsl_dir bonus too short"));
            }
            let u = |o: usize| u64::from_le_bytes(bonus[o..o + 8].try_into().unwrap());
            Ok(DslDir {
                head_dataset_obj: u(8),
                parent_obj: u(16),
                child_dir_zapobj: u(32),
                used_bytes: u(40),
            })
        }
    }

    /// Subset of `dsl_dataset_phys_t` we need.
    #[derive(Debug, Clone)]
    pub struct DslDataset {
        pub dir_obj: u64,
        pub prev_snap_obj: u64,
        pub snapnames_zapobj: u64,
        pub creation_time: u64,
        pub creation_txg: u64,
        pub referenced_bytes: u64,
        pub guid: u64,
        /// bp of the dataset's `objset_phys_t`.
        pub bp: Bp,
    }

    impl DslDataset {
        pub fn parse(bonus: &[u8]) -> Result<DslDataset> {
            if bonus.len() < 256 {
                return Err(DmuError::Corrupt("dsl_dataset bonus too short"));
            }
            let u = |o: usize| u64::from_le_bytes(bonus[o..o + 8].try_into().unwrap());
            Ok(DslDataset {
                dir_obj: u(0),
                prev_snap_obj: u(8),
                snapnames_zapobj: u(32),
                creation_time: u(48),
                creation_txg: u(56),
                referenced_bytes: u(72),
                guid: u(112),
                bp: Bp::parse(&bonus[128..256])?,
            })
        }
    }

    /// One enumerated dataset (a DSL directory and, if present, its head
    /// dataset).
    #[derive(Debug, Clone)]
    pub struct DatasetEntry {
        /// Full name, e.g. `pool/data/sub`.
        pub name: String,
        pub dir_obj: u64,
        pub head: Option<DslDataset>,
    }

    /// List the snapshots of a head dataset: its `snapnames_zapobj` maps
    /// each snapshot name to a MOS object whose bonus is the snapshot's
    /// own `dsl_dataset_phys_t` (with its own objset bp).
    pub fn list_snapshots<V: Vdev>(
        mos: &Objset<'_, V>,
        head: &DslDataset,
    ) -> Result<Vec<(String, DslDataset)>> {
        if head.snapnames_zapobj == 0 {
            return Ok(Vec::new());
        }
        let zap_dn = mos.read_dnode(head.snapnames_zapobj)?;
        let mut out = Vec::new();
        for (name, obj) in zap::entries(mos, &zap_dn)? {
            let dn = mos.read_dnode(obj)?;
            out.try_push((name, DslDataset::parse(&dn.bonus)?))?;
        }
        // sort_unstable avoids the temp-buffer allocation of stable sort.
        out.sort_unstable_by_key(|(_, ds)| ds.creation_txg);
        Ok(out)
    }

    /// Walk the DSL directory tree of the MOS, depth-first, returning all
    /// datasets under their full names. `pool_name` seeds the root name.
    pub fn list_datasets<V: Vdev>(
        mos: &Objset<'_, V>,
        pool_name: &str,
    ) -> Result<Vec<DatasetEntry>> {
        let obj_dir = mos.read_dnode(OBJECT_DIRECTORY)?;
        let root_dir_obj = zap::lookup(mos, &obj_dir, "root_dataset")?;
        let mut out = Vec::new();
        walk_dir(mos, root_dir_obj, String::try_from_str(pool_name)?, &mut out)?;
        Ok(out)
    }

    fn walk_dir<V: Vdev>(
        mos: &Objset<'_, V>,
        dir_obj: u64,
        name: String,
        out: &mut Vec<DatasetEntry>,
    ) -> Result<()> {
        let dir_dn = mos.read_dnode(dir_obj)?;
        let dir = DslDir::parse(&dir_dn.bonus)?;
        let head = if dir.head_dataset_obj != 0 {
            let head_dn = mos.read_dnode(dir.head_dataset_obj)?;
            Some(DslDataset::parse(&head_dn.bonus)?)
        } else {
            None
        };
        out.try_push(DatasetEntry {
            name: String::try_from_str(&name)?,
            dir_obj,
            head,
        })?;

        if dir.child_dir_zapobj != 0 {
            let child_zap = mos.read_dnode(dir.child_dir_zapobj)?;
            let mut children = zap::entries(mos, &child_zap)?;
            children.sort_unstable();
            for (child_name, child_obj) in children {
                let mut full = String::try_from_str(&name)?;
                full.try_push('/')?;
                full.try_push_str(&child_name)?;
                walk_dir(mos, child_obj, full, out)?;
            }
        }
        Ok(())
    }
}
