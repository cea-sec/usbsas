#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    usbsas_mass_storage_fuzz::run(data);
});
