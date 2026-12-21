#![no_main]

use libfuzzer_sys::{fuzz_mutator, fuzz_target, fuzzer_mutate};
use usbsas_files2tar_fuzz::reader;

fuzz_target!(|data: &[u8]| {
    reader::run(data);
});

fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    let seed = seed as usize;
    let field = reader::header_field(&data[..size], seed / 64).filter(|_| seed.is_multiple_of(2));
    let size = match field {
        Some(field) => {
            let len = field.len();
            fuzzer_mutate(&mut data[field], len, len);
            size
        }
        None => fuzzer_mutate(data, size, max_size),
    };
    // Keep some bad checksums
    if !(seed / 2).is_multiple_of(16) {
        reader::fix_checksums(&mut data[..size]);
    }
    size
});
