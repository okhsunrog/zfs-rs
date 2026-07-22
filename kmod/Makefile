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
#
# The core crates (../crates, no_std + alloc) are compiled separately as a
# staticlib by the `core` target: cargo nightly + -Zbuild-std=core,alloc
# against the kernel's own scripts/target.json, with flags mirroring
# KBUILD_RUSTFLAGS (arch/x86/Makefile + top Makefile of the target kernel).
# This version independence is sound because only the C ABI crosses between
# the staticlib and the rest of the module.
KDIR ?= /lib/modules/$(shell uname -r)/build

RUSTC_VERSION_TEXT := $(shell zcat /proc/config.gz 2>/dev/null | sed -n 's/^CONFIG_RUSTC_VERSION_TEXT="\(.*\)"$$/\1/p')
ifneq (,$(findstring Arch Linux,$(RUSTC_VERSION_TEXT)))
RUSTC ?= $(HOME)/tmp_zfs/rust-arch/usr/bin/rustc
export LD_LIBRARY_PATH := $(HOME)/tmp_zfs/rust-arch/usr/lib:$(LD_LIBRARY_PATH)
else
RUSTC_TOOLCHAIN := $(word 2,$(RUSTC_VERSION_TEXT))
RUSTC ?= $(shell rustup which --toolchain $(RUSTC_TOOLCHAIN) rustc 2>/dev/null || echo rustc)
endif

# Flags for the staticlib build, mirroring the target kernel's
# KBUILD_RUSTFLAGS for x86 (incl. IBT and debug-kernel checks).
KCORE_RUSTFLAGS := \
	-Ctarget-feature=-sse,-sse2,-sse3,-ssse3,-sse4.1,-sse4.2,-avx,-avx2 \
	-Cno-redzone=y -Ccode-model=kernel -Cpanic=abort \
	-Crelocation-model=static -Cembed-bitcode=n -Clto=n \
	-Cforce-unwind-tables=n -Ccodegen-units=1 -Copt-level=2 \
	-Cdebug-assertions=y -Coverflow-checks=y \
	-Zcf-protection=branch -Cjump-tables=n

default: core
	$(MAKE) -C $(KDIR) M=$(CURDIR) LLVM=1 RUSTC=$(RUSTC)

core:
	cp $(KDIR)/scripts/target.json $(CURDIR)/zfs-kernel-target.json
	# target-spec format drifts between rustc versions; normalize the
	# kernel's (rustc 1.97) spelling for the current nightly.
	sed -i 's/"x86-softfloat"/"softfloat"/' $(CURDIR)/zfs-kernel-target.json
	cd $(CURDIR)/../crates/zfs-kcore && \
	    RUSTFLAGS="$(KCORE_RUSTFLAGS)" cargo +nightly build --release \
	    -Zbuild-std=core,alloc -Zjson-target-spec \
	    --target $(CURDIR)/zfs-kernel-target.json
	cp $(CURDIR)/../target/zfs-kernel-target/release/libzfs_kcore.a $(CURDIR)/

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) LLVM=1 clean
	rm -f $(CURDIR)/libzfs_kcore.a $(CURDIR)/zfs-kernel-target.json
