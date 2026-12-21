//! Helpers shared by the fuzz targets of usbsas-fsrw.

pub mod fat_writer;
pub mod fatfs;
pub mod ntfs3g;

use usbsas_fsrw::FSRead;
use usbsas_proto::common::FileType;

/// Sector sizes of mass storage devices.
pub const SECTOR_SIZES: [u32; 4] = [512, 1024, 2048, 4096];

/// Most directory entries visited by [`walk`].
const MAX_ENTRIES: usize = 10_000;
/// Deepest directory visited by [`walk`] (hard links can make loops).
const MAX_DEPTH: u32 = 32;
/// Most bytes read from a file: its size comes from the image.
const MAX_READ: u64 = 1 << 20;
const CHUNK: usize = 64 * 1024;

/// Visit the whole file system, like usbsas does when it copies files:
/// list each directory, stat each entry and read each regular file.
pub fn walk<T>(fs: &mut impl FSRead<T>) {
    let mut budget = MAX_ENTRIES;
    let mut buf = vec![0; CHUNK];
    let _ = fs.get_attr("/");
    walk_dir(fs, "/", 0, &mut budget, &mut buf);
}

fn walk_dir<T>(
    fs: &mut impl FSRead<T>,
    dir: &str,
    depth: u32,
    budget: &mut usize,
    buf: &mut Vec<u8>,
) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = fs.read_dir(dir) else {
        return;
    };
    for entry in entries {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        match fs.get_attr(&entry.path) {
            Ok((FileType::Directory, _, _)) => walk_dir(fs, &entry.path, depth + 1, budget, buf),
            Ok((FileType::Regular, size, _)) => read(fs, &entry.path, size, buf),
            _ => {}
        }
    }
}

fn read<T>(fs: &mut impl FSRead<T>, path: &str, size: u64, buf: &mut Vec<u8>) {
    let mut offset = 0;
    while offset < size.min(MAX_READ) {
        match fs.read_file(path, buf, offset, CHUNK as u64) {
            Ok(0) | Err(_) => return,
            Ok(n) => offset += n,
        }
    }
    // Reading at (or past) the end must not panic either
    let _ = fs.read_file(path, buf, size, CHUNK as u64);
    let _ = fs.read_file(path, buf, size.saturating_add(1), CHUNK as u64);
}
