//! zfs-kcore: the kernel-side entry into the core crates.
//!
//! Built as a `staticlib` with `-Zbuild-std=core,alloc` against the
//! kernel's own target spec and linked into `zfs_rs.ko` (see
//! `kmod/Makefile` and docs/kmod-vfs.md). Exposes the `zfsrs_*` C ABI the
//! VFS shim calls; memory and panics are routed back to the shim through
//! `kalloc`.

#![no_std]

extern crate alloc;

mod kalloc;

use alloc::vec::Vec;
use core::ffi::c_int;

/// Pipeline probe: exercises the kernel-backed allocator and returns a
/// recognizable value. Replaced by the real mount API as wiring proceeds.
#[unsafe(no_mangle)]
pub extern "C" fn zfsrs_core_version() -> c_int {
    let v: Vec<u32> = (1..=64).collect();
    v.iter().sum::<u32>() as c_int // 2080
}
