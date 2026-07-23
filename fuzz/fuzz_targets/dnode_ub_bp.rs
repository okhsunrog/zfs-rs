#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = zfs_dmu::DnodePhys::parse(data);
    let _ = zfs_ondisk::uberblock::Uberblock::parse(data);
    let _ = zfs_ondisk::blkptr::Bp::parse(data);
});
