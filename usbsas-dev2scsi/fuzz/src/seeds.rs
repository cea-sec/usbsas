//! Small disk images, the seeds of the `partitions` target.

use crate::{BLOCK_SIZES, gpt};

/// First sector of the partitions of the GPT seeds
pub const GPT_FIRST: u64 = 4;
/// Entries of a table of the usual size, 16 KiB
pub const GPT_FULL: usize = 128;

fn put(image: &mut Vec<u8>, offset: usize, bytes: &[u8]) {
    if image.len() < offset + bytes.len() {
        image.resize(offset + bytes.len(), 0);
    }
    image[offset..offset + bytes.len()].copy_from_slice(bytes);
}

type WriteFs = fn(&mut Vec<u8>, usize);

/// What dev2scsi looks at in each file system, and the type it returns.
pub const FILESYSTEMS: [(&str, &str, WriteFs); 6] = [
    ("fat16", "FAT", |image, start| {
        put(image, start + 0x2b, b"FAT16 LABELFAT16   ")
    }),
    ("fat32", "FAT", |image, start| {
        put(image, start + 0x47, b"FAT32 LABELFAT32   ")
    }),
    ("exfat", "EXFAT", |image, start| {
        put(image, start + 3, b"EXFAT   ")
    }),
    ("ntfs", "NTFS", |image, start| {
        put(image, start + 3, b"NTFS    ")
    }),
    ("ext4", "Linux/Ext", |image, start| {
        put(image, start + 0x438, &[0x53, 0xef]);
        put(image, start + 0x460, &0x2c2u32.to_le_bytes());
        put(image, start + 0x478, b"ext4 label");
    }),
    ("iso9660", "ISO9660", |image, start| {
        put(image, start + 0x8001, b"CD001")
    }),
];

/// Pad to a whole number of sectors, of any size.
fn pad(mut image: Vec<u8>) -> Vec<u8> {
    let len = image.len().next_multiple_of(4096);
    image.resize(len, 0);
    image
}

fn mbr(image: &mut Vec<u8>, partitions: &[(u8, u32, u32)]) {
    for (i, (ptype, start, count)) in partitions.iter().enumerate() {
        let entry = 446 + 16 * i;
        put(image, entry + 4, &[*ptype]);
        put(image, entry + 8, &start.to_le_bytes());
        put(image, entry + 12, &count.to_le_bytes());
    }
    put(image, 510, &[0x55, 0xaa]);
}

/// A file system without partition table.
pub fn whole_device(write_fs: WriteFs) -> Vec<u8> {
    let mut image = vec![];
    write_fs(&mut image, 0);
    pad(image)
}

/// A file system of each type but ISO9660, in the MBR partitions.
pub fn mbr_partitions(block_size: usize) -> Vec<u8> {
    let mut image = vec![];
    let types = [0x06, 0x0c, 0x07, 0x83];
    let filesystems = [0, 1, 3, 4];
    let mut entries = vec![];
    // An ext superblock is up to 0x488: 3 sectors of 512 bytes
    for (i, (ptype, fs)) in types.into_iter().zip(filesystems).enumerate() {
        let start = 1 + 3 * i;
        FILESYSTEMS[fs].2(&mut image, start * block_size);
        entries.push((ptype, start as u32, 3));
    }
    mbr(&mut image, &entries);
    pad(image)
}

/// A GPT with these partitions: first and last sectors, and name.
fn gpt(block_size: usize, first_usable: u64, partitions: &[(u64, u64, String)]) -> Vec<u8> {
    let mut image = vec![];
    mbr(&mut image, &[(0xee, 1, u32::MAX)]);

    let mut header = b"EFI PART\0\0\x01\0".to_vec();
    header.extend(92u32.to_le_bytes());
    header.resize(0x18, 0);
    header.extend(1u64.to_le_bytes());
    header.extend((1u64 << 40).to_le_bytes()); // backup
    header.extend(first_usable.to_le_bytes());
    header.extend((1u64 << 40).to_le_bytes()); // last usable
    header.extend([0x42; 16]);
    header.extend(2u64.to_le_bytes());
    header.extend((partitions.len() as u32).to_le_bytes());
    header.extend(128u32.to_le_bytes());
    put(&mut image, block_size, &header);

    for (i, (first, last, name)) in partitions.iter().enumerate() {
        let mut entry = vec![0x11; 16];
        entry.extend([i as u8 + 1; 16]);
        entry.extend(first.to_le_bytes());
        entry.extend(last.to_le_bytes());
        entry.extend([0; 8]);
        entry.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        put(&mut image, 2 * block_size + 128 * i, &entry);
    }
    image
}

/// A GPT with two partitions, the second one at the end of a large device.
pub fn gpt_partitions(block_size: usize, write_fs: WriteFs) -> Vec<u8> {
    let partitions = [(GPT_FIRST, 100), ((1 << 40) - 100, 1 << 40)]
        .map(|(first, last)| (first, last, "name".to_owned()));
    let mut image = gpt(block_size, GPT_FIRST, &partitions);
    write_fs(&mut image, GPT_FIRST as usize * block_size);
    let mut image = pad(image);
    gpt::update_checksums(&mut image);
    image
}

/// A GPT with a full table, like the ones of phones. To keep the image small,
/// partitions share a file system of each type but ISO9660.
pub fn gpt_full() -> Vec<u8> {
    let block_size = 512;
    let filesystems = &FILESYSTEMS[..5];
    let first_usable = 2 + (GPT_FULL * 128 / block_size) as u64;
    // An ext superblock is up to 0x488: 3 sectors
    let start = |fs: usize| first_usable + 3 * fs as u64;
    let partitions: Vec<_> = (0..GPT_FULL)
        .map(|i| {
            let first = start(i % filesystems.len());
            (first, first + 2, format!("partition {i}"))
        })
        .collect();
    let mut image = gpt(block_size, first_usable, &partitions);
    for (i, (_, _, write_fs)) in filesystems.iter().enumerate() {
        write_fs(&mut image, start(i) as usize * block_size);
    }
    let mut image = pad(image);
    gpt::update_checksums(&mut image);
    image
}

/// All the seeds, with their name.
pub fn all() -> Vec<(String, Vec<u8>)> {
    let mut seeds = vec![("gpt_full".to_owned(), gpt_full())];
    for (name, _, write_fs) in FILESYSTEMS {
        seeds.push((format!("whole_{name}"), whole_device(write_fs)));
        seeds.push((format!("gpt_512_{name}"), gpt_partitions(512, write_fs)));
    }
    for block_size in BLOCK_SIZES {
        let block_size = block_size as usize;
        seeds.push((format!("mbr_{block_size}"), mbr_partitions(block_size)));
        seeds.push((
            format!("gpt_{block_size}"),
            gpt_partitions(block_size, FILESYSTEMS[0].2),
        ));
    }
    seeds
}
