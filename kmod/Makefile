# Out-of-tree build of the zfs_rs module. The target kernel must be built
# with CONFIG_RUST=y, and RUSTC must be the *exact* build of rustc that
# compiled the kernel's rust/ crates (rmeta metadata is version-locked,
# including any distro suffix). Our kernels are clang-built, hence LLVM=1.
#
# RUSTC is auto-selected from the *running* kernel's CONFIG_RUSTC_VERSION_TEXT
# (override with `make RUSTC=...`, and note the heuristic reads /proc/config.gz
# even if KDIR points elsewhere):
#  - kernels built with the pinned rustup toolchain (linux-okhsunrog >= the
#    _rust_toolchain change): resolved via `rustup which --toolchain <ver>`;
#    a missing toolchain is one `rustup toolchain install <ver>` away
#  - older kernels built with Arch's rust package ("(Arch Linux ...)" suffix):
#    uses that package extracted at ~/tmp_zfs/rust-arch
KDIR ?= /lib/modules/$(shell uname -r)/build

RUSTC_VERSION_TEXT := $(shell zcat /proc/config.gz 2>/dev/null | sed -n 's/^CONFIG_RUSTC_VERSION_TEXT="\(.*\)"$$/\1/p')
ifneq (,$(findstring Arch Linux,$(RUSTC_VERSION_TEXT)))
RUSTC ?= $(HOME)/tmp_zfs/rust-arch/usr/bin/rustc
export LD_LIBRARY_PATH := $(HOME)/tmp_zfs/rust-arch/usr/lib:$(LD_LIBRARY_PATH)
else
RUSTC_TOOLCHAIN := $(word 2,$(RUSTC_VERSION_TEXT))
RUSTC ?= $(shell rustup which --toolchain $(RUSTC_TOOLCHAIN) rustc 2>/dev/null || echo rustc)
endif

default:
	$(MAKE) -C $(KDIR) M=$(CURDIR) LLVM=1 RUSTC=$(RUSTC)

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) LLVM=1 clean
