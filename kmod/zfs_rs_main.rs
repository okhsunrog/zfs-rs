// SPDX-License-Identifier: GPL-2.0

//! zfs_rs: experimental from-scratch ZFS implementation in Rust.
//!
//! Module lifecycle lives here; the VFS-facing glue is C (`zfs_rs_shim.c`),
//! following the rust_binder pattern (see docs/kmod-vfs.md). The core
//! filesystem crates get wired in behind the `zfsrs_*` FFI surface.

use kernel::prelude::*;

module! {
    type: ZfsRs,
    name: "zfs_rs",
    authors: ["okhsunrog"],
    description: "Experimental ZFS implementation in Rust (read-only, WIP)",
    license: "GPL",
}

unsafe extern "C" {
    fn zfs_rs_shim_register() -> core::ffi::c_int;
    fn zfs_rs_shim_unregister();
}

/// Called by the C shim from `fill_super`; proves the C -> Rust linkage
/// until the real core is wired up. Returns the core "version".
#[unsafe(no_mangle)]
pub extern "C" fn zfsrs_core_probe() -> core::ffi::c_int {
    pr_info!("core probe: hello from Rust\n");
    1
}

struct ZfsRs;

impl kernel::Module for ZfsRs {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        let ret = unsafe { zfs_rs_shim_register() };
        if ret != 0 {
            pr_err!("failed to register filesystem: {ret}\n");
            return Err(kernel::error::Error::from_errno(ret));
        }
        pr_info!("registered filesystem 'zfs_rs'\n");
        Ok(ZfsRs)
    }
}

impl Drop for ZfsRs {
    fn drop(&mut self) {
        unsafe { zfs_rs_shim_unregister() };
        pr_info!("unregistered\n");
    }
}
