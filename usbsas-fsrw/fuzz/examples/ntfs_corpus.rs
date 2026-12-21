//! Generate the seed corpus of the `ntfs` target in the directory given as
//! argument (see `gen_corpus.sh`).
//!
//! The smallest NTFS volume is over 1 MiB, almost all of it never looked at by
//! the reader ($LogFile, $UpCase, free space...): most mutations would be
//! wasted. So volumes are written with ntfs-3g, then [`shrink`] drops these
//! clusters.
//!
//! There are seeds with each sector size of mass storage devices: MFT records
//! are at least one sector.

use std::{
    collections::BTreeSet,
    io::{Cursor, Write},
    ops::Range,
    path::Path,
};
use usbsas_fsrw::{
    FSRead, FSWrite,
    ntfs::{NTFS, NTFS3G},
};
use usbsas_fsrw_fuzz::SECTOR_SIZES;
use usbsas_proto::common::FileType;

/// The end of each block of a record is saved in its update sequence array,
/// whatever the sector size is
const BLOCK_SIZE: usize = 512;
/// Size of the MFT records, unless sectors are larger
const MIN_RECORD_SIZE: usize = 1024;
const TIMESTAMP: i64 = 1_700_000_000;
/// First MFT record of regular files, the ones before are metafiles
const FIRST_USER_RECORD: u64 = 24;
const ROOT_RECORD: u64 = 5;
/// Clusters kept of the data of each file
const MAX_DATA_CLUSTERS: u64 = 4;

/// Files created to fragment the volume of `attribute_list`, for each
/// [`MIN_RECORD_SIZE`] of a record
const SMALL_FILES: usize = 800;

const AT_ATTRIBUTE_LIST: u32 = 0x20;
const AT_DATA: u32 = 0x80;
const AT_INDEX_ALLOCATION: u32 = 0xa0;
const AT_BITMAP: u32 = 0xb0;
const AT_END: u32 = 0xffff_ffff;

type Writer = Box<NTFS3G<Cursor<Vec<u8>>>>;

fn main() {
    let out = std::env::args().nth(1).expect("usage: ntfs_corpus OUT_DIR");
    let out = Path::new(&out);
    for sector_size in SECTOR_SIZES {
        write_seeds(out, sector_size as usize);
    }
}

fn write_seeds(out: &Path, sector_size: usize) {
    for (name, size, fill) in [
        ("files", 2 << 20, files as fn(&mut Writer, usize)),
        ("index", 2 << 20, index),
        (
            "attrlist",
            (12 << 20) * record_size(sector_size) / MIN_RECORD_SIZE,
            attribute_list,
        ),
    ] {
        let disk = Cursor::new(vec![0; size]);
        let sectors = (size / sector_size) as u64;
        let mut fs = Box::new(NTFS3G::mkfs(disk, sector_size as u64, sectors, None).unwrap());
        fill(&mut fs, sector_size);
        let image = fs.unmount_fs().unwrap().into_inner();
        let seed = shrink(&image, sector_size);
        let tree = list(&image, sector_size);
        assert!(!tree.is_empty());
        assert_eq!(
            list(&seed, sector_size),
            tree,
            "{name}: shrinking changed the files"
        );
        // With large records, the directory of `index` may have one too
        assert!(
            name != "attrlist" || has_attribute_list(&seed, sector_size),
            "{name}"
        );
        std::fs::write(out.join(format!("{name}_{sector_size}")), seed).unwrap();
    }
}

fn record_size(sector_size: usize) -> usize {
    sector_size.max(MIN_RECORD_SIZE)
}

fn file(fs: &mut Writer, path: &str, content: &[u8]) {
    let mut file = fs.newfile(path, TIMESTAMP).unwrap();
    file.write_all(content).unwrap();
}

/// Resident and non resident data, sub directories
fn files(fs: &mut Writer, _sector_size: usize) {
    file(fs, "/hello.txt", b"hello usbsas\n");
    file(fs, "/empty.txt", b"");
    file(fs, "/h\u{e9}llo \u{1f600}", b"unicode name\n");
    fs.newdir("/dir", TIMESTAMP).unwrap();
    fs.newdir("/dir/nested", TIMESTAMP).unwrap();
    file(fs, "/dir/nested/deep.txt", b"deep\n");
    file(fs, "/dir/blocks.bin", &[b'b'; 6000]);
}

/// A directory with more entries than its record can hold: $INDEX_ALLOCATION
fn index(fs: &mut Writer, sector_size: usize) {
    // Files have a record each: fewer large ones
    let entries = if sector_size > MIN_RECORD_SIZE { 9 } else { 20 };
    fs.newdir("/many", TIMESTAMP).unwrap();
    for i in 0..entries {
        file(fs, &format!("/many/{i:02}{}", "n".repeat(200)), b"");
    }
}

/// A file too fragmented for its data runs to fit in a record:
/// $ATTRIBUTE_LIST
fn attribute_list(fs: &mut Writer, sector_size: usize) {
    let small_files = SMALL_FILES * record_size(sector_size) / MIN_RECORD_SIZE;
    file(fs, "/hello.txt", b"hello usbsas\n");
    // Files of one cluster, then a large one filling the volume: removing
    // half of the small ones leaves holes. ntfs-3g allocates even and odd
    // files in different places: remove every other one of both for holes of
    // one cluster. They're in a directory to also remove its large index.
    let small = |i| format!("/fill/{i}");
    let (holes, kept): (Vec<_>, Vec<_>) = (0..small_files).partition(|i| matches!(i % 4, 0 | 3));
    fs.newdir("/fill", TIMESTAMP).unwrap();
    for i in 0..small_files {
        file(fs, &small(i), &[b'f'; 4096]);
    }
    fill_volume(fs, "/fill/large");
    for i in holes {
        fs.removefile(&small(i)).unwrap();
    }
    fill_volume(fs, "/fragmented.bin");
    for i in kept {
        fs.removefile(&small(i)).unwrap();
    }
    fs.removefile("/fill/large").unwrap();
    fs.removefile("/fill").unwrap();
}

/// Write a file until the volume is full
fn fill_volume(fs: &mut Writer, path: &str) {
    let mut file = fs.newfile(path, TIMESTAMP).unwrap();
    while file.write_all(&[b'F'; 4096]).is_ok() {}
}

/// Path, type, size and timestamp of all files
fn list(image: &[u8], sector_size: usize) -> Vec<(String, FileType, u64, i64)> {
    let mut fs = NTFS::new(Cursor::new(image), sector_size as u32).unwrap();
    let mut files = Vec::new();
    let mut dirs = vec!["/".to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs.read_dir(&dir).unwrap() {
            let (ftype, size, timestamp) = fs.get_attr(&entry.path).unwrap();
            if ftype == FileType::Directory {
                dirs.push(entry.path.clone());
            } else {
                // Also check that data is still reachable
                let mut buf = vec![0; 4096];
                let read = fs.read_file(&entry.path, &mut buf, 0, 4096).unwrap();
                assert_eq!(read, size.min(4096));
                assert!(buf[..read as usize].iter().all(|&b| b != 0));
            }
            files.push((entry.path, ftype, size, timestamp));
        }
    }
    files
}

/// Whether a record has an $ATTRIBUTE_LIST
fn has_attribute_list(image: &[u8], sector_size: usize) -> bool {
    image
        .chunks(record_size(sector_size))
        .filter(|record| record.starts_with(b"FILE") && record[0x16] & 1 != 0)
        .any(|record| {
            // Attributes are sorted by type: it follows $STANDARD_INFORMATION
            let first = u16_at(record, 0x14);
            let second = first + u32_at(record, first + 4) as usize;
            u32_at(record, second) == AT_ATTRIBUTE_LIST
        })
}

fn u16_at(data: &[u8], pos: usize) -> usize {
    u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()).into()
}

fn u32_at(data: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], pos: usize) -> u64 {
    u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap())
}

/// Swap the last 2 bytes of the sectors of a record with the ones saved in its
/// update sequence array.
fn unfixup(record: &mut [u8]) {
    let usa = u16_at(record, 4);
    for i in 1..u16_at(record, 6) {
        record.copy_within(usa + 2 * i..usa + 2 * i + 2, i * BLOCK_SIZE - 2);
    }
}

fn fixup(record: &mut [u8]) {
    let usa = u16_at(record, 4);
    for i in 1..u16_at(record, 6) {
        let end = i * BLOCK_SIZE - 2;
        record.copy_within(end..end + 2, usa + 2 * i);
        record.copy_within(usa..usa + 2, end);
    }
}

/// A data run
struct Run {
    vcn: u64,
    lcn: u64,
    len: u64,
    /// Where the LCN (relative to the one of the previous run) is encoded
    delta: Range<usize>,
}

/// Non resident attributes of a record: type and data runs (not sparse)
fn attributes(record: &[u8]) -> Vec<(u32, Vec<Run>)> {
    let mut attributes = Vec::new();
    let mut attr = u16_at(record, 0x14);
    while u32_at(record, attr) != AT_END {
        if record[attr + 8] != 0 {
            let mut runs = Vec::new();
            let mut vcn = u64_at(record, attr + 0x10);
            let mut lcn = 0i64;
            let mut pos = attr + u16_at(record, attr + 0x20);
            while record[pos] != 0 {
                let len_end = pos + 1 + usize::from(record[pos] & 0xf);
                let delta = len_end..len_end + usize::from(record[pos] >> 4);
                let mut len = [0; 8];
                len[..len_end - pos - 1].copy_from_slice(&record[pos + 1..len_end]);
                let len = u64::from_le_bytes(len);
                pos = delta.end;
                if !delta.is_empty() {
                    let negative = record[delta.end - 1] & 0x80 != 0;
                    let mut bytes = [if negative { 0xff } else { 0 }; 8];
                    bytes[..delta.len()].copy_from_slice(&record[delta.clone()]);
                    lcn += i64::from_le_bytes(bytes);
                    let lcn = lcn.try_into().unwrap();
                    runs.push(Run {
                        vcn,
                        lcn,
                        len,
                        delta,
                    });
                }
                vcn += len;
            }
            attributes.push((u32_at(record, attr), runs));
        }
        attr += u32_at(record, attr + 4) as usize;
    }
    attributes
}

/// Replace the data runs of the $DATA of the MFT's own record: `lcns` has the
/// LCN of each cluster, None for a sparse one.
fn set_mft_runs(record: &mut Vec<u8>, lcns: impl Iterator<Item = Option<u64>>) {
    let mut runs: Vec<(u16, Option<u64>)> = Vec::new();
    for lcn in lcns {
        match runs.last_mut() {
            Some((len, None)) if lcn.is_none() => *len += 1,
            Some((len, Some(first))) if lcn == Some(*first + u64::from(*len)) => *len += 1,
            _ => runs.push((1, lcn)),
        }
    }
    let record_size = record.len();
    let mut encoded = Vec::new();
    let mut previous = 0;
    for (len, lcn) in runs {
        encoded.push(if lcn.is_some() { 0x22 } else { 0x02 });
        encoded.extend(len.to_le_bytes());
        if let Some(lcn) = lcn {
            let lcn = i16::try_from(lcn).unwrap();
            encoded.extend((lcn - previous).to_le_bytes());
            previous = lcn;
        }
    }
    encoded.push(0);

    let mut attr = u16_at(record, 0x14);
    while u32_at(record, attr) != AT_DATA {
        attr += u32_at(record, attr + 4) as usize;
    }
    let old_len = u32_at(record, attr + 4) as usize;
    let runs_offset = u16_at(record, attr + 0x20);
    let len = (runs_offset + encoded.len()).next_multiple_of(8);
    encoded.resize(len - runs_offset, 0);
    let used = u32_at(record, 0x18) as usize + len - old_len;
    record.splice(attr + runs_offset..attr + old_len, encoded);
    assert!(used <= record_size);
    record.resize(record_size, 0);
    record[attr + 4..attr + 8].copy_from_slice(&(len as u32).to_le_bytes());
    record[0x18..0x1c].copy_from_slice(&(used as u32).to_le_bytes());
}

/// Remove the clusters that the reader doesn't need: what's left is the boot
/// sector, the MFT records in use, the indexes and the beginning of the files.
///
/// Clusters are kept in the same order, so the LCNs relative to the previous
/// run in the data runs never get larger, and can be replaced in place. The
/// ones of removed clusters get wrong (or sparse if they become 0). Only the
/// data runs of the MFT are rewritten, with sparse runs for removed clusters.
fn shrink(image: &[u8], sector_size: usize) -> Vec<u8> {
    let record_size = record_size(sector_size);
    let cluster_size = u16_at(image, 0x0b) * usize::from(image[0x0d]);
    let cluster = |lcn: u64| lcn as usize * cluster_size..(lcn as usize + 1) * cluster_size;
    let mft_lcn = u64_at(image, 0x30);

    let mut mft_record = image[cluster(mft_lcn)][..record_size].to_vec();
    unfixup(&mut mft_record);
    let mft_lcns: Vec<u64> = attributes(&mft_record)
        .into_iter()
        .filter(|(ty, _)| *ty == AT_DATA)
        .flat_map(|(_, runs)| runs)
        .flat_map(|run| run.lcn..run.lcn + run.len)
        .collect();

    // Records in use, without fixups
    let mut records = Vec::new();
    let mut keep = BTreeSet::from([0]);
    let positions = mft_lcns
        .iter()
        .flat_map(|&lcn| cluster(lcn).step_by(record_size).map(move |pos| (lcn, pos)));
    for (number, (_, pos)) in positions.enumerate() {
        let mut record = image[pos..pos + record_size].to_vec();
        if !record.starts_with(b"FILE") || record[0x16] & 1 == 0 {
            continue;
        }
        unfixup(&mut record);
        keep.insert(mft_lcns[number * record_size / cluster_size]);
        // Extent records have the number of their base record
        let base = match u64_at(&record, 0x20) & 0xffff_ffff_ffff {
            0 => number as u64,
            base => base,
        };
        if base == ROOT_RECORD || base >= FIRST_USER_RECORD {
            for (ty, runs) in attributes(&record) {
                let max_vcn = match ty {
                    AT_ATTRIBUTE_LIST | AT_INDEX_ALLOCATION | AT_BITMAP => u64::MAX,
                    AT_DATA => MAX_DATA_CLUSTERS,
                    _ => 0,
                };
                for run in runs {
                    let len = run.len.min(max_vcn.saturating_sub(run.vcn));
                    keep.extend(run.lcn..run.lcn + len);
                }
            }
        }
        records.push((pos, record));
    }

    let new_lcn = |lcn: u64| keep.range(..lcn).count() as u64;
    let mut image = image.to_vec();
    for (pos, mut record) in records {
        for (_, runs) in attributes(&record) {
            let mut previous = 0;
            for run in runs {
                let lcn = new_lcn(run.lcn) as i64;
                let delta = (lcn - previous).to_le_bytes();
                previous = lcn;
                let len = run.delta.len();
                record[run.delta].copy_from_slice(&delta[..len]);
            }
        }
        if pos == cluster(mft_lcn).start {
            let lcns = mft_lcns
                .iter()
                .map(|lcn| keep.contains(lcn).then(|| new_lcn(*lcn)));
            set_mft_runs(&mut record, lcns);
        }
        fixup(&mut record);
        image[pos..pos + record_size].copy_from_slice(&record);
    }
    let sectors = (keep.len() * cluster_size / sector_size) as u64;
    image[0x28..0x30].copy_from_slice(&sectors.to_le_bytes());
    image[0x30..0x38].copy_from_slice(&new_lcn(mft_lcn).to_le_bytes());
    keep.iter()
        .flat_map(|&lcn| &image[cluster(lcn)])
        .copied()
        .collect()
}
