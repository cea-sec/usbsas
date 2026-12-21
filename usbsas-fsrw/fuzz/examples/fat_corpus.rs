//! Generate the seed corpus of the `fat` target, and the FAT seeds of the
//! `fatfs` one, in the directories given as arguments (see `gen_corpus.sh`).
//!
//! The FAT type only depends on the number of clusters: a FAT32 volume is at
//! least 32 MiB with a FAT of 256 KiB. [`shrink`] removes the unused end of the
//! FAT and of the volume. FatFs (C) refuses a FAT too small for the number of
//! clusters: its seeds keep the whole FAT, and there is no FAT32 one.
//!
//! There are seeds with each sector size of mass storage devices. Volumes with
//! sectors larger than 512 bytes have fewer files, to keep the image small.

use fatfs::{Dir, FatType, FileSystem, FormatVolumeOptions, FsOptions};
use std::{
    io::{Cursor, Write},
    path::Path,
};
use usbsas_fsrw::{FSRead, fat::FatReader, ff::ExFatFsReader};
use usbsas_fsrw_fuzz::SECTOR_SIZES;
use usbsas_proto::common::FileType;

type Disk = Cursor<Vec<u8>>;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [out, out_fatfs] = args.as_slice() else {
        panic!("usage: fat_corpus FAT_OUT_DIR FATFS_OUT_DIR");
    };
    for sector_size in SECTOR_SIZES {
        write_seeds(Path::new(out), Path::new(out_fatfs), sector_size as usize);
    }
}

fn write_seeds(out: &Path, out_fatfs: &Path, sector_size: usize) {
    for (name, fat_type, sectors) in [
        ("fat12", FatType::Fat12, 400),
        ("fat16", FatType::Fat16, 5_000),
        ("fat32", FatType::Fat32, 68_000),
    ] {
        let name = format!("{name}_{sector_size}");
        let mut disk = Cursor::new(vec![0; sectors as usize * sector_size]);
        // One sector per cluster and a single FAT: the smallest volumes
        let options = FormatVolumeOptions::new()
            .bytes_per_sector(sector_size as u16)
            .total_sectors(sectors)
            .bytes_per_cluster(sector_size as u32)
            .fats(1)
            // A whole number of sectors
            .max_root_dir_entries((sector_size / 32).max(64) as u16)
            .volume_label(*b"USBSAS     ");
        fatfs::format_volume(&mut disk, options).unwrap();
        let fs = FileSystem::new(&mut disk, FsOptions::new()).unwrap();
        assert_eq!(fs.fat_type(), fat_type);
        let clusters = fs.stats().unwrap().total_clusters();
        fill(&fs.root_dir(), sector_size);
        fs.unmount().unwrap();

        let image = disk.into_inner();
        let seed = shrink(&image, fat_type, clusters, sector_size, false);
        let tree = list::<FatReader<_>>(&image, sector_size);
        assert!(!tree.is_empty());
        assert_eq!(
            list::<FatReader<_>>(&seed, sector_size),
            tree,
            "{name}: shrinking changed the files"
        );
        std::fs::write(out.join(&name), seed).unwrap();

        // The FAT of a FAT32 volume is at least 256 KiB
        if fat_type != FatType::Fat32 {
            let seed = shrink(&image, fat_type, clusters, sector_size, true);
            assert_eq!(
                list::<ExFatFsReader<_>>(&seed, sector_size),
                tree,
                "{name}: FatFs reads other files"
            );
            std::fs::write(out_fatfs.join(&name), seed).unwrap();
        }
    }
}

fn fill(root: &Dir<&mut Disk>, sector_size: usize) {
    let write = |path: &str, content: &[u8]| {
        let mut file = root.create_file(path).unwrap();
        file.write_all(content).unwrap();
        file.flush().unwrap();
    };
    write("HELLO.TXT", b"hello usbsas\n");
    write("empty.txt", b"");
    write("a long n\u{e0}me \u{4f60}\u{597d}.txt", b"long file name\n");
    root.create_dir("dir").unwrap();
    if sector_size == 512 {
        root.create_dir("dir/nested").unwrap();
        write("dir/nested/deep.txt", b"deep\n");
    }
    // Fragmented: the clusters of both files are interleaved
    {
        let mut a = root.create_file("dir/a.bin").unwrap();
        let mut b = root.create_file("dir/b.bin").unwrap();
        for _ in 0..if sector_size == 512 { 3 } else { 2 } {
            a.write_all(&vec![b'a'; sector_size]).unwrap();
            b.write_all(&vec![b'b'; sector_size]).unwrap();
        }
    }
    if sector_size == 512 {
        // A directory of several clusters
        root.create_dir("many").unwrap();
        for i in 0..12 {
            write(&format!("many/a rather long file name {i}"), b"");
        }
    }
    // Deleted entries
    write("deleted file.txt", b"deleted\n");
    root.remove("deleted file.txt").unwrap();
}

/// Path, type, size, timestamp and content of all files
fn list<'a, R: FSRead<Cursor<&'a [u8]>>>(
    image: &'a [u8],
    sector_size: usize,
) -> Vec<(String, FileType, u64, i64, Vec<u8>)> {
    let mut fs = R::new(Cursor::new(image), sector_size as u32).unwrap();
    let mut files = Vec::new();
    let mut dirs = vec!["/".to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs.read_dir(&dir).unwrap() {
            let (ftype, size, timestamp) = fs.get_attr(&entry.path).unwrap();
            let mut content = Vec::new();
            if ftype == FileType::Directory {
                dirs.push(entry.path.clone());
            } else {
                content.resize(size as usize, 0);
                let read = fs.read_file(&entry.path, &mut content, 0, size).unwrap();
                assert_eq!(read, size, "{}", entry.path);
            }
            files.push((entry.path, ftype, size, timestamp, content));
        }
    }
    files
}

fn u16_at(data: &[u8], pos: usize) -> usize {
    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()).into()
}

fn u32_at(data: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap())
}

/// Remove the clusters after the last allocated one, and their sectors of the
/// FAT unless `keep_fat`.
/// The boot sector still has the same number of clusters, hence the same FAT
/// type. The volume must have a single FAT and one sector per cluster.
fn shrink(
    image: &[u8],
    fat_type: FatType,
    clusters: u32,
    sector_size: usize,
    keep_fat: bool,
) -> Vec<u8> {
    assert_eq!((image[0x0d], image[0x10]), (1, 1));
    let entry_bits = match fat_type {
        FatType::Fat12 => 12,
        FatType::Fat16 => 16,
        FatType::Fat32 => 32,
    };
    let fat_start = u16_at(image, 0x0e) * sector_size;
    let root_dir_len = u16_at(image, 0x11) * 32;
    let fat_sectors = match u16_at(image, 0x16) {
        0 => u32_at(image, 0x24) as usize,
        sectors => sectors,
    };
    let fat_end = fat_start + fat_sectors * sector_size;

    // Entries after the last cluster are marked as used, ignore them
    let entries_len = (clusters as usize + 2) * entry_bits / 8;
    let fat = &image[fat_start..fat_start + entries_len];
    let used_len = fat.iter().rposition(|&b| b != 0).unwrap() + 1;
    let used_clusters = (used_len * 8).div_ceil(entry_bits) - 2;
    let new_fat_sectors = if keep_fat {
        fat_sectors
    } else {
        used_len.div_ceil(sector_size)
    };

    let data_end = fat_end + root_dir_len + used_clusters * sector_size;
    let mut seed = image[..fat_start + new_fat_sectors * sector_size].to_vec();
    seed.extend(&image[fat_end..data_end]);

    let removed = fat_sectors - new_fat_sectors;
    match u16_at(image, 0x13) {
        0 => {
            let sectors = u32_at(image, 0x20) - removed as u32;
            seed[0x20..0x24].copy_from_slice(&sectors.to_le_bytes());
        }
        sectors => {
            let sectors = (sectors - removed) as u16;
            seed[0x13..0x15].copy_from_slice(&sectors.to_le_bytes());
        }
    }
    if fat_type == FatType::Fat32 {
        seed[0x24..0x28].copy_from_slice(&(new_fat_sectors as u32).to_le_bytes());
    } else {
        seed[0x16..0x18].copy_from_slice(&(new_fat_sectors as u16).to_le_bytes());
    }
    seed
}
