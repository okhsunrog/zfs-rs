// SPDX-License-Identifier: GPL-2.0
/*
 * zfs_rs VFS shim: the C glue between the kernel's VFS and the Rust core
 * (see docs/kmod-vfs.md). Read-only. The Rust side (zfs-kcore staticlib)
 * does all filesystem logic; this file maps VFS operations onto the
 * zfsrs_* surface and provides the block-device read + allocator hooks.
 */

#include <linux/blkdev.h>
#include <linux/delayed_call.h>
#include <linux/fs.h>
#include <linux/fs_context.h>
#include <linux/fs_parser.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/pagemap.h>
#include <linux/slab.h>
#include <linux/statfs.h>
#include <linux/uio.h>
#include <linux/xattr.h>

#define ZFS_RS_SUPER_MAGIC 0x7a5f5253 /* "z_RS" */

/* Implemented in Rust (zfs_rs_main.rs). */
int zfsrs_core_probe(void);

/* Implemented in the zfs-kcore staticlib. */
struct zfsrs_fs;
struct zfsrs_attr {
	u64 mode;
	u64 size;
	u64 uid;
	u64 gid;
	u64 nlink;
	u64 mtime_sec;
	u64 mtime_nsec;
};
int zfsrs_core_version(void);
struct zfsrs_dev {
	void *handle;	/* struct file * (bdev_file) */
	u64 size;
};
struct zfsrs_fs *zfsrs_mount(const struct zfsrs_dev *devs, size_t ndevs,
			     int (*read_fn)(void *handle, u64 off, u8 *buf,
					    unsigned long len),
			     const char *dataset, int *errp);
void zfsrs_umount(struct zfsrs_fs *fs);
u64 zfsrs_root_obj(const struct zfsrs_fs *fs);
int zfsrs_stat(const struct zfsrs_fs *fs, u64 obj, struct zfsrs_attr *out);
int zfsrs_lookup(const struct zfsrs_fs *fs, u64 dir, const char *name,
		 u64 *out_obj);
int zfsrs_readdir(const struct zfsrs_fs *fs, u64 dir, void *ctx,
		  int (*emit)(void *ctx, const u8 *name, int len, u64 obj,
			      u8 dtype));
s64 zfsrs_read(const struct zfsrs_fs *fs, u64 obj, u64 off, u8 *buf,
	       unsigned long len);
s64 zfsrs_readlink(const struct zfsrs_fs *fs, u64 obj, u8 *buf,
		   unsigned long len);
void zfsrs_statfs(const struct zfsrs_fs *fs, u64 *total, u64 *used);
s64 zfsrs_getxattr(const struct zfsrs_fs *fs, u64 obj, const char *name,
		   u8 *buf, unsigned long len);
s64 zfsrs_listxattr(const struct zfsrs_fs *fs, u64 obj, u8 *buf,
		    unsigned long len);

/* Called from Rust module init/exit. */
int zfs_rs_shim_register(void);
void zfs_rs_shim_unregister(void);

/* Allocator + panic hooks for the zfs-kcore staticlib. */
void *zfsrs_kalloc(size_t size, size_t align);
void zfsrs_kfree(void *ptr);
void __noreturn zfsrs_panic(const unsigned char *msg, size_t len);

void *zfsrs_kalloc(size_t size, size_t align)
{
	/*
	 * kvmalloc gives natural alignment for power-of-two kmalloc sizes
	 * and page alignment for vmalloc; for the rare align > 8 case,
	 * round the size up to a power of two >= align so the natural
	 * alignment guarantee covers it.
	 */
	if (align > 8)
		size = roundup_pow_of_two(max(size, align));
	return kvmalloc(size, GFP_KERNEL);
}

void zfsrs_kfree(void *ptr)
{
	kvfree(ptr);
}

void __noreturn zfsrs_panic(const unsigned char *msg, size_t len)
{
	pr_emerg("zfs_rs: core panic: %.*s\n", (int)len, msg);
	BUG();
}

/* ---------------- device backend ---------------- */

/*
 * Per-superblock state: the Rust core handle plus any extra member devices
 * we opened (beyond the primary from get_tree_bdev, which kill_block_super
 * frees). s_fs_info points here.
 */
struct zfs_rs_sb {
	struct zfsrs_fs *core;
	struct file **extra;	/* opened bdev_files, freed on put_super */
	unsigned int n_extra;
};

static struct zfsrs_fs *sb_fs(const struct super_block *sb)
{
	struct zfs_rs_sb *z = sb->s_fs_info;

	return z ? z->core : NULL;
}

/* Read via a device handle, which is a bdev_file (struct file *). */
static int zfs_rs_dev_read(void *handle, u64 off, u8 *buf, unsigned long len)
{
	loff_t pos = off;
	ssize_t ret;

	ret = kernel_read((struct file *)handle, buf, len, &pos);
	return ret == len ? 0 : -EIO;
}

/* ---------------- symlinks ---------------- */

static const char *zfs_rs_get_link(struct dentry *dentry, struct inode *inode,
				   struct delayed_call *done)
{
	char *target;
	s64 n;

	if (!dentry)
		return ERR_PTR(-ECHILD); /* no RCU-mode lookup (we may sleep) */

	target = kmalloc(PAGE_SIZE, GFP_KERNEL);
	if (!target)
		return ERR_PTR(-ENOMEM);

	n = zfsrs_readlink(sb_fs(inode->i_sb), inode->i_ino, target,
			   PAGE_SIZE - 1);
	if (n < 0) {
		kfree(target);
		return ERR_PTR(n);
	}
	target[n] = '\0';
	set_delayed_call(done, kfree_link, target);
	return target;
}

static ssize_t zfs_rs_listxattr(struct dentry *dentry, char *buffer,
				size_t size);

static const struct inode_operations zfs_rs_symlink_iops = {
	.get_link	= zfs_rs_get_link,
	.listxattr	= zfs_rs_listxattr,
};

/* Regular files: no ops of their own except xattr listing. */
static const struct inode_operations zfs_rs_file_iops = {
	.listxattr	= zfs_rs_listxattr,
};

/* ---------------- extended attributes ---------------- */

/* One prefix-based handler per namespace; get() rebuilds the full name
 * (prefix + suffix) and forwards to the core. */
static int zfs_rs_xattr_get(const struct xattr_handler *handler,
			    struct dentry *dentry, struct inode *inode,
			    const char *name, void *buffer, size_t size)
{
	char full[XATTR_NAME_MAX + 1];
	int n;
	s64 r;

	n = snprintf(full, sizeof(full), "%s%s", handler->prefix, name);
	if (n < 0 || n >= (int)sizeof(full))
		return -ERANGE;
	r = zfsrs_getxattr(sb_fs(inode->i_sb), inode->i_ino, full, buffer,
			   size);
	return (int)r;
}

static const struct xattr_handler zfs_rs_xattr_user = {
	.prefix	= XATTR_USER_PREFIX,
	.get	= zfs_rs_xattr_get,
};
static const struct xattr_handler zfs_rs_xattr_trusted = {
	.prefix	= XATTR_TRUSTED_PREFIX,
	.get	= zfs_rs_xattr_get,
};
static const struct xattr_handler zfs_rs_xattr_security = {
	.prefix	= XATTR_SECURITY_PREFIX,
	.get	= zfs_rs_xattr_get,
};

static const struct xattr_handler * const zfs_rs_xattr_handlers[] = {
	&zfs_rs_xattr_user,
	&zfs_rs_xattr_trusted,
	&zfs_rs_xattr_security,
	NULL,
};

/* i_op->listxattr: enumerate real names (the handlers above only resolve
 * prefixes for get). Returns the NUL-separated name list. */
static ssize_t zfs_rs_listxattr(struct dentry *dentry, char *buffer,
				size_t size)
{
	struct inode *inode = d_inode(dentry);

	return zfsrs_listxattr(sb_fs(inode->i_sb), inode->i_ino, buffer, size);
}

/* ---------------- inodes ---------------- */

static const struct inode_operations zfs_rs_dir_iops;
static const struct file_operations zfs_rs_dir_fops;
static const struct file_operations zfs_rs_file_fops;

static struct inode *zfs_rs_iget(struct super_block *sb, u64 obj)
{
	struct zfsrs_attr attr;
	struct inode *inode;
	int ret;

	inode = iget_locked(sb, obj);
	if (!inode)
		return ERR_PTR(-ENOMEM);
	if (!(inode_state_read_once(inode) & I_NEW))
		return inode;

	ret = zfsrs_stat(sb_fs(sb), obj, &attr);
	if (ret) {
		iget_failed(inode);
		return ERR_PTR(ret);
	}

	inode->i_mode = attr.mode;
	i_uid_write(inode, attr.uid);
	i_gid_write(inode, attr.gid);
	set_nlink(inode, attr.nlink ?: 1);
	inode->i_size = attr.size;
	inode_set_mtime(inode, attr.mtime_sec, attr.mtime_nsec);
	inode_set_ctime(inode, attr.mtime_sec, attr.mtime_nsec);
	inode_set_atime(inode, attr.mtime_sec, attr.mtime_nsec);

	switch (inode->i_mode & S_IFMT) {
	case S_IFDIR:
		inode->i_op = &zfs_rs_dir_iops;
		inode->i_fop = &zfs_rs_dir_fops;
		break;
	case S_IFREG:
		inode->i_op = &zfs_rs_file_iops;
		inode->i_fop = &zfs_rs_file_fops;
		break;
	case S_IFLNK:
		inode->i_op = &zfs_rs_symlink_iops;
		break;
	default:
		/* device/fifo/socket nodes: metadata only for now */
		break;
	}

	unlock_new_inode(inode);
	return inode;
}

/* ---------------- directories ---------------- */

static struct dentry *zfs_rs_lookup(struct inode *dir, struct dentry *dentry,
				    unsigned int flags)
{
	struct inode *inode = NULL;
	u64 obj;
	int ret;

	if (dentry->d_name.len >= 256)
		return ERR_PTR(-ENAMETOOLONG);

	ret = zfsrs_lookup(sb_fs(dir->i_sb), dir->i_ino, dentry->d_name.name,
			   &obj);
	if (ret == 0)
		inode = zfs_rs_iget(dir->i_sb, obj);
	else if (ret != -ENOENT)
		return ERR_PTR(ret);

	return d_splice_alias(inode, dentry);
}

static const struct inode_operations zfs_rs_dir_iops = {
	.lookup		= zfs_rs_lookup,
	.listxattr	= zfs_rs_listxattr,
};

struct zfs_rs_readdir_ctx {
	struct dir_context *dctx;
	loff_t skip;
};

static int zfs_rs_readdir_emit(void *raw, const u8 *name, int len, u64 obj,
			       u8 dtype)
{
	struct zfs_rs_readdir_ctx *ctx = raw;

	if (ctx->skip > 0) {
		ctx->skip--;
		return 0;
	}
	if (!dir_emit(ctx->dctx, name, len, obj, dtype))
		return 1;
	ctx->dctx->pos++;
	return 0;
}

static int zfs_rs_iterate(struct file *file, struct dir_context *dctx)
{
	struct inode *dir = file_inode(file);
	struct zfs_rs_readdir_ctx ctx;

	if (!dir_emit_dots(file, dctx))
		return 0;

	ctx.dctx = dctx;
	ctx.skip = dctx->pos - 2;
	return zfsrs_readdir(sb_fs(dir->i_sb), dir->i_ino, &ctx,
			     zfs_rs_readdir_emit);
}

static const struct file_operations zfs_rs_dir_fops = {
	.llseek		= generic_file_llseek,
	.read		= generic_read_dir,
	.iterate_shared	= zfs_rs_iterate,
};

/* ---------------- regular files ---------------- */

#define ZFS_RS_READ_CHUNK (128 * 1024)

static ssize_t zfs_rs_read_iter(struct kiocb *iocb, struct iov_iter *to)
{
	struct inode *inode = file_inode(iocb->ki_filp);
	size_t chunk = min_t(size_t, iov_iter_count(to), ZFS_RS_READ_CHUNK);
	ssize_t done = 0;
	void *buf;

	if (!chunk)
		return 0;
	buf = kvmalloc(chunk, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;

	while (iov_iter_count(to)) {
		size_t want = min_t(size_t, iov_iter_count(to), chunk);
		size_t copied;
		s64 got;

		got = zfsrs_read(sb_fs(inode->i_sb), inode->i_ino,
				 iocb->ki_pos, buf, want);
		if (got < 0) {
			done = done ?: got;
			break;
		}
		if (got == 0)
			break;
		copied = copy_to_iter(buf, got, to);
		done += copied;
		iocb->ki_pos += copied;
		if (copied < got) {
			done = done ?: -EFAULT;
			break;
		}
	}
	kvfree(buf);
	return done;
}

static const struct file_operations zfs_rs_file_fops = {
	.llseek		= generic_file_llseek,
	.read_iter	= zfs_rs_read_iter,
};

/* ---------------- superblock ---------------- */

static void zfs_rs_put_super(struct super_block *sb)
{
	struct zfs_rs_sb *z = sb->s_fs_info;
	unsigned int i;

	if (!z)
		return;
	if (z->core)
		zfsrs_umount(z->core);
	for (i = 0; i < z->n_extra; i++)
		if (z->extra[i])
			bdev_fput(z->extra[i]);
	kfree(z->extra);
	kfree(z);
	sb->s_fs_info = NULL;
}

static int zfs_rs_statfs(struct dentry *dentry, struct kstatfs *buf)
{
	u64 total = 0, used = 0;

	zfsrs_statfs(sb_fs(dentry->d_sb), &total, &used);
	buf->f_type = ZFS_RS_SUPER_MAGIC;
	buf->f_bsize = PAGE_SIZE;
	buf->f_blocks = total / PAGE_SIZE;
	buf->f_bfree = buf->f_bavail = (total - min(used, total)) / PAGE_SIZE;
	buf->f_namelen = 255;
	return 0;
}

static const struct super_operations zfs_rs_super_ops = {
	.statfs		= zfs_rs_statfs,
	.drop_inode	= inode_just_drop,
	.put_super	= zfs_rs_put_super,
};

struct zfs_rs_fc_private {
	char *dataset;
	char *devices;	/* colon-separated extra member device paths
			 * (colon, not comma: mount splits options on commas) */
};

/* Open the extra member devices listed in `devices`, appending them (plus
 * the primary from get_tree_bdev) to a zfsrs_dev array for the core. */
static int zfs_rs_open_devs(struct super_block *sb, const char *devices,
			    struct zfsrs_dev **devs_out, size_t *ndevs_out,
			    struct file ***extra_out, unsigned int *n_extra_out)
{
	unsigned int n_extra = 0, i = 0;
	struct zfsrs_dev *devs;
	struct file **extra = NULL;
	char *list = NULL, *p, *tok;
	const char *c;

	/* Count commas to size the arrays. */
	if (devices && *devices) {
		n_extra = 1;
		for (c = devices; *c; c++)
			if (*c == ':')
				n_extra++;
		list = kstrdup(devices, GFP_KERNEL);
		if (!list)
			return -ENOMEM;
		extra = kcalloc(n_extra, sizeof(*extra), GFP_KERNEL);
		if (!extra) {
			kfree(list);
			return -ENOMEM;
		}
	}

	devs = kcalloc(n_extra + 1, sizeof(*devs), GFP_KERNEL);
	if (!devs) {
		kfree(extra);
		kfree(list);
		return -ENOMEM;
	}

	/* Primary device from get_tree_bdev. */
	devs[0].handle = sb->s_bdev_file;
	devs[0].size = bdev_nr_bytes(sb->s_bdev);

	p = list;
	while (list && (tok = strsep(&p, ":")) != NULL) {
		struct file *f;

		if (!*tok)
			continue;
		f = bdev_file_open_by_path(tok, BLK_OPEN_READ, NULL, NULL);
		if (IS_ERR(f)) {
			int err = PTR_ERR(f);

			pr_err("zfs_rs: cannot open member '%s': %d\n", tok, err);
			while (i--)
				bdev_fput(extra[i]);
			kfree(extra);
			kfree(devs);
			kfree(list);
			return err;
		}
		extra[i] = f;
		devs[1 + i].handle = f;
		devs[1 + i].size = bdev_nr_bytes(file_bdev(f));
		i++;
	}
	kfree(list);

	*devs_out = devs;
	*ndevs_out = 1 + i;
	*extra_out = extra;
	*n_extra_out = i;
	return 0;
}

static int zfs_rs_fill_super(struct super_block *sb, struct fs_context *fc)
{
	struct zfs_rs_fc_private *priv = fc->fs_private;
	const char *dataset = priv && priv->dataset ? priv->dataset : "";
	struct zfsrs_dev *devs = NULL;
	struct file **extra = NULL;
	unsigned int n_extra = 0;
	size_t ndevs = 0;
	struct zfs_rs_sb *z;
	struct inode *root;
	int err = 0;

	sb->s_magic = ZFS_RS_SUPER_MAGIC;
	sb->s_op = &zfs_rs_super_ops;
	sb->s_blocksize = PAGE_SIZE;
	sb->s_blocksize_bits = PAGE_SHIFT;
	sb->s_maxbytes = MAX_LFS_FILESIZE;
	sb->s_time_gran = 1;
	sb->s_flags |= SB_RDONLY;
	sb->s_xattr = zfs_rs_xattr_handlers;

	z = kzalloc(sizeof(*z), GFP_KERNEL);
	if (!z)
		return -ENOMEM;

	err = zfs_rs_open_devs(sb, priv ? priv->devices : NULL, &devs, &ndevs,
			       &extra, &n_extra);
	if (err) {
		kfree(z);
		return err;
	}
	z->extra = extra;
	z->n_extra = n_extra;
	sb->s_fs_info = z; /* so put_super frees extras even on later error */

	z->core = zfsrs_mount(devs, ndevs, zfs_rs_dev_read, dataset, &err);
	kfree(devs);
	if (!z->core) {
		pr_err("zfs_rs: mount of dataset '%s' failed: %d\n", dataset,
		       err);
		return err;
	}
	pr_info("zfs_rs: mounted %pg dataset '%s' (%zu devices, root obj %llu)\n",
		sb->s_bdev, dataset, ndevs, zfsrs_root_obj(z->core));

	root = zfs_rs_iget(sb, zfsrs_root_obj(z->core));
	if (IS_ERR(root))
		return PTR_ERR(root);
	sb->s_root = d_make_root(root);
	if (!sb->s_root)
		return -ENOMEM;
	return 0;
}

/* ---------------- mount context ---------------- */

enum { Opt_dataset, Opt_devices };

static const struct fs_parameter_spec zfs_rs_param_specs[] = {
	fsparam_string("dataset", Opt_dataset),
	fsparam_string("devices", Opt_devices),
	{}
};

static int zfs_rs_parse_param(struct fs_context *fc,
			      struct fs_parameter *param)
{
	struct zfs_rs_fc_private *priv = fc->fs_private;
	struct fs_parse_result result;
	int opt;

	opt = fs_parse(fc, zfs_rs_param_specs, param, &result);
	if (opt < 0)
		return opt;

	switch (opt) {
	case Opt_dataset:
		kfree(priv->dataset);
		priv->dataset = param->string;
		param->string = NULL;
		break;
	case Opt_devices:
		kfree(priv->devices);
		priv->devices = param->string;
		param->string = NULL;
		break;
	}
	return 0;
}

static int zfs_rs_get_tree(struct fs_context *fc)
{
	return get_tree_bdev(fc, zfs_rs_fill_super);
}

static void zfs_rs_free_fc(struct fs_context *fc)
{
	struct zfs_rs_fc_private *priv = fc->fs_private;

	if (priv) {
		kfree(priv->dataset);
		kfree(priv->devices);
		kfree(priv);
	}
}

static const struct fs_context_operations zfs_rs_context_ops = {
	.parse_param	= zfs_rs_parse_param,
	.get_tree	= zfs_rs_get_tree,
	.free		= zfs_rs_free_fc,
};

static int zfs_rs_init_fs_context(struct fs_context *fc)
{
	struct zfs_rs_fc_private *priv;

	priv = kzalloc(sizeof(*priv), GFP_KERNEL);
	if (!priv)
		return -ENOMEM;
	fc->fs_private = priv;
	fc->ops = &zfs_rs_context_ops;
	fc->sb_flags |= SB_RDONLY;
	return 0;
}

static struct file_system_type zfs_rs_fs_type = {
	.owner		= THIS_MODULE,
	.name		= "zfs_rs",
	.init_fs_context = zfs_rs_init_fs_context,
	.parameters	= zfs_rs_param_specs,
	.kill_sb	= kill_block_super,
	.fs_flags	= FS_REQUIRES_DEV,
};
MODULE_ALIAS_FS("zfs_rs");

int zfs_rs_shim_register(void)
{
	pr_info("zfs_rs: core probe %d, kcore version %d\n",
		zfsrs_core_probe(), zfsrs_core_version());
	return register_filesystem(&zfs_rs_fs_type);
}

void zfs_rs_shim_unregister(void)
{
	unregister_filesystem(&zfs_rs_fs_type);
}
