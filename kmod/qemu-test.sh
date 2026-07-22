#!/usr/bin/env bash
# Boot the QEMU development kernel (linux-okhsunrog `development` branch,
# extracted under ~/tmp_zfs/qemu-dev) with zfs_rs.ko in a minimal busybox
# initramfs, attach a vdev image as a read-only virtio disk, and run the
# mount smoke test inside the guest. All risky testing happens here, not on
# the host.
#
# Usage: qemu-test.sh [vdev-image]   (default: ~/tmp_zfs/testpool/vdev0.img)
set -euo pipefail

KMOD_DIR="$(cd "$(dirname "$0")" && pwd)"
KVER="${KVER:-7.1.3-3.1-okhsunrog}"
KROOT="${QEMU_KERNEL_ROOT:-$HOME/tmp_zfs/qemu-dev/usr/lib/modules/$KVER}"
IMG="${1:-$HOME/tmp_zfs/testpool/vdev0.img}"

[[ -f "$KROOT/vmlinuz" ]] || { echo "no vmlinuz under $KROOT" >&2; exit 1; }
[[ -f "$IMG" ]] || { echo "no vdev image at $IMG" >&2; exit 1; }

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

echo ">>> building zfs_rs.ko against $KVER"
make -C "$KMOD_DIR" clean >/dev/null
make -C "$KMOD_DIR" KDIR="$KROOT/build" >/dev/null
echo ">>> vermagic: $(modinfo -F vermagic "$KMOD_DIR/zfs_rs.ko")"

mkdir -p "$WORK/root"/{bin,mnt,proc,sys,dev}
cp /usr/bin/busybox "$WORK/root/bin/busybox"
cp "$KMOD_DIR/zfs_rs.ko" "$WORK/root/"
cat > "$WORK/root/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc none /proc
mount -t sysfs none /sys
mount -t devtmpfs none /dev
echo "=== zfs_rs qemu test ==="
insmod /zfs_rs.ko && echo "insmod: OK"
grep -q zfs_rs /proc/filesystems && echo "registered: OK"
if mount -t zfs_rs -o ro,dataset=data /dev/vda /mnt; then
    echo "mount dataset=data: OK"
    echo "--- ls -la /mnt ---"
    ls -la /mnt
    echo "--- cat hello.txt ---"
    cat /mnt/hello.txt
    echo "--- md5sum rand.bin ---"
    md5sum /mnt/rand.bin
    echo "--- stat sub ---"
    ls -la /mnt/sub
    umount /mnt && echo "umount: OK"
else
    echo "mount: FAILED"
fi
if mount -t zfs_rs -o ro /dev/vda /mnt; then
    echo "mount root dataset: OK"
    ls -la /mnt
    umount /mnt && echo "umount root: OK"
else
    echo "mount root: FAILED"
fi
rmmod zfs_rs && echo "rmmod: OK"
echo "--- dmesg (zfs_rs) ---"
dmesg | grep zfs_rs
echo "=== test done ==="
poweroff -f
EOF
chmod +x "$WORK/root/init"
(cd "$WORK/root" && find . | cpio -o -H newc --quiet) > "$WORK/initramfs.img"

echo ">>> booting QEMU"
qemu-system-x86_64 \
    -enable-kvm -cpu host -m 1G -smp 2 \
    -kernel "$KROOT/vmlinuz" \
    -initrd "$WORK/initramfs.img" \
    -append "console=ttyS0 rdinit=/init panic=-1 loglevel=4" \
    -drive file="$IMG",if=virtio,format=raw,readonly=on \
    -nographic -no-reboot
