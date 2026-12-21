//! Mutator of the `fatfs` target.
//!
//! FatFs checks the checksum of exFAT directory entry sets, and looks for files
//! by the hash of their name: almost every mutation of a directory would only
//! be rejected. Mutate the image, then update these fields. This is done by the mutator and not by the target:
//! the inputs (corpus and artifacts) are the images FatFs reads.

/// Sector sizes of mass storage devices, FatFs only mounts a volume with the
/// same one
pub const SECTOR_SIZES: [u32; 4] = [512, 1024, 2048, 4096];

const ENTRY_SIZE: usize = 32;
/// Type of the first entry of a set
const ET_FILEDIR: u8 = 0x85;
/// Most entries in a set, the first one included
const MAX_ENTRIES: usize = 19;

/// Mutate the first `size` bytes of `data`, returns the new size.
pub fn mutate(data: &mut [u8], size: usize, max_size: usize, seed: u32) -> usize {
    let size = libfuzzer_sys::fuzzer_mutate(data, size, max_size);
    // Wrong ones must be handled too
    if !seed.is_multiple_of(16) {
        update_entry_sets(&mut data[..size]);
    }
    size
}

fn checksum(bytes: impl Iterator<Item = u8>) -> u16 {
    bytes.fold(0, |sum: u16, b| sum.rotate_right(1).wrapping_add(b.into()))
}

/// Up-case like FatFs for most characters (its table is slightly different).
fn upcase(unit: u16) -> u16 {
    let Some(c) = char::from_u32(unit.into()) else {
        return unit; // surrogate
    };
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(c), None) => u16::try_from(u32::from(c)).unwrap_or(unit),
        _ => unit,
    }
}

/// Update the name hash and the checksum of an entry set: a file entry, a
/// stream extension and at least one name entry.
pub fn update_entry_set(set: &mut [u8]) {
    let name_len = usize::from(set[ENTRY_SIZE + 3]);
    let hash = checksum(
        set[2 * ENTRY_SIZE..]
            .chunks(ENTRY_SIZE)
            .flat_map(|entry| entry[2..].chunks(2))
            .take(name_len)
            .flat_map(|c| upcase(u16::from_le_bytes([c[0], c[1]])).to_le_bytes()),
    );
    set[ENTRY_SIZE + 4..ENTRY_SIZE + 6].copy_from_slice(&hash.to_le_bytes());

    // The checksum skips itself
    let sum = checksum(
        set.iter()
            .enumerate()
            .filter(|(i, _)| !matches!(i, 2 | 3))
            .map(|(_, &b)| b),
    );
    set[2..4].copy_from_slice(&sum.to_le_bytes());
}

/// Update everything looking like an entry set, in an exFAT image. Sets split between clusters that don't follow each other are not
/// handled.
fn update_entry_sets(image: &mut [u8]) {
    if image.get(3..11) != Some(b"EXFAT   ") {
        return;
    }
    for off in (0..image.len()).step_by(ENTRY_SIZE) {
        let [ET_FILEDIR, secondary, ..] = image[off..] else {
            continue;
        };
        let entries = usize::from(secondary) + 1;
        if !(3..=MAX_ENTRIES).contains(&entries) {
            continue;
        }
        if let Some(set) = image.get_mut(off..off + entries * ENTRY_SIZE) {
            update_entry_set(set);
        }
    }
}
