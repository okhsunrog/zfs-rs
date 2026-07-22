// SPDX-License-Identifier: GPL-2.0

//! zfs_rs: experimental from-scratch ZFS implementation in Rust.
//!
//! Currently a skeleton proving the out-of-tree Rust module pipeline; the
//! filesystem logic lives in userspace-tested core crates (see ../crates)
//! and gets wired in as the VFS/block bindings come together.

use kernel::prelude::*;

module! {
    type: ZfsRs,
    name: "zfs_rs",
    authors: ["okhsunrog"],
    description: "Experimental ZFS implementation in Rust (read-only, WIP)",
    license: "GPL",
}

struct ZfsRs;

impl kernel::Module for ZfsRs {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        pr_info!("loaded (skeleton); core crates not wired up yet\n");
        Ok(ZfsRs)
    }
}

impl Drop for ZfsRs {
    fn drop(&mut self) {
        pr_info!("unloaded\n");
    }
}
