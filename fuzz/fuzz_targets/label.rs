#![no_main]
use libfuzzer_sys::fuzz_target;
use zfs_ondisk::label;

// A full label is 256K; splat the fuzz input over the nvlist region and
// the first uberblock slots so the interesting parsers see it.
fuzz_target!(|data: &[u8]| {
    let mut buf = vec![0u8; label::LABEL_SIZE as usize];
    let n = data.len().min(label::VDEV_PHYS_SIZE);
    buf[label::VDEV_PHYS_OFFSET..label::VDEV_PHYS_OFFSET + n].copy_from_slice(&data[..n]);
    let m = data.len().min(label::UB_RING_SIZE);
    buf[label::UB_RING_OFFSET..label::UB_RING_OFFSET + m].copy_from_slice(&data[..m]);
    let _ = label::parse_label(&buf, 0, 0);
});
