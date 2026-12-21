//! GPT checksums.
//!
//! The header and the table of a GPT have a CRC: almost every mutation would
//! only be rejected. They are updated by the mutator and not by the target: the
//! inputs (corpus and artifacts) are the images dev2scsi reads.

use crate::{BLOCK_SIZES, le};

/// Tables larger than what dev2scsi reads don't need a valid checksum.
const MAX_TABLE: usize = 1024 * 1024;

/// Update the checksums of the GPT, for each sector size it may be read with.
pub fn update_checksums(image: &mut [u8]) {
    // A header may be in the table of a GPT with smaller sectors: these ones
    // are updated last
    for block_size in BLOCK_SIZES.iter().rev() {
        update(image, *block_size as usize);
    }
}

fn update(image: &mut [u8], block_size: usize) {
    let Some(header) = image.get(block_size..2 * block_size) else {
        return;
    };
    if !header.starts_with(b"EFI PART") {
        return;
    }
    let header_size = le(&header[0x0c..0x10]) as usize;
    let table_size =
        (le(&header[0x50..0x54]) as usize).checked_mul(le(&header[0x54..0x58]) as usize);

    if let Some(table_size) = table_size.filter(|size| *size <= MAX_TABLE) {
        // Zeros after the end of the image
        let table = &image[2 * block_size..];
        let table = &table[..table_size.min(table.len())];
        let mut crc = crc32fast::Hasher::new();
        crc.update(table);
        crc.update(&vec![0; table_size - table.len()]);
        let crc = crc.finalize();
        image[block_size + 0x58..block_size + 0x5c].copy_from_slice(&crc.to_le_bytes());
    }

    if (0x5c..=block_size).contains(&header_size) {
        let header = &mut image[block_size..block_size + header_size];
        header[0x10..0x14].fill(0);
        let crc = crc32fast::hash(header);
        header[0x10..0x14].copy_from_slice(&crc.to_le_bytes());
    }
}
