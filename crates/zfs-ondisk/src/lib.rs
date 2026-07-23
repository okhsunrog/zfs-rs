//! ZFS on-disk format: pure parsing and checksums, no I/O.
//!
//! Everything here is `no_std + alloc` and operates on byte slices handed in
//! by the caller. On-disk ("phys") layouts are decoded into owned, typed
//! structures at the parse boundary; nothing in this crate holds platform or
//! kernel state.

#![deny(clippy::disallowed_methods, clippy::disallowed_macros)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod blkptr;
pub mod checksum;
pub mod label;
pub mod nvlist;
pub mod uberblock;

/// Errors from parsing on-disk structures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Buffer ended before the structure did.
    Truncated,
    /// A magic number did not match (found value included).
    BadMagic(u64),
    /// Buffer is not in a supported encoding (e.g. non-XDR nvlist).
    BadEncoding,
    /// A length or count field is inconsistent with the buffer.
    Corrupt(&'static str),
    /// Structure was written by an opposite-endian system; not yet supported.
    ByteswappedUnsupported,
    /// Memory allocation failed while decoding.
    Alloc,
}

impl From<zfs_alloc::AllocError> for Error {
    fn from(_: zfs_alloc::AllocError) -> Self {
        Error::Alloc
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Truncated => write!(f, "buffer truncated"),
            Error::BadMagic(m) => write!(f, "bad magic number {m:#x}"),
            Error::BadEncoding => write!(f, "unsupported encoding"),
            Error::Corrupt(what) => write!(f, "corrupt structure: {what}"),
            Error::ByteswappedUnsupported => {
                write!(f, "opposite-endian structure not yet supported")
            }
            Error::Alloc => write!(f, "out of memory"),
        }
    }
}

impl core::error::Error for Error {}

pub type Result<T> = core::result::Result<T, Error>;
