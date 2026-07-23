//! ZPL layer: the POSIX filesystem view of a ZFS dataset objset.
//!
//! Directories are ZAP objects (name -> object + type), file/dir metadata
//! lives in dnode bonus buffers as SA (system attribute) bundles, file
//! content is the object's data blocks. `no_std + alloc`; read-only.

#![deny(clippy::disallowed_methods, clippy::disallowed_macros)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

use zfs_alloc::{SortedMap, TryCollect, TrySlice, TryString, TryVec};
use zfs_dmu::{DmuError, Objset, zap};
use zfs_spa::Vdev;

/// Object number of the ZPL master node in every ZFS dataset objset.
pub const MASTER_NODE_OBJ: u64 = 1;
/// `dmu_objset_type_t` for a ZPL dataset.
pub const DMU_OST_ZFS: u64 = 2;
/// `DMU_OT_SA`: bonus type of SA-based znodes.
pub const DMU_OT_SA: u8 = 44;

const SA_MAGIC: u32 = 0x2F505A;

#[derive(Debug, Clone, PartialEq)]
pub enum ZplError {
    Dmu(DmuError),
    /// The objset is not a ZPL dataset.
    NotZpl,
    /// Path component not found.
    NotFound,
    /// Path component is not a directory.
    NotADirectory,
    /// Object is not a regular file.
    NotAFile,
    Corrupt(&'static str),
    Unsupported(&'static str),
    /// Memory allocation failed.
    Alloc,
}

impl From<zfs_alloc::AllocError> for ZplError {
    fn from(_: zfs_alloc::AllocError) -> Self {
        ZplError::Alloc
    }
}

impl From<DmuError> for ZplError {
    fn from(e: DmuError) -> Self {
        match e {
            DmuError::NotFound => ZplError::NotFound,
            e => ZplError::Dmu(e),
        }
    }
}

pub type Result<T> = core::result::Result<T, ZplError>;

/// Directory entry types (`DT_*`), from the top 4 bits of a dirent value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Fifo,
    Char,
    Dir,
    Block,
    Regular,
    Symlink,
    Socket,
    Other(u8),
}

impl FileType {
    /// The `DT_*` value (ZFS stores exactly these in dirent type bits).
    pub fn as_dtype(self) -> u8 {
        match self {
            FileType::Fifo => 1,
            FileType::Char => 2,
            FileType::Dir => 4,
            FileType::Block => 6,
            FileType::Regular => 8,
            FileType::Symlink => 10,
            FileType::Socket => 12,
            FileType::Other(t) => t,
        }
    }

    fn from_dirent(v: u64) -> FileType {
        match (v >> 60) & 0xf {
            1 => FileType::Fifo,
            2 => FileType::Char,
            4 => FileType::Dir,
            6 => FileType::Block,
            8 => FileType::Regular,
            10 => FileType::Symlink,
            12 => FileType::Socket,
            t => FileType::Other(t as u8),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub obj: u64,
    pub ftype: FileType,
}

/// Znode metadata pulled from the SA bundle.
#[derive(Debug, Clone, Default)]
pub struct Znode {
    pub obj: u64,
    pub mode: u64,
    pub size: u64,
    pub uid: u64,
    pub gid: u64,
    pub links: u64,
    pub parent: u64,
    pub generation: u64,
    /// [seconds, nanoseconds]
    pub mtime: [u64; 2],
    pub crtime: [u64; 2],
}

/// The SA attribute registry + layouts of one dataset, resolved at mount.
struct SaContext {
    /// attr name -> attr number
    by_name: SortedMap<String, u16>,
    /// attr number -> fixed length (0 = variable)
    lengths: SortedMap<u16, u16>,
    /// layout number -> ordered attr numbers
    layouts: SortedMap<u16, Vec<u16>>,
}

impl SaContext {
    fn load<V: Vdev>(os: &Objset<'_, V>, sa_attrs_obj: u64) -> Result<SaContext> {
        let sa_dn = os.read_dnode(sa_attrs_obj)?;
        let registry_obj = zap::lookup(os, &sa_dn, "REGISTRY")?;
        let layouts_obj = zap::lookup(os, &sa_dn, "LAYOUTS")?;

        let mut by_name = SortedMap::new();
        let mut lengths = SortedMap::new();
        let reg_dn = os.read_dnode(registry_obj)?;
        for (name, encoded) in zap::entries(os, &reg_dn)? {
            let num = (encoded & 0xffff) as u16;
            let length = ((encoded >> 24) & 0xffff) as u16;
            by_name.try_insert(name, num)?;
            lengths.try_insert(num, length)?;
        }

        let mut layouts = SortedMap::new();
        let lay_dn = os.read_dnode(layouts_obj)?;
        for (num_str, raw) in zap::raw_entries(os, &lay_dn)? {
            let layout_num: u16 = num_str
                .parse()
                .map_err(|_| ZplError::Corrupt("non-numeric SA layout key"))?;
            let attrs = raw.as_u16s()?.ok_or(ZplError::Corrupt("SA layout not u16s"))?;
            layouts.try_insert(layout_num, attrs)?;
        }
        Ok(SaContext { by_name, lengths, layouts })
    }

    /// Locate every attribute of an SA bundle: attr number -> byte range.
    fn decode(&self, bonus: &[u8]) -> Result<SortedMap<u16, (usize, usize)>> {
        if bonus.len() < 8 {
            return Err(ZplError::Corrupt("SA bonus too short"));
        }
        if u32::from_le_bytes(bonus[0..4].try_into().unwrap()) != SA_MAGIC {
            return Err(ZplError::Corrupt("bad SA magic"));
        }
        let layout_info = u16::from_le_bytes(bonus[4..6].try_into().unwrap());
        let layout_num = layout_info & 0x3ff;
        let hdrsize = (((layout_info >> 10) & 0x3f) as usize) * 8;
        let layout = self
            .layouts
            .get(&layout_num)
            .ok_or(ZplError::Corrupt("unknown SA layout"))?;

        let mut var_lengths = Vec::new();
        let var_count =
            layout.iter().filter(|n| self.lengths.get(n) == Some(&0)).count();
        for i in 0..var_count {
            let at = 6 + i * 2;
            if at + 2 > hdrsize.max(8) {
                return Err(ZplError::Corrupt("SA header too small for lengths"));
            }
            var_lengths.try_push(u16::from_le_bytes(bonus[at..at + 2].try_into().unwrap()))?;
        }

        let mut offsets = SortedMap::new();
        let mut at = hdrsize;
        let mut var_i = 0;
        for &attr in layout {
            let len = match self.lengths.get(&attr) {
                Some(0) => {
                    let l = var_lengths[var_i] as usize;
                    var_i += 1;
                    l
                }
                Some(&l) => l as usize,
                None => return Err(ZplError::Corrupt("layout refers to unknown attr")),
            };
            if at + len > bonus.len() {
                return Err(ZplError::Corrupt("SA attr overflows bonus"));
            }
            offsets.try_insert(attr, (at, len))?;
            at += len;
        }
        Ok(offsets)
    }
}

/// A read-only view of one mounted ZPL dataset.
pub struct Zpl<'a, V: Vdev> {
    os: Objset<'a, V>,
    sa: SaContext,
    pub root_obj: u64,
}

impl<'a, V: Vdev> Zpl<'a, V> {
    /// "Mount" a dataset objset: read the master node and SA registry.
    pub fn open(os: Objset<'a, V>) -> Result<Zpl<'a, V>> {
        if os.os_type != DMU_OST_ZFS {
            return Err(ZplError::NotZpl);
        }
        let master = os.read_dnode(MASTER_NODE_OBJ)?;
        let root_obj = zap::lookup(&os, &master, "ROOT")?;
        let sa_attrs_obj = zap::lookup(&os, &master, "SA_ATTRS")?;
        let sa = SaContext::load(&os, sa_attrs_obj)?;
        Ok(Zpl { os, sa, root_obj })
    }

    fn sa_u64(
        &self,
        bonus: &[u8],
        offsets: &SortedMap<u16, (usize, usize)>,
        name: &str,
    ) -> Option<u64> {
        let num = self.sa.by_name.get(name)?;
        let &(at, len) = offsets.get(num)?;
        (len >= 8).then(|| u64::from_le_bytes(bonus[at..at + 8].try_into().unwrap()))
    }

    fn sa_2u64(
        &self,
        bonus: &[u8],
        offsets: &SortedMap<u16, (usize, usize)>,
        name: &str,
    ) -> Option<[u64; 2]> {
        let num = self.sa.by_name.get(name)?;
        let &(at, len) = offsets.get(num)?;
        (len >= 16).then(|| {
            [
                u64::from_le_bytes(bonus[at..at + 8].try_into().unwrap()),
                u64::from_le_bytes(bonus[at + 8..at + 16].try_into().unwrap()),
            ]
        })
    }

    /// Read an object's znode metadata from its SA bonus.
    pub fn stat(&self, obj: u64) -> Result<Znode> {
        let dn = self.os.read_dnode(obj)?;
        if dn.bonustype != DMU_OT_SA {
            return Err(ZplError::Unsupported("non-SA znode (legacy bonus)"));
        }
        let offsets = self.sa.decode(&dn.bonus)?;
        let b = &dn.bonus;
        Ok(Znode {
            obj,
            mode: self.sa_u64(b, &offsets, "ZPL_MODE").unwrap_or(0),
            size: self.sa_u64(b, &offsets, "ZPL_SIZE").unwrap_or(0),
            uid: self.sa_u64(b, &offsets, "ZPL_UID").unwrap_or(0),
            gid: self.sa_u64(b, &offsets, "ZPL_GID").unwrap_or(0),
            links: self.sa_u64(b, &offsets, "ZPL_LINKS").unwrap_or(0),
            parent: self.sa_u64(b, &offsets, "ZPL_PARENT").unwrap_or(0),
            generation: self.sa_u64(b, &offsets, "ZPL_GEN").unwrap_or(0),
            mtime: self.sa_2u64(b, &offsets, "ZPL_MTIME").unwrap_or([0; 2]),
            crtime: self.sa_2u64(b, &offsets, "ZPL_CRTIME").unwrap_or([0; 2]),
        })
    }

    /// Raw bytes of a named SA attribute, from the bonus bundle or, if it
    /// spilled, the dnode's spill block (a second SA bundle in the same
    /// format). `None` if the attribute is absent.
    fn sa_bytes(&self, dn: &zfs_dmu::DnodePhys, name: &str) -> Result<Option<Vec<u8>>> {
        let Some(&num) = self.sa.by_name.get(name) else { return Ok(None) };
        let offsets = self.sa.decode(&dn.bonus)?;
        if let Some(&(at, len)) = offsets.get(&num) {
            return Ok(Some(dn.bonus[at..at + len].try_to_vec()?));
        }
        if let Some(spill_bp) = &dn.spill {
            let spill = self.os.read_bp(spill_bp).map_err(ZplError::Dmu)?;
            let offsets = self.sa.decode(&spill)?;
            if let Some(&(at, len)) = offsets.get(&num) {
                return Ok(Some(spill[at..at + len].try_to_vec()?));
            }
        }
        Ok(None)
    }

    /// Read a symlink's target (the `ZPL_SYMLINK` SA attribute).
    pub fn readlink(&self, obj: u64) -> Result<Vec<u8>> {
        let dn = self.os.read_dnode(obj)?;
        if dn.bonustype != DMU_OT_SA {
            return Err(ZplError::Unsupported("non-SA znode (legacy bonus)"));
        }
        self.sa_bytes(&dn, "ZPL_SYMLINK")?.ok_or(ZplError::NotFound)
    }

    /// List an object's extended-attribute names. ZFS stores xattrs either
    /// as an nvlist in the `ZPL_DXATTR` SA attribute (`xattr=sa`) or in a
    /// hidden directory named by `ZPL_XATTR` (`xattr=dir`, the default);
    /// both are checked.
    pub fn list_xattr(&self, obj: u64) -> Result<Vec<String>> {
        let dn = self.os.read_dnode(obj)?;
        let mut names = Vec::new();
        if let Some(blob) = self.sa_bytes(&dn, "ZPL_DXATTR")?
            && let Ok(nv) = zfs_ondisk::nvlist::NvList::parse(&blob)
        {
            for (n, _) in &nv.pairs {
                names.try_push(String::try_from_str(n)?)?;
            }
        }
        if let Some(dir) = self.xattr_dir(&dn) {
            for e in self.readdir(dir)? {
                names.try_push(e.name)?;
            }
        }
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    /// Get one extended attribute's value (SA nvlist or xattr directory).
    pub fn get_xattr(&self, obj: u64, name: &str) -> Result<Option<Vec<u8>>> {
        let dn = self.os.read_dnode(obj)?;
        if let Some(blob) = self.sa_bytes(&dn, "ZPL_DXATTR")?
            && let Ok(nv) = zfs_ondisk::nvlist::NvList::parse(&blob)
            && let Some(zfs_ondisk::nvlist::NvValue::Bytes(v)) = nv.get(name)
        {
            return Ok(Some(v.as_slice().try_to_vec()?));
        }
        if let Some(dir) = self.xattr_dir(&dn)
            && let Ok((xobj, _)) = self.lookup(dir, name)
        {
            return Ok(Some(self.read_file(xobj)?));
        }
        Ok(None)
    }

    /// The hidden xattr directory object of a znode (`ZPL_XATTR`), if any.
    fn xattr_dir(&self, dn: &zfs_dmu::DnodePhys) -> Option<u64> {
        let offsets = self.sa.decode(&dn.bonus).ok()?;
        self.sa_u64(&dn.bonus, &offsets, "ZPL_XATTR").filter(|&o| o != 0)
    }

    /// List a directory object.
    pub fn readdir(&self, dir_obj: u64) -> Result<Vec<DirEntry>> {
        let dn = self.os.read_dnode(dir_obj)?;
        let mut entries: Vec<DirEntry> = zap::entries(&self.os, &dn)?
            .into_iter()
            .map(|(name, v)| DirEntry {
                name,
                obj: v & ((1 << 48) - 1),
                ftype: FileType::from_dirent(v),
            })
            .try_collect_vec()?;
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    /// Look one name up in a directory. Uses the ZAP hash path (O(1) for
    /// fat directories) rather than scanning all entries.
    pub fn lookup(&self, dir_obj: u64, name: &str) -> Result<(u64, FileType)> {
        let dn = self.os.read_dnode(dir_obj)?;
        let v = zap::lookup(&self.os, &dn, name)?;
        Ok((v & ((1 << 48) - 1), FileType::from_dirent(v)))
    }

    /// Resolve a `/`-separated path from the root directory to an object.
    pub fn resolve(&self, path: &str) -> Result<(u64, FileType)> {
        let mut obj = self.root_obj;
        let mut ftype = FileType::Dir;
        for comp in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            if ftype != FileType::Dir {
                return Err(ZplError::NotADirectory);
            }
            (obj, ftype) = self.lookup(obj, comp)?;
        }
        Ok((obj, ftype))
    }

    /// The underlying objset plus an object's dnode (inspection tools).
    pub fn object(&self, obj: u64) -> Result<(&Objset<'a, V>, zfs_dmu::DnodePhys)> {
        Ok((&self.os, self.os.read_dnode(obj)?))
    }

    /// Read part of a regular file into `buf`, returning bytes read
    /// (0 at/past EOF). Short reads only happen at EOF.
    pub fn read_at(&self, obj: u64, off: u64, buf: &mut [u8]) -> Result<usize> {
        let znode = self.stat(obj)?;
        if off >= znode.size {
            return Ok(0);
        }
        let dn = self.os.read_dnode(obj)?;
        let bs = dn.datablksz() as u64;
        let end = (off + buf.len() as u64).min(znode.size);
        let mut done = 0usize;
        let mut pos = off;
        while pos < end {
            let block = self.os.read_block(&dn, pos / bs)?;
            let in_block = (pos % bs) as usize;
            let take = (block.len() - in_block).min((end - pos) as usize);
            buf[done..done + take].copy_from_slice(&block[in_block..in_block + take]);
            done += take;
            pos += take as u64;
        }
        Ok(done)
    }

    /// Read a regular file's full contents.
    pub fn read_file(&self, obj: u64) -> Result<Vec<u8>> {
        let znode = self.stat(obj)?;
        let dn = self.os.read_dnode(obj)?;
        let size = znode.size as usize;
        let mut out = Vec::try_with_cap(size)?;
        for blkid in 0..=dn.maxblkid {
            if out.len() >= size {
                break;
            }
            let block = self.os.read_block(&dn, blkid)?;
            out.try_extend_from_slice(&block)?;
        }
        if out.len() < size {
            return Err(ZplError::Corrupt("file data shorter than SA size"));
        }
        out.truncate(size);
        Ok(out)
    }
}
