#![no_main]

use libfuzzer_sys::fuzz_target;

// See src/descriptors.rs
fuzz_target!(|data: &[u8]| {
    usbsas_mass_storage_fuzz::descriptors::run(data);
});
