# Out-of-tree build of the zfs_rs module. The target kernel must be built
# with CONFIG_RUST=y, and RUSTC must be the *exact* build of rustc that
# compiled the kernel's rust/ crates (rmeta metadata is version-locked).
# Our kernels are clang-built, hence LLVM=1.
#
# Toolchain resolution (from $(KDIR), so QEMU/foreign-kernel builds pick
# the right compiler, not the running kernel's):
#  1. $(KDIR)/rust-toolchain-name — shipped by linux-okhsunrog headers
#     since the dated-nightly pin; names the exact rustup toolchain that
#     built the kernel. Used for BOTH the kernel-rust objects and the
#     zfs-kcore staticlib (one compiler for everything).
#  2. Legacy fallback (pinned-*stable* kernels, pre rust-toolchain-name):
#     version parsed from $(KDIR)/.config; the staticlib then builds with
#     the floating `nightly` (-Zbuild-std needs nightly), which is why the
#     target-spec normalization below exists.
KDIR ?= /lib/modules/$(shell uname -r)/build

KRUST_NAME := $(shell cat $(KDIR)/rust-toolchain-name 2>/dev/null)
ifneq ($(KRUST_NAME),)
RUSTC ?= $(shell rustup which --toolchain $(KRUST_NAME) rustc 2>/dev/null || echo rustc)
KCORE_TOOLCHAIN := $(KRUST_NAME)
else
KRUST_VER := $(shell sed -n 's/^CONFIG_RUSTC_VERSION_TEXT="rustc \([^ ]*\).*/\1/p' $(KDIR)/.config 2>/dev/null)
RUSTC ?= $(shell rustup which --toolchain $(KRUST_VER) rustc 2>/dev/null || echo rustc)
KCORE_TOOLCHAIN := nightly
endif

# Flags for the staticlib build, mirroring the target kernel's
# KBUILD_RUSTFLAGS for x86 (incl. IBT and debug-kernel checks). Re-check
# against the kernel's Makefile + arch/x86/Makefile on kernel bumps.
KCORE_RUSTFLAGS := \
	-Ctarget-feature=-sse,-sse2,-sse3,-ssse3,-sse4.1,-sse4.2,-avx,-avx2 \
	-Cno-redzone=y -Ccode-model=kernel -Cpanic=abort \
	-Crelocation-model=static -Cembed-bitcode=n -Clto=n \
	-Cforce-unwind-tables=n -Ccodegen-units=1 -Copt-level=2 \
	-Cdebug-assertions=y -Coverflow-checks=y \
	-Zcf-protection=branch -Cjump-tables=n \
	-Zfunction-return=thunk-extern

default: core
	$(MAKE) -C $(KDIR) M=$(CURDIR) LLVM=1 RUSTC=$(RUSTC)

core:
	cp $(KDIR)/scripts/target.json $(CURDIR)/zfs-kernel-target.json
	# No-op when the kernel and staticlib share one toolchain; needed on
	# the legacy path where a newer nightly reads a 1.97-era spec.
	sed -i 's/"x86-softfloat"/"softfloat"/' $(CURDIR)/zfs-kernel-target.json
	cd $(CURDIR)/../crates/zfs-kcore && \
	    RUSTFLAGS="$(KCORE_RUSTFLAGS)" cargo +$(KCORE_TOOLCHAIN) build --release \
	    -Zbuild-std=core,alloc -Zjson-target-spec \
	    --target $(CURDIR)/zfs-kernel-target.json
	cp $(CURDIR)/../target/zfs-kernel-target/release/libzfs_kcore.a $(CURDIR)/

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) LLVM=1 clean
	rm -f $(CURDIR)/libzfs_kcore.a $(CURDIR)/zfs-kernel-target.json
