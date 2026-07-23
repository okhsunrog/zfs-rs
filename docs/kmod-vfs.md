# zfs_rs kernel module: VFS integration design

Decision (2026-07-22, based on upstream research): mainline has **no** Rust
VFS abstractions (only `File`/`Kiocb`, built for Binder), Wedson's VFS series
is dead since 2024, and there are no block-device *consumer* bindings. The
only pattern that shipped in mainline is Rust Binder's: **VFS-facing glue in
C, core logic in Rust**. zfs_rs follows it.

## Module composition

One `zfs_rs.ko` built from mixed objects (same as `rust_binder-y`):

```
kmod/
  Kbuild            obj-m := zfs_rs.o ; zfs_rs-y := zfs_rs_main.o zfs_rs_shim.o
  zfs_rs_main.rs    Rust: module lifecycle; will host the core crates
  zfs_rs_shim.c     C: file_system_type, fs_context, super/inode/file ops
```

The Rust side owns module init/exit (`module!`) and calls
`zfs_rs_shim_register()`/`_unregister()`; the C side calls into Rust through
a small `zfsrs_*` FFI surface.

## FFI boundary (target shape)

C → Rust (implemented by the Rust core; handles are opaque pointers):

```c
/* mount/umount: dev is an opaque context the shim owns; ops is the
 * read callback vtable the Rust side uses as its Vdev backend. */
struct zfsrs_fs *zfsrs_mount(void *dev, const struct zfsrs_dev_ops *ops,
                             const char *dataset, int *errp);
void  zfsrs_umount(struct zfsrs_fs *fs);
u64   zfsrs_root_obj(struct zfsrs_fs *fs);

int   zfsrs_stat(struct zfsrs_fs *fs, u64 obj, struct zfsrs_attr *out);
int   zfsrs_lookup(struct zfsrs_fs *fs, u64 dir, const char *name, u64 *obj);
/* readdir: emit() is called per entry; pos allows restart. */
int   zfsrs_readdir(struct zfsrs_fs *fs, u64 dir, u64 pos, void *ctx,
                    int (*emit)(void *ctx, const char *name, int len,
                                u64 obj, unsigned char dtype));
long  zfsrs_read(struct zfsrs_fs *fs, u64 obj, u64 off, void *buf, ulong len);
```

Rust → C (provided by the shim):

```c
struct zfsrs_dev_ops {
    /* absolute byte offset read; implements zfs_spa::Vdev */
    int (*read)(void *dev, u64 offset, void *buf, ulong len);
};
```

The shim's `dev` starts as the superblock's bdev read via buffered helpers;
later it can switch to `submit_bio` (and adopt upstream `kernel::block::bio`
types if/when the rnull series lands) without touching the Rust side.

Rules:
- All `zfsrs_*` calls are process-context, may sleep (GFP_KERNEL world).
- Errors cross the boundary as negative errno.
- Strings are NUL-terminated (names copied at the boundary, never borrowed).
- Rust core still uses infallible `alloc` (Vec) — acceptable for the
  experimental module; a fallible-alloc pass is future work.

## Inode mapping plan

- ZFS object number → `i_ino`; inodes materialized with `iget_locked`,
  filled from `zfsrs_stat`.
- `lookup` / `readdir` / `getattr` map 1:1 onto the FFI calls.
- File reads: start with a simple `read_iter` copying via `zfsrs_read`
  (correct but slow), move to address_space ops + page cache later.
- Read-only enforced: `SB_RDONLY` forced in `init_fs_context`.

## Skeleton scope (first cut — VERIFIED 2026-07-22 on 7.1.3-3-okhsunrog)

Mounted a loop device with `mount -t zfs_rs -o loop,ro`, empty root listed,
clean umount/rmmod; `fill_super` logged the Rust probe return. Proven:
- mixed C+Rust module builds out-of-tree;
- `register_filesystem` + fs_context + `get_tree_bdev` mount path works on
  a loop device;
- root inode via libfs `simple_dir_*` ops (empty directory);
- C → Rust call (`zfsrs_core_probe()`) from `fill_super` proves linkage.

Wiring the real `zfsrs_*` surface to the core crates is the next phase
(M6 proper).

### Multi-device pools

`zfsrs_mount` takes an array of candidate devices (`struct zfsrs_dev`) and
matches pool members to them by the leaf guids in the config — the
in-kernel equivalent of a `zpool import` scan, so device order and the
config's original paths don't matter. The primary device comes from
`get_tree_bdev`; extra members are named by a colon-separated `devices=`
mount option (colon, since mount splits options on commas) and opened with
`bdev_file_open_by_path(BLK_OPEN_READ)`, closed in `put_super`. Missing
raidz children become null-handle placeholders so a degraded pool still
reconstructs from parity. Example:

    mount -t zfs_rs -o ro,devices=/dev/vdc:/dev/vdd /dev/vdb /mnt

## Testing policy

From the M6 wiring onward, all in-kernel testing runs in QEMU
(`kmod/qemu-test.sh`): it builds the module against the extracted
`development` kernel (QEMU profile, `~/tmp_zfs/qemu-dev`), packs it into a
busybox initramfs, attaches the vdev image as a read-only virtio disk, and
runs insmod/mount/ls/umount/rmmod inside the guest (~3 s per cycle). The
host is only used for compilation. Rationale: once real parsing and the
custom allocator run in kernel space, a bug in the unsafe boundary can
corrupt arbitrary kernel memory — not a risk to take on a live system.
