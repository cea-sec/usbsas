#![no_main]

use libfuzzer_sys::fuzz_target;
use std::io::Cursor;
use usbsas_fsrw::{FSRead, iso9660::Iso9660};

fuzz_target!(|data: &[u8]| {
    if let Ok(mut fs) = Iso9660::new(Cursor::new(data), 2048) {
        usbsas_fsrw_fuzz::walk(&mut fs);
    }
});
