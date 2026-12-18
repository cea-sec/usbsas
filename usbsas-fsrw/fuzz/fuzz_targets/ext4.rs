#![no_main]

use libfuzzer_sys::fuzz_target;
use std::io::Cursor;
use usbsas_fsrw::{FSRead, ext4fs::Ext4};

fuzz_target!(|data: &[u8]| {
    if let Ok(mut fs) = Ext4::new(Cursor::new(data.to_vec()), 512) {
        usbsas_fsrw_fuzz::walk(&mut fs);
    }
});
