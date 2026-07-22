# Out-of-tree build of the zfs_rs module. The target kernel must be built
# with CONFIG_RUST=y, and RUSTC must be the *exact* build of rustc that
# compiled the kernel's rust/ crates (rmeta metadata is version-locked,
# including the distro suffix). For kernels built in CI with Arch's rust
# package, extract that package locally and point RUSTC at it, e.g.:
#
#   make RUSTC=$$HOME/tmp_zfs/rust-arch/usr/bin/rustc
#
# (with LD_LIBRARY_PATH=$$HOME/tmp_zfs/rust-arch/usr/lib in the environment
# if that rustc isn't installed system-wide). Our kernels are clang-built,
# hence LLVM=1.
KDIR ?= /lib/modules/$(shell uname -r)/build

default:
	$(MAKE) -C $(KDIR) M=$(CURDIR) LLVM=1

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) LLVM=1 clean
