#!/usr/bin/env bash
# Multi-device variant of qemu-test.sh: attaches several vdev images as
# separate virtio disks and mounts with the zfs_rs `devices=` option, so the
# in-kernel module assembles a real multi-disk pool (mirror/raidz/stripe).
#
# Usage: qemu-test-multi.sh <img1> <img2> [img3 ...]
#   img1 is the primary (mounted device); the rest are passed via devices=.
set -euo pipefail

KMOD_DIR="$(cd "$(dirname "$0")" && pwd)"
KVER="${KVER:-7.1.3-3.1-okhsunrog}"
KROOT="${QEMU_KERNEL_ROOT:-$HOME/tmp_zfs/qemu-dev/usr/lib/modules/$KVER}"

[[ $# -ge 1 ]] || { echo "need at least one vdev image" >&2; exit 1; }
IMGS=("$@")

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

echo ">>> building zfs_rs.ko against $KVER"
make -C "$KMOD_DIR" clean >/dev/null
make -C "$KMOD_DIR" KDIR="$KROOT/build" >/dev/null

mkdir -p "$WORK/root"/{bin,mnt,proc,sys,dev}
cp /usr/bin/busybox "$WORK/root/bin/busybox"
cp "$KMOD_DIR/zfs_rs.ko" "$WORK/root/"

# Build the devices= list for members after the primary (vdb, vdc, ...).
extra=""
for ((i = 1; i < ${#IMGS[@]}; i++)); do
	dev="/dev/vd$(printf "\\$(printf '%03o' $((98 + i - 1)))")" # vdb, vdc...
	extra="${extra:+$extra:}$dev"
done

cat > "$WORK/root/init" <<EOF
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc none /proc
mount -t sysfs none /sys
mount -t devtmpfs none /dev
echo "=== zfs_rs multi-device test ==="
insmod /zfs_rs.ko && echo "insmod: OK"
DEVOPT=""
[ -n "$extra" ] && DEVOPT=",devices=$extra"
echo "mount -o ro\$DEVOPT /dev/vda"
if mount -t zfs_rs -o "ro\$DEVOPT" /dev/vda /mnt; then
    echo "mount: OK"
    ls -la /mnt
    echo "--- md5sum big.bin ---"
    md5sum /mnt/big.bin 2>/dev/null
    echo "--- cat note ---"
    cat /mnt/note.txt 2>/dev/null
    umount /mnt && echo "umount: OK"
else
    echo "mount: FAILED"
fi
rmmod zfs_rs && echo "rmmod: OK"
dmesg | grep zfs_rs
echo "=== test done ==="
poweroff -f
EOF
chmod +x "$WORK/root/init"
(cd "$WORK/root" && find . | cpio -o -H newc --quiet) > "$WORK/initramfs.img"

# One -drive per image, in order (vda, vdb, ...).
drives=()
for img in "${IMGS[@]}"; do
	drives+=(-drive "file=$img,if=virtio,format=raw,readonly=on")
done

echo ">>> booting QEMU with ${#IMGS[@]} disks"
qemu-system-x86_64 \
	-enable-kvm -cpu host -m 1G -smp 2 \
	-kernel "$KROOT/vmlinuz" \
	-initrd "$WORK/initramfs.img" \
	-append "console=ttyS0 rdinit=/init panic=-1 loglevel=4" \
	"${drives[@]}" \
	-nographic -no-reboot
