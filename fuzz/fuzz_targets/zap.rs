#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    zfs_dmu::zap::fuzz_zap_block(data);
});
