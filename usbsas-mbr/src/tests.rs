use super::*;

/// Partition entries written by `sfdisk` (util-linux, 255 heads and 63 sectors
/// per track) for `(type, start, size)`.
const SFDISK: [(u8, u32, u32, [u8; 16]); 5] = [
    // cylinder 0 to 1
    (
        0x0c,
        2048,
        30000,
        [
            0x00, 0x20, 0x21, 0x00, 0x0c, 0xfd, 0x2c, 0x01, 0x00, 0x08, 0x00, 0x00, 0x30, 0x75,
            0x00, 0x00,
        ],
    ),
    (
        0x07,
        40000,
        960,
        [
            0x00, 0x7c, 0x3b, 0x02, 0x07, 0x8c, 0x0a, 0x02, 0x40, 0x9c, 0x00, 0x00, 0xc0, 0x03,
            0x00, 0x00,
        ],
    ),
    // cylinders 256 to 511 (bit 8 of the cylinder in the sector byte)
    (
        0x07,
        4112640,
        4112640,
        [
            0x00, 0x00, 0x41, 0x00, 0x07, 0xfe, 0x7f, 0xff, 0x00, 0xc1, 0x3e, 0x00, 0x00, 0xc1,
            0x3e, 0x00,
        ],
    ),
    // cylinders 768 to 1023, ending one sector before the end of CHS
    (
        0x0c,
        12337920,
        4112639,
        [
            0x00, 0x00, 0xc1, 0x00, 0x0c, 0xfe, 0xfe, 0xff, 0x00, 0x43, 0xbc, 0x00, 0xff, 0xc0,
            0x3e, 0x00,
        ],
    ),
    // beyond CHS
    (
        0x0c,
        16450560,
        100,
        [
            0x00, 0xfe, 0xff, 0xff, 0x0c, 0xfe, 0xff, 0xff, 0x00, 0x04, 0xfb, 0x00, 0x64, 0x00,
            0x00, 0x00,
        ],
    ),
];

/// MBR sector holding `entries` at the first slots.
fn mbr(entries: &[[u8; 16]]) -> Vec<u8> {
    let mut buf = vec![0; MBR_SIZE];
    for (i, entry) in entries.iter().enumerate() {
        buf[446 + 16 * i..446 + 16 * (i + 1)].copy_from_slice(entry);
    }
    buf[510..512].copy_from_slice(&MBR_SIGNATURE);
    buf
}

fn chs(entry: &MbrPartitionEntry) -> [u8; 6] {
    [
        entry.start_head,
        entry.start_sector,
        entry.start_cylinder,
        entry.end_head,
        entry.end_sector,
        entry.end_cylinder,
    ]
}

// New entries

/// The partition written by files2fs on the largest device it accepts: the
/// last sector is beyond `u32`.
#[test]
fn new_end_beyond_u32() {
    let start = SECTOR_START as u32;
    for size in [u32::MAX - start + 1, u32::MAX - 1, u32::MAX] {
        let entry = MbrPartitionEntry::new(0x07, start, size);
        assert_eq!(chs(&entry), [32, 33, 0, 0xfe, 0xff, 0xff], "size {size}");
        assert_eq!(entry.size_in_lba, size);
    }
    let entry = MbrPartitionEntry::new(0x07, u32::MAX, u32::MAX);
    assert_eq!(chs(&entry), [0xfe, 0xff, 0xff, 0xfe, 0xff, 0xff]);
}

#[test]
fn new_empty() {
    // no last sector, nothing to underflow
    let entry = MbrPartitionEntry::new(0x0c, 0, 0);
    assert_eq!(chs(&entry), [0, 1, 0, 0, 1, 0]);
    let entry = MbrPartitionEntry::new(0x0c, 2048, 0);
    assert_eq!(chs(&entry), [32, 33, 0, 32, 33, 0]);
}

// Parsing

#[test]
fn parse_short_buffer() {
    let buf = mbr(&[SFDISK[0].3]);
    for len in [0, 1, 446, 510, 511] {
        assert!(parse_partition_table(&buf[..len]).is_err(), "len {len}");
    }
}
