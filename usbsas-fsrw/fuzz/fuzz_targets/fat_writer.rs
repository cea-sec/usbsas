#![no_main]

use libfuzzer_sys::fuzz_target;
use usbsas_fsrw_fuzz::fat_writer::{Input, run};

// See src/fat_writer.rs
fuzz_target!(|input: Input| run(input));
