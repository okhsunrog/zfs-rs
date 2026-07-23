//! XDR-encoded nvlist parsing (the format used in vdev labels and the MOS
//! config object).
//!
//! Only the subset of `data_type_t` values that actually occur in pool
//! configs is decoded; anything else is preserved as [`NvValue::Unknown`]
//! and skipped via the pair's self-reported encoded size, so unrecognized
//! pairs never derail the parse.

use alloc::string::String;
use alloc::vec::Vec;

use zfs_alloc::{TrySlice, TryString, TryVec};

use crate::{Error, Result};

/// A parsed nvlist: ordered name/value pairs.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NvList {
    pub pairs: Vec<(String, NvValue)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NvValue {
    /// DATA_TYPE_BOOLEAN: presence-only flag, no payload.
    Flag,
    Bool(bool),
    U64(u64),
    I64(i64),
    U32(u32),
    I32(i32),
    String(String),
    /// DATA_TYPE_BYTE_ARRAY (e.g. an xattr value).
    Bytes(Vec<u8>),
    U64Array(Vec<u64>),
    StringArray(Vec<String>),
    List(NvList),
    ListArray(Vec<NvList>),
    /// A type we don't decode yet; raw XDR payload retained.
    Unknown { ty: i32, nelem: u32 },
}

impl NvList {
    /// Parse a packed nvlist buffer (with the 4-byte `nvs_header_t`:
    /// encoding byte, endian byte, two reserved).
    pub fn parse(buf: &[u8]) -> Result<NvList> {
        const NV_ENCODE_XDR: u8 = 1;
        if buf.len() < 4 {
            return Err(Error::Truncated);
        }
        if buf[0] != NV_ENCODE_XDR {
            return Err(Error::BadEncoding);
        }
        let mut xdr = Xdr::new(&buf[4..]);
        parse_nvlist_body(&mut xdr, 0)
    }

    pub fn get(&self, name: &str) -> Option<&NvValue> {
        self.pairs.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    pub fn get_u64(&self, name: &str) -> Option<u64> {
        match self.get(name)? {
            NvValue::U64(v) => Some(*v),
            _ => None,
        }
    }

    pub fn get_str(&self, name: &str) -> Option<&str> {
        match self.get(name)? {
            NvValue::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn get_list(&self, name: &str) -> Option<&NvList> {
        match self.get(name)? {
            NvValue::List(l) => Some(l),
            _ => None,
        }
    }

    pub fn get_list_array(&self, name: &str) -> Option<&[NvList]> {
        match self.get(name)? {
            NvValue::ListArray(l) => Some(l),
            _ => None,
        }
    }
}

/// Minimal XDR (RFC 4506) reader: big-endian, 4-byte alignment.
struct Xdr<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Xdr<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Xdr { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(Error::Truncated)?;
        let bytes = self.buf.get(self.pos..end).ok_or(Error::Truncated)?;
        self.pos = end;
        Ok(bytes)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn i32(&mut self) -> Result<i32> {
        Ok(self.u32()? as i32)
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }

    /// Opaque data: `len` bytes plus padding to a 4-byte boundary.
    fn opaque(&mut self, len: usize) -> Result<&'a [u8]> {
        let bytes = self.take(len)?;
        let pad = (4 - (len % 4)) % 4;
        self.take(pad)?;
        Ok(bytes)
    }

    fn string(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        let bytes = self.opaque(len)?;
        let s = core::str::from_utf8(bytes).map_err(|_| Error::Corrupt("non-UTF-8 string"))?;
        Ok(String::try_from_str(s)?)
    }
}

/// Nesting bound: real configs are ~5 deep; this only guards the stack
/// against hostile images.
const MAX_DEPTH: u32 = 32;

/// nvlist body: version, flags, then pairs until a (0, 0) size sentinel.
fn parse_nvlist_body(xdr: &mut Xdr, depth: u32) -> Result<NvList> {
    if depth > MAX_DEPTH {
        return Err(Error::Corrupt("nvlist nested too deeply"));
    }
    let _version = xdr.i32()?;
    let _nvflag = xdr.u32()?;
    let mut pairs = Vec::new();
    loop {
        let pair_start = xdr.pos;
        let encoded_size = xdr.u32()? as usize;
        let decoded_size = xdr.u32()? as usize;
        if encoded_size == 0 && decoded_size == 0 {
            return Ok(NvList { pairs });
        }
        if encoded_size < 8 {
            return Err(Error::Corrupt("nvpair encoded_size too small"));
        }
        let name = xdr.string()?;
        let ty = xdr.i32()?;
        let nelem = xdr.u32()?;
        let value = parse_value(xdr, ty, nelem, depth)?;
        if matches!(value, NvValue::Unknown { .. }) {
            // Skip the undecoded payload using the pair's own size field.
            xdr.pos = pair_start
                .checked_add(encoded_size)
                .ok_or(Error::Truncated)?;
            if xdr.pos > xdr.buf.len() {
                return Err(Error::Truncated);
            }
        }
        pairs.try_push((name, value))?;
    }
}

// data_type_t values from sys/nvpair.h.
const DT_BOOLEAN: i32 = 1;
const DT_INT32: i32 = 5;
const DT_UINT32: i32 = 6;
const DT_INT64: i32 = 7;
const DT_UINT64: i32 = 8;
const DT_STRING: i32 = 9;
const DT_BYTE_ARRAY: i32 = 10;
const DT_UINT64_ARRAY: i32 = 16;
const DT_STRING_ARRAY: i32 = 17;
const DT_NVLIST: i32 = 19;
const DT_NVLIST_ARRAY: i32 = 20;
const DT_BOOLEAN_VALUE: i32 = 21;

fn parse_value(xdr: &mut Xdr, ty: i32, nelem: u32, depth: u32) -> Result<NvValue> {
    // Guard array counts against absurd values before allocating.
    let remaining = xdr.buf.len() - xdr.pos;
    if nelem as usize > remaining {
        return Err(Error::Corrupt("nvpair element count exceeds buffer"));
    }
    Ok(match ty {
        DT_BOOLEAN => NvValue::Flag,
        DT_BOOLEAN_VALUE => NvValue::Bool(xdr.u32()? != 0),
        DT_INT32 => NvValue::I32(xdr.i32()?),
        DT_UINT32 => NvValue::U32(xdr.u32()?),
        DT_INT64 => NvValue::I64(xdr.u64()? as i64),
        DT_UINT64 => NvValue::U64(xdr.u64()?),
        DT_STRING => NvValue::String(xdr.string()?),
        // xdr_opaque: nelem bytes padded to a 4-byte boundary.
        DT_BYTE_ARRAY => NvValue::Bytes(xdr.opaque(nelem as usize)?.try_to_vec()?),
        DT_UINT64_ARRAY => {
            let mut vals = Vec::try_with_cap(nelem as usize)?;
            for _ in 0..nelem {
                vals.try_push(xdr.u64()?)?;
            }
            NvValue::U64Array(vals)
        }
        DT_STRING_ARRAY => {
            let mut vals = Vec::try_with_cap(nelem as usize)?;
            for _ in 0..nelem {
                vals.try_push(xdr.string()?)?;
            }
            NvValue::StringArray(vals)
        }
        DT_NVLIST => NvValue::List(parse_nvlist_body(xdr, depth + 1)?),
        DT_NVLIST_ARRAY => {
            let mut vals = Vec::try_with_cap(nelem as usize)?;
            for _ in 0..nelem {
                vals.try_push(parse_nvlist_body(xdr, depth + 1)?)?;
            }
            NvValue::ListArray(vals)
        }
        _ => NvValue::Unknown { ty, nelem },
    })
}
