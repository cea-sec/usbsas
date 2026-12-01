use super::*;
use std::io::{Cursor, Seek, SeekFrom};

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

const MAX_CHS: (u8, u8, u8) = (0xfe, 0xff, 0xff);

// CHS

#[test]
fn chs_first_sectors() {
    assert_eq!(lba_to_encoded_chs(0), (0, 1, 0));
    assert_eq!(lba_to_encoded_chs(62), (0, 63, 0));
    assert_eq!(lba_to_encoded_chs(63), (1, 1, 0));
    assert_eq!(lba_to_encoded_chs(2048), (32, 33, 0));
}

#[test]
fn chs_cylinder_high_bits() {
    let cyl = |c: u64| c * 255 * 63;
    assert_eq!(lba_to_encoded_chs(cyl(255)), (0, 0x01, 0xff));
    assert_eq!(lba_to_encoded_chs(cyl(256)), (0, 0x41, 0x00));
    assert_eq!(lba_to_encoded_chs(cyl(512)), (0, 0x81, 0x00));
    assert_eq!(lba_to_encoded_chs(cyl(768) + 63 + 2), (1, 0xc3, 0x00));
    // last CHS address
    assert_eq!(lba_to_encoded_chs(cyl(1024) - 1), (254, 0xff, 0xff));
}

#[test]
fn chs_beyond_cylinder_1023() {
    let first = 1024 * 255 * 63;
    assert_eq!(lba_to_encoded_chs(first), MAX_CHS);
    assert_eq!(lba_to_encoded_chs(u64::from(u32::MAX)), MAX_CHS);
    assert_eq!(lba_to_encoded_chs(u64::from(u32::MAX) + 2048), MAX_CHS);
    assert_eq!(lba_to_encoded_chs(u64::MAX), MAX_CHS);
}

// New entries

#[test]
fn new_matches_sfdisk() {
    for (ptype, start, size, bytes) in SFDISK {
        let entry = MbrPartitionEntry::new(ptype, start, size);
        assert_eq!(
            entry.to_bytes().unwrap(),
            bytes,
            "start {start} size {size}"
        );
    }
}

#[test]
fn new_fields() {
    let entry = MbrPartitionEntry::new(0x0c, 2048, 1000);
    assert_eq!(entry.boot_indicator, 0);
    assert_eq!(entry.partition_type, 0x0c);
    assert_eq!(entry.start_in_lba, 2048);
    assert_eq!(entry.size_in_lba, 1000);
    // last sector 3047: head 48, sector 24
    assert_eq!(chs(&entry), [32, 33, 0, 48, 24, 0]);
}

#[test]
fn new_one_sector() {
    let entry = MbrPartitionEntry::new(0x0c, 2048, 1);
    assert_eq!(chs(&entry), [32, 33, 0, 32, 33, 0]);
}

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

// Serialization

#[test]
fn bytes_roundtrip() {
    for (ptype, start, size, bytes) in SFDISK {
        let entry = MbrPartitionEntry::from_bytes(&bytes);
        assert_eq!(entry.partition_type, ptype);
        assert_eq!(entry.start_in_lba, start);
        assert_eq!(entry.size_in_lba, size);
        assert_eq!(entry.to_bytes().unwrap(), bytes);
    }
    let bytes: [u8; 16] = std::array::from_fn(|i| 0xf0 | i as u8);
    let entry = MbrPartitionEntry::from_bytes(&bytes);
    assert_eq!(entry.boot_indicator, 0xf0);
    assert_eq!(entry.end_cylinder, 0xf7);
    assert_eq!(entry.start_in_lba, 0xfbfa_f9f8);
    assert_eq!(entry.size_in_lba, 0xfffe_fdfc);
    assert_eq!(entry.to_bytes().unwrap(), bytes);
}

#[test]
fn write_partition_at_offset() {
    let mut dev = Cursor::new(vec![0xee; MBR_SIZE]);
    dev.seek(SeekFrom::Start(446)).unwrap();
    let (ptype, start, size, bytes) = SFDISK[0];
    write_partition(&mut dev, &MbrPartitionEntry::new(ptype, start, size)).unwrap();
    assert_eq!(dev.position(), 462);
    let dev = dev.into_inner();
    assert_eq!(dev[446..462], bytes);
    assert!(dev[..446].iter().chain(&dev[462..]).all(|b| *b == 0xee));
}

// Parsing

#[test]
fn parse_sfdisk_table() {
    let entries: Vec<[u8; 16]> = SFDISK[..4].iter().map(|e| e.3).collect();
    let table = parse_partition_table(&mbr(&entries)).unwrap();
    assert_eq!(table.len(), 4);
    for (entry, (ptype, start, size, bytes)) in table.iter().zip(SFDISK) {
        assert_eq!(entry.partition_type, ptype);
        assert_eq!(entry.start_in_lba, start);
        assert_eq!(entry.size_in_lba, size);
        assert_eq!(entry.to_bytes().unwrap(), bytes);
    }
}

#[test]
fn parse_skips_empty_entries() {
    let used = MbrPartitionEntry::new(0x0c, 2048, 100).to_bytes().unwrap();
    let no_type = MbrPartitionEntry::new(0, 2048, 100).to_bytes().unwrap();
    let no_size = MbrPartitionEntry::new(0x07, 4096, 0).to_bytes().unwrap();
    let table = parse_partition_table(&mbr(&[no_type, used, no_size, [0; 16]])).unwrap();
    assert_eq!(table.len(), 1);
    assert_eq!(table[0].start_in_lba, 2048);
    assert!(parse_partition_table(&mbr(&[])).unwrap().is_empty());
}

#[test]
fn parse_bad_signature() {
    let mut buf = mbr(&[SFDISK[0].3]);
    buf[511] = 0;
    assert_eq!(
        parse_partition_table(&buf).unwrap_err().to_string(),
        "Bad mbr signature"
    );
    buf[510..512].copy_from_slice(&[0xaa, 0x55]);
    assert!(parse_partition_table(&buf).is_err());
}

#[test]
fn parse_longer_buffer() {
    // e.g. a 4K sector: only the first 512 bytes are used
    let mut buf = mbr(&[SFDISK[0].3]);
    buf.resize(4096, 0xff);
    assert_eq!(parse_partition_table(&buf).unwrap().len(), 1);
}

#[test]
fn parse_short_buffer() {
    let buf = mbr(&[SFDISK[0].3]);
    for len in [0, 1, 446, 510, 511] {
        assert!(parse_partition_table(&buf[..len]).is_err(), "len {len}");
    }
}
