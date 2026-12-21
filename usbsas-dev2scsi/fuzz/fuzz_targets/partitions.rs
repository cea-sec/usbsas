#![no_main]

use libfuzzer_sys::{fuzz_mutator, fuzz_target};

fuzz_target!(|data: &[u8]| {
    usbsas_dev2scsi_fuzz::run(data);
});

// See src/gpt.rs
fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    let size = libfuzzer_sys::fuzzer_mutate(data, size, max_size);
    // Wrong checksums must be handled too
    if !seed.is_multiple_of(16) {
        usbsas_dev2scsi_fuzz::gpt::update_checksums(&mut data[..size]);
    }
    size
});
