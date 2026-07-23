# zfs-rs

Experimental from-scratch implementation of ZFS in Rust.

- On-disk compatible with OpenZFS pools; brand-new codebase architecture.
- Core logic in `no_std` crates, testable in userspace against real pools.
- Target: `zfs_rs` loadable Linux kernel module via Rust-for-Linux, tested in QEMU.
- Read-only first.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the layering and milestones.

## Status

Early. Currently: vdev label parsing (XDR nvlist config, uberblock ring),
fletcher checksums, `zfs-inspect` CLI (a baby `zdb`).

```
cargo run -p zfs-inspect -- labels /path/to/vdev-file
cargo run -p zfs-inspect -- datasets /path/to/vdev-file
cargo run -p zfs-inspect -- ls /path/to/vdev-file <dataset> [dir]
cargo run -p zfs-inspect -- cat /path/to/vdev-file <dataset> <file>

# Mount read-only in userspace (no kernel module needed):
cargo run -p zfs-fuse -- /path/to/vdev-file /mnt --dataset <name>
```

The `kmod/` mixed C+Rust module (rust_binder pattern, see
`docs/kmod-vfs.md`) registers a `zfs_rs` filesystem type and mounts a block
device read-only with an empty root — the VFS + FFI mechanics are proven;
wiring the core crates behind the `zfsrs_*` boundary is next. Requires a
CONFIG_RUST=y kernel and the matching rustup toolchain (auto-detected by
`kmod/Makefile`).

## Non-goals (for now)

Write support, ZIL, send/recv, encryption. Get read-only right and verifiable
first.
