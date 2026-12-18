#![no_main]

use libfuzzer_sys::fuzz_target;
use usbsas_fsrw_fuzz::ntfs3g::{Input, run};

// See src/ntfs3g.rs
fuzz_target!(|input: Input| run(input));
