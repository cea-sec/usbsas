#![no_main]

use libfuzzer_sys::{fuzz_mutator, fuzz_target};
use std::io::Cursor;
use usbsas_fsrw::{FSRead, ff::ExFatFsReader};
use usbsas_fsrw_fuzz::fatfs::SECTOR_SIZES;

// FatFs also mounts FAT volumes, and usbsas tries it first
fuzz_target!(|data: &[u8]| {
    // The one of the device, whatever the image says
    for sector_size in SECTOR_SIZES {
        if let Ok(mut fs) = ExFatFsReader::new(Cursor::new(data), sector_size) {
            usbsas_fsrw_fuzz::walk(&mut fs);
        }
    }
});

// See src/fatfs.rs
fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    usbsas_fsrw_fuzz::fatfs::mutate(data, size, max_size, seed)
});
