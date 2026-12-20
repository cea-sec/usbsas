#![no_main]

use libfuzzer_sys::fuzz_target;
use std::io::Cursor;
use usbsas_fsrw::{FSRead, fat::FatReader};

fuzz_target!(|data: &[u8]| {
    if let Ok(mut fs) = FatReader::new(Cursor::new(data), 512) {
        usbsas_fsrw_fuzz::walk(&mut fs);
    }
});
