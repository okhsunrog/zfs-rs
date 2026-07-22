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
```

The `kmod/` skeleton builds and loads as a Rust-for-Linux out-of-tree module
against a CONFIG_RUST=y kernel (see `kmod/Makefile` for the RUSTC-matching
requirement). No filesystem logic wired in yet.

## Non-goals (for now)

Write support, ZIL, send/recv, encryption. Get read-only right and verifiable
first.
