# zfs-rs architecture

An experimental from-scratch implementation of ZFS in Rust. On-disk compatible
with OpenZFS pools; the codebase architecture is new. End goal: a loadable
Linux kernel module (`zfs_rs`) built on Rust-for-Linux, developed and tested
in QEMU. Read-only first, write support much later.

## Guiding principles

- **Core logic is kernel-independent.** Everything that can be `no_std + alloc`
  lives in core crates, fully unit-testable in userspace against pools created
  by real OpenZFS. The kernel module is a thin adapter at the edge. This is the
  opposite of OpenZFS's structure, where platform `#ifdef`s and SPL shims reach
  deep into the core.
- **Parse, don't validate.** On-disk (`phys`) types are `#[repr(C)]` zerocopy
  views used only at the I/O boundary; they are decoded into owned, typed
  in-memory structures (enums for closed sets, `bitflags` for masks) that make
  invalid states unrepresentable. Byteswap functions become explicit
  endian-aware decoding at parse time.
- **Read-only milestones before any write path.** Import → traverse → read is
  a long, verifiable road (checksums, compression, RAID-Z reconstruction,
  encryption) that exercises most of the stack without the hardest problems
  (txg engine, allocation, ZIL).

## Layering (bottom-up)

Mirrors ZFS's conceptual SPA/DMU/ZAP/ZPL layering, one crate per layer:

| Crate         | OpenZFS analog        | Contents |
|---------------|-----------------------|----------|
| `zfs-ondisk`  | headers + byteswap    | Pure format types: blkptr/DVA, uberblock, vdev label, XDR nvlist, dnode, ZAP structs; checksums (fletcher2/4, sha256); compression (lz4, zstd via crates). `no_std + alloc`, zero I/O. |
| `zfs-spa`     | SPA/vdev/zio layers   | Pool import from labels, vdev tree (file/disk → mirror → raidz), block reading: DVA → vdev offset, checksum verify, decompress, gang blocks. Abstract `BlockDevice` trait so backends can be a `File`, a golden image in tests, or a kernel block device. |
| `zfs-dmu`     | DMU/DSL               | Object sets, dnode traversal, DSL directories/datasets, snapshot handling, ZAP (micro + fat) lookup. |
| `zfs-zpl`     | ZPL (znode/zfs_vnops) | POSIX view: directories as ZAP objects, znodes from SA bundles, ACL evaluation. Kernel-independent; exposes an inode-like trait surface. |
| `zfs-inspect` | zdb                   | Userspace CLI over all of the above. Debugging tool *and* the integration-test harness — every layer gets validated here against real pools long before the kmod exists. |
| `zfs-fuse` (maybe) | —                | Optional userspace mount via `fuser` to exercise `zfs-zpl` end-to-end before touching the kernel. |
| `kmod/`       | zpl_*/zfs_vnops_os    | The `zfs_rs` Rust-for-Linux module: VFS glue mapping kernel inode/dentry ops onto `zfs-zpl`, block-device backend for `zfs-spa`. Built against a Rust-enabled kernel, run in QEMU. |

Concurrency model note: core crates avoid internal locking where possible;
they take `&self`/`&mut self` and let the embedding (userspace CLI, FUSE, or
kmod) choose lock types. Where shared caches are unavoidable (ARC-like block
cache), the cache is a separate crate parameterized over a small `Lock` trait
so the kernel build can use kernel mutexes.

## Kernel module plan (phase 2+)

- Mainline Rust-for-Linux has no stable VFS abstraction yet; the reference
  points are the out-of-tree VFS series (tarfs, puzzlefs). Plan: develop
  against a pinned recent kernel tree with CONFIG_RUST=y built for QEMU
  (host kernel does not enable CONFIG_RUST), initramfs + the module, file
  vdev via loop device.
- Read-only mount of a real OpenZFS pool is the headline milestone.

## Milestones

1. **M1 — labels** ✅ (2026-07-20): parse vdev label (XDR nvlist config + uberblock ring)
   from a file vdev; `zfs-inspect labels` output cross-checked against
   `zdb -l`. Fletcher checksums with test vectors from OpenZFS.
2. **M2 — import** ✅ (2026-07-22): pick best uberblock, walk MOS from rootbp: blkptr read
   path with sha256/fletcher verify + lz4, dnode/objset parsing, list
   datasets via DSL ZAPs (`zfs-inspect datasets` ≈ `zdb -d`).
3. **M3 — read files** ✅ (2026-07-22): ZPL layer — directory ZAP lookup, SA-based znodes,
   file content reads incl. indirect blocks (`zfs-inspect cat <dataset> <path>`).
4. **M4 — breadth** ✅ (2026-07-23): stripe/mirror/raidz1-3 reads (byte-exact
   vs real pools, incl. degraded mirror), gang blocks (self-checksummed
   header + recursive child assembly), raidz single-column parity
   reconstruction (one-disk-down degraded reads, verified by faulting each
   child), full decompression matrix (lz4/zstd-magicless/gzip-zlib/lzjb/
   zle/off), holes; parsers fuzzed with cargo-fuzz, one dnode OOB fixed.
   Deferred: raidz 2+ column reconstruction (GF(2^8) Q/R), dynamic gang
   headers, checksum-driven silent-corruption reconstruction.
5. **M5 — FUSE mount** ✅ (2026-07-23): `zfs-fuse <device> <mountpoint>
   [--dataset X]` mounts read-only via `fuser`; same core crates as the
   kmod, no QEMU. Verified with real ls/cat/md5 over the kernel VFS
   (zstd dataset, nested dirs, 2MB file). Shared file-backed pool opener
   now lives in `zfs-spa::file` (std feature), used by inspect and fuse.
6. **M6 — kmod** ✅ (2026-07-22): QEMU + Rust kernel, `zfs_rs.ko` read-only mount
   of a real OpenZFS pool (single file vdev; dataset= mount option, dirs,
   stat, file reads md5-verified in-guest).
7. **Post-M6 read features** (2026-07-23): symlinks (SA bonus + spill),
   fat-ZAP hash lookup, multi-device pools in-kernel (`devices=`),
   snapshots (`dataset@snap`), xattrs (SA `ZPL_DXATTR` nvlist + dir-based
   `ZPL_XATTR`, both modes; get/list in inspect/fuse/kmod). Verified
   byte-exact incl. historical file versions and `getfattr` in-guest.
8. **Later**: write path (txg engine, allocation), ZIL replay, send/recv,
   encryption, scrub, `.zfs/snapshot` auto-exposure.

## Reference material

- `~/tmp_zfs/zfs` — OpenZFS source (the format ground truth, plus
  `tests/zfs-tests` and unit test vectors).
- `~/tmp_zfs/redoxfs` — CoW filesystem in Rust, end-to-end readable.
- `~/tmp_zfs/ntfs` — exemplary `no_std` zero-copy on-disk-format parser crate.
- Delphix `zfs_object_agent` (openzfs repo, object-store branches) — large
  ZFS-adjacent Rust codebase, DMU-ish concepts in async Rust.
- Rust-for-Linux `tarfs`/`puzzlefs` VFS series — kmod-phase reference.
- On-disk format docs: "ZFS On-Disk Specification" (2006, dated but the
  foundations hold), plus OpenZFS headers `include/sys/{spa,uberblock_impl,vdev_impl,dnode,dmu,zap_impl,sa_impl}.h`.
