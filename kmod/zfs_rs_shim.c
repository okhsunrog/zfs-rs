// SPDX-License-Identifier: GPL-2.0
/*
 * zfs_rs VFS shim: the C glue between the kernel's VFS and the Rust core
 * (see docs/kmod-vfs.md). Skeleton stage: mounts a block device read-only
 * and exposes an empty root directory via libfs; the zfsrs_* surface to
 * the Rust core comes next.
 */

#include <linux/module.h>
#include <linux/fs.h>
#include <linux/fs_context.h>
#include <linux/pagemap.h>
#include <linux/statfs.h>

#define ZFS_RS_SUPER_MAGIC 0x7a5f5253 /* "z_RS" */

/* Implemented in Rust (zfs_rs_main.rs). */
int zfsrs_core_probe(void);

/* Called from Rust module init/exit. */
int zfs_rs_shim_register(void);
void zfs_rs_shim_unregister(void);

static const struct super_operations zfs_rs_super_ops = {
	.statfs		= simple_statfs,
	.drop_inode	= inode_just_drop,
};

static int zfs_rs_fill_super(struct super_block *sb, struct fs_context *fc)
{
	struct inode *root;

	sb->s_magic = ZFS_RS_SUPER_MAGIC;
	sb->s_op = &zfs_rs_super_ops;
	sb->s_blocksize = PAGE_SIZE;
	sb->s_blocksize_bits = PAGE_SHIFT;
	sb->s_maxbytes = MAX_LFS_FILESIZE;
	sb->s_time_gran = 1;
	sb->s_flags |= SB_RDONLY;

	pr_info("zfs_rs: fill_super on %pg (core probe: %d)\n",
		sb->s_bdev, zfsrs_core_probe());

	root = new_inode(sb);
	if (!root)
		return -ENOMEM;
	root->i_ino = 1;
	root->i_mode = S_IFDIR | 0555;
	root->i_op = &simple_dir_inode_operations;
	root->i_fop = &simple_dir_operations;
	simple_inode_init_ts(root);
	set_nlink(root, 2);

	sb->s_root = d_make_root(root);
	if (!sb->s_root)
		return -ENOMEM;
	return 0;
}

static int zfs_rs_get_tree(struct fs_context *fc)
{
	return get_tree_bdev(fc, zfs_rs_fill_super);
}

static const struct fs_context_operations zfs_rs_context_ops = {
	.get_tree	= zfs_rs_get_tree,
};

static int zfs_rs_init_fs_context(struct fs_context *fc)
{
	fc->ops = &zfs_rs_context_ops;
	fc->sb_flags |= SB_RDONLY;
	return 0;
}

static struct file_system_type zfs_rs_fs_type = {
	.owner		= THIS_MODULE,
	.name		= "zfs_rs",
	.init_fs_context = zfs_rs_init_fs_context,
	.kill_sb	= kill_block_super,
	.fs_flags	= FS_REQUIRES_DEV,
};
MODULE_ALIAS_FS("zfs_rs");

int zfs_rs_shim_register(void)
{
	return register_filesystem(&zfs_rs_fs_type);
}

void zfs_rs_shim_unregister(void)
{
	unregister_filesystem(&zfs_rs_fs_type);
}
