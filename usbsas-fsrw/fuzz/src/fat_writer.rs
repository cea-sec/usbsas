//! Fuzzing of the FAT writer (fatfs): create a file system, then directories
//! and files like usbsas-files2fs does, with the operations of
//! [`ntfs3g`](crate::ntfs3g).
//!
//! The result is checked twice:
//! - with the FAT reader: every successful operation must be there, and
//!   nothing else,
//! - with [`fsck`], as the reader uses fatfs too: both would agree on a
//!   mistake, other systems wouldn't.
//!
//! FAT names are case insensitive: creating a directory whose name only
//! differs by case from an existing one is the same directory, but a file must
//! never be created over another one.

use crate::ntfs3g::{Content, FRAGMENT_WRITE_SIZE, Name, Op, child, flip_case, pattern, pick};
use arbitrary::Arbitrary;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use usbsas_fsrw::{
    FSRead, FSWrite,
    fat::{FatReader, FatWriter},
};
use usbsas_proto::common::{FileType, FsType};

const SECTOR_SIZE: u64 = 512;
const MAX_OPS: usize = 64;
/// Bytes written in all files of an input
const MAX_DATA: usize = 4 << 20;
/// Entries created by an input: each creation reads the whole directory
const MAX_ENTRIES: usize = 128;

/// 1980-01-01T00:00:00Z
const MIN_TIMESTAMP: i64 = 315_532_800;
/// 2107-12-31T23:59:59Z
const MAX_TIMESTAMP: i64 = 4_354_819_199;

/// The FAT type is chosen by fatfs from the size of the volume.
#[derive(Arbitrary, Debug)]
pub enum Size {
    /// FAT12 up to 4200 KiB, may be too small for a file system
    Tiny(u16),
    /// FAT16, from 4200 KiB
    Medium(u16),
    /// FAT32, from 512 MiB
    Large(u16),
}

impl Size {
    fn sectors(&self) -> u64 {
        match self {
            Size::Tiny(n) => u64::from(*n) % 8400,
            Size::Medium(n) => 8400 + u64::from(*n),
            Size::Large(n) => (512 << 11) + u64::from(*n) * 8,
        }
    }
}

/// A fuzz input: the volume size and the operations.
#[derive(Arbitrary, Debug)]
pub struct Input {
    pub size: Size,
    pub ops: Vec<Op>,
}

const PAGE_SIZE: usize = 4096;

/// A disk that only stores what isn't zero, for FAT32 volumes.
#[derive(Clone)]
struct SparseDisk {
    pages: HashMap<u64, Box<[u8; PAGE_SIZE]>>,
    len: u64,
    pos: u64,
}

impl SparseDisk {
    fn new(len: u64) -> Self {
        SparseDisk {
            pages: HashMap::new(),
            len,
            pos: 0,
        }
    }

    /// Page, offset in it, and length of the next IO of at most `len` bytes
    fn span(&self, len: usize) -> (u64, usize, usize) {
        let offset = (self.pos % PAGE_SIZE as u64) as usize;
        let left = self.len.saturating_sub(self.pos).min(PAGE_SIZE as u64) as usize;
        let len = len.min(PAGE_SIZE - offset).min(left);
        (self.pos / PAGE_SIZE as u64, offset, len)
    }

    fn read_at(&self, mut pos: u64, len: usize) -> Vec<u8> {
        assert!(pos + len as u64 <= self.len);
        let mut data = vec![0; len];
        let mut buf = &mut data[..];
        while !buf.is_empty() {
            let offset = (pos % PAGE_SIZE as u64) as usize;
            let len = buf.len().min(PAGE_SIZE - offset);
            if let Some(page) = self.pages.get(&(pos / PAGE_SIZE as u64)) {
                buf[..len].copy_from_slice(&page[offset..offset + len]);
            }
            pos += len as u64;
            buf = &mut buf[len..];
        }
        data
    }
}

impl Read for SparseDisk {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (page, offset, len) = self.span(buf.len());
        match self.pages.get(&page) {
            Some(page) => buf[..len].copy_from_slice(&page[offset..offset + len]),
            None => buf[..len].fill(0),
        }
        self.pos += len as u64;
        Ok(len)
    }
}

impl Write for SparseDisk {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (page, offset, len) = self.span(buf.len());
        assert!(
            buf.is_empty() || len != 0,
            "written past the end of the volume"
        );
        let buf = &buf[..len];
        if self.pages.contains_key(&page) || buf.iter().any(|&b| b != 0) {
            let page = self
                .pages
                .entry(page)
                .or_insert_with(|| Box::new([0; PAGE_SIZE]));
            page[offset..offset + len].copy_from_slice(buf);
        }
        self.pos += len as u64;
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for SparseDisk {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.pos = match pos {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

/// What the file system must contain
enum Entry {
    Dir,
    File {
        timestamp: i64,
        content: Vec<u8>,
    },
    /// An operation failed midway: may or may not exist
    Unknown,
}

/// A written volume and what it must contain
struct Volume {
    disk: SparseDisk,
    model: BTreeMap<String, Entry>,
    /// Directories that couldn't be created, see [`fsck`]
    failed_dirs: usize,
}

/// `path` as compared by fatfs: names are equal if these are
fn fold(path: &str) -> String {
    path.chars().flat_map(char::to_uppercase).collect()
}

/// Names that source readers can give (`is_valid_name`)
fn valid_name(name: &str) -> String {
    let name = name.replace(['/', '\0'], "_");
    match name.as_str() {
        "" | "." | ".." => "_".to_owned(),
        _ => name,
    }
}

struct State {
    fs: FatWriter<SparseDisk>,
    model: BTreeMap<String, Entry>,
    /// Paths of `model` from their [`fold`]
    folded: HashMap<String, String>,
    /// Created directories, "/" included
    dirs: Vec<String>,
    /// Created files
    files: Vec<String>,
    /// Created directories and files
    entries: Vec<String>,
    data_budget: usize,
    entries_budget: usize,
    failed_dirs: usize,
}

impl State {
    fn insert(&mut self, path: String, entry: Entry) {
        self.folded.insert(fold(&path), path.clone());
        self.model.insert(path, entry);
    }

    /// The entry whose name is the same as `path` for FAT
    fn existing(&self, path: &str) -> Option<(&String, &Entry)> {
        self.model.get_key_value(self.folded.get(&fold(path))?)
    }

    fn dir(&mut self, parent: &str, name: &str, timestamp: i64) {
        if self.entries_budget == 0 {
            return;
        }
        self.entries_budget -= 1;
        // Could be the (unknown) short name of another directory
        let path = child(parent, &name.replace('~', "_"));
        let created = self.fs.newdir(&path, timestamp).is_ok();
        self.failed_dirs += usize::from(!created);
        match (created, self.existing(&path)) {
            (true, None) => {
                self.insert(path.clone(), Entry::Dir);
                self.dirs.push(path.clone());
                self.entries.push(path);
            }
            (true, Some((file, Entry::File { .. }))) => {
                panic!("created directory {path:?} over file {file:?}")
            }
            (false, None) => self.insert(path, Entry::Unknown),
            // Ok if it already exists (and then unchanged)
            (_, Some(_)) => {}
        }
    }

    /// Write a file like usbsas-files2fs. Returns its path if it was created.
    fn file(
        &mut self,
        parent: &str,
        name: &str,
        timestamp: i64,
        writes: Vec<Vec<u8>>,
        abort: bool,
    ) -> Option<String> {
        if self.entries_budget == 0 {
            return None;
        }
        self.entries_budget -= 1;
        let path = child(parent, name);
        let existing = self.existing(&path).map(|(existing, entry)| {
            let unknown = matches!(entry, Entry::Unknown);
            (existing.clone(), unknown)
        });
        let Ok(mut file) = self.fs.newfile(&path, timestamp) else {
            if existing.is_none() {
                self.insert(path, Entry::Unknown);
            }
            return None;
        };
        if let Some((existing, unknown)) = existing {
            assert!(
                unknown,
                "created file {path:?} over existing entry {existing:?}"
            );
            return None;
        }
        let mut content = Vec::new();
        let mut failed = false;
        for data in writes {
            // usbsas-files2fs checks this before each write
            assert_eq!(
                file.seek(SeekFrom::End(0)).unwrap(),
                content.len() as u64,
                "{path:?}: size isn't what was written"
            );
            let len = data.len().min(self.data_budget);
            self.data_budget -= len;
            if file.write_all(&data[..len]).is_err() {
                failed = true;
                break;
            }
            content.extend_from_slice(&data[..len]);
        }
        // Explicit flush: dropping the file flushes too but only logs errors
        if file.flush().is_err() {
            failed = true;
        }
        drop(file);
        if failed || abort {
            self.remove(path);
            return None;
        }
        self.fs.settimestamp(&path, timestamp).unwrap();
        self.insert(path.clone(), Entry::File { timestamp, content });
        self.files.push(path.clone());
        self.entries.push(path.clone());
        Some(path)
    }

    fn remove(&mut self, path: String) {
        match self.fs.removefile(&path) {
            Ok(()) => {
                self.model.remove(&path);
                self.folded.remove(&fold(&path));
            }
            Err(_) => self.insert(path, Entry::Unknown),
        }
    }

    fn parent(&self, index: u8) -> String {
        // never empty: contains "/"
        pick(&self.dirs, usize::from(index)).unwrap().clone()
    }

    fn run(&mut self, op: Op) {
        let build = |name: Name| valid_name(&name.build());
        match op {
            Op::Dir {
                parent,
                name,
                timestamp,
            } => self.dir(&self.parent(parent), &build(name), timestamp),
            Op::File {
                parent,
                name,
                timestamp,
                content,
                abort,
            } => {
                let writes = content.writes(self.data_budget);
                let parent = self.parent(parent);
                self.file(&parent, &build(name), timestamp, writes, abort);
            }
            Op::CaseVariant {
                of,
                flips,
                dir,
                timestamp,
                content,
            } => {
                let Some(of) = pick(&self.entries, usize::from(of)).cloned() else {
                    return;
                };
                // entries are always "<parent>/<name>"
                let (parent, name) = of.rsplit_once('/').unwrap();
                let name = flip_case(name, flips);
                if dir {
                    self.dir(parent, &name, timestamp);
                } else {
                    let writes = content.writes(self.data_budget);
                    self.file(parent, &name, timestamp, writes, false);
                }
            }
            Op::Many {
                parent,
                prefix,
                count,
                dirs,
                timestamp,
            } => {
                let parent = self.parent(parent);
                let prefix = build(prefix);
                for n in 0..usize::from(count) % MAX_ENTRIES {
                    let name = format!("{prefix}{n}");
                    if dirs {
                        self.dir(&parent, &name, timestamp);
                    } else {
                        self.file(&parent, &name, timestamp, Vec::new(), false);
                    }
                }
            }
            Op::Fragment {
                parent,
                name,
                count,
                size,
                len,
                seed,
                timestamp,
            } => {
                let parent = self.parent(parent);
                let name = build(name);
                let created: Vec<String> = (0..count)
                    .filter_map(|n| {
                        let data = pattern(seed, 0, usize::from(size));
                        let name = format!("{name}.{n}");
                        self.file(&parent, &name, timestamp, vec![data], false)
                    })
                    .collect();
                for path in created.into_iter().step_by(2) {
                    self.remove(path);
                }
                let writes = Content::Pattern {
                    seed,
                    len,
                    write_size: FRAGMENT_WRITE_SIZE,
                }
                .writes(self.data_budget);
                self.file(&parent, &name, timestamp, writes, false);
            }
            Op::Remove { file } => {
                let Some(path) = pick(&self.files, usize::from(file)).cloned() else {
                    return;
                };
                if matches!(self.model.get(&path), Some(Entry::File { .. })) {
                    self.remove(path);
                }
            }
        }
    }
}

/// Fuzz target: run `input`, then check the file system.
pub fn run(input: Input) {
    if let Some(volume) = execute(input) {
        fsck(&volume.disk, volume.failed_dirs);
        check(volume);
    }
}

/// Create the file system and run the operations of `input`. Returns `None` if
/// the volume is too small for a file system.
fn execute(input: Input) -> Option<Volume> {
    let sectors = input.size.sectors();
    let disk = SparseDisk::new(sectors * SECTOR_SIZE);
    let fs = match FatWriter::mkfs(disk, SECTOR_SIZE, sectors, Some(FsType::Fat)) {
        Ok(fs) => fs,
        Err(err) => {
            assert!(
                matches!(input.size, Size::Tiny(_)),
                "mkfs failed for {sectors} sectors: {err}"
            );
            return None;
        }
    };

    let mut state = State {
        fs,
        model: BTreeMap::new(),
        folded: HashMap::new(),
        dirs: vec!["/".to_owned()],
        files: Vec::new(),
        entries: Vec::new(),
        data_budget: MAX_DATA,
        entries_budget: MAX_ENTRIES,
        failed_dirs: 0,
    };
    for op in input.ops.into_iter().take(MAX_OPS) {
        state.run(op);
    }
    Some(Volume {
        disk: Box::new(state.fs).unmount_fs().expect("unmount_fs"),
        model: state.model,
        failed_dirs: state.failed_dirs,
    })
}

/// Check a timestamp read back: FAT ones have a resolution of 2 seconds.
fn check_timestamp(path: &str, read: i64, written: i64) {
    if (MIN_TIMESTAMP..=MAX_TIMESTAMP).contains(&written) {
        assert_eq!(read, written - written % 2, "{path:?} timestamp");
    } else {
        // Only the year is clamped
        assert!(
            (MIN_TIMESTAMP..=MAX_TIMESTAMP).contains(&read),
            "{path:?} timestamp"
        );
    }
}

/// Read the file system back and compare it with its model.
fn check(volume: Volume) {
    let Volume { disk, model, .. } = volume;
    let mut fs =
        FatReader::new(disk, SECTOR_SIZE as u32).expect("couldn't mount the new file system");

    // Everything on the file system must be expected
    let mut found: BTreeMap<String, FileType> = BTreeMap::new();
    let mut todo = vec!["/".to_owned()];
    while let Some(dir) = todo.pop() {
        for info in fs.read_dir(&dir).expect("read_dir") {
            let ftype = FileType::try_from(info.ftype).unwrap();
            assert!(
                model.contains_key(&info.path),
                "unexpected {ftype:?} {:?}",
                info.path
            );
            if ftype == FileType::Directory {
                todo.push(info.path.clone());
            }
            assert!(
                found.insert(info.path.clone(), ftype).is_none(),
                "duplicate {:?}",
                info.path
            );
        }
    }

    // And everything expected must be on the file system
    for (path, entry) in &model {
        match entry {
            Entry::Unknown => {}
            // fatfs updates the timestamp of a directory when it's written
            Entry::Dir => assert_eq!(found.get(path), Some(&FileType::Directory), "{path:?}"),
            Entry::File { timestamp, content } => {
                assert_eq!(found.get(path), Some(&FileType::Regular), "{path:?}");
                let (_, size, ts) = fs.get_attr(path).expect("get_attr");
                assert_eq!(size, content.len() as u64, "{path:?} size");
                check_timestamp(path, ts, *timestamp);
                let mut buf = vec![0; content.len()];
                let len = fs.read_file(path, &mut buf, 0, size).expect("read_file");
                assert_eq!(len, size, "{path:?} short read");
                assert!(buf == *content, "{path:?} content differs");
            }
        }
    }
}

fn u16_at(data: &[u8], pos: usize) -> u32 {
    u32::from(u16::from_le_bytes([data[pos], data[pos + 1]]))
}

fn u32_at(data: &[u8], pos: usize) -> u32 {
    u16_at(data, pos) | u16_at(data, pos + 2) << 16
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum FatBits {
    Fat12,
    Fat16,
    Fat32,
}

struct Fsck<'a> {
    disk: &'a SparseDisk,
    bits: FatBits,
    fat: Vec<u8>,
    clusters: u32,
    cluster_size: u64,
    data_start: u64,
    /// Clusters of the files and directories seen
    used: HashSet<u32>,
}

impl Fsck<'_> {
    fn fat_entry(&self, cluster: u32) -> u32 {
        let n = cluster as usize;
        match self.bits {
            FatBits::Fat12 => {
                let value = u16_at(&self.fat, n + n / 2);
                if n % 2 == 0 {
                    value & 0xFFF
                } else {
                    value >> 4
                }
            }
            FatBits::Fat16 => u16_at(&self.fat, n * 2),
            FatBits::Fat32 => u32_at(&self.fat, n * 4) & 0x0FFF_FFFF,
        }
    }

    /// Clusters of the chain starting at `first`, marked as used
    fn chain(&mut self, first: u32, what: &str) -> Vec<u32> {
        let end = match self.bits {
            FatBits::Fat12 => 0xFF8,
            FatBits::Fat16 => 0xFFF8,
            FatBits::Fat32 => 0x0FFF_FFF8,
        };
        let mut chain = Vec::new();
        let mut cluster = first;
        loop {
            assert!(
                (2..self.clusters + 2).contains(&cluster),
                "fsck: {what}: invalid cluster {cluster}"
            );
            assert!(
                self.used.insert(cluster),
                "fsck: {what}: cluster {cluster} used twice"
            );
            chain.push(cluster);
            cluster = self.fat_entry(cluster);
            if cluster >= end {
                return chain;
            }
        }
    }

    fn read_chain(&self, chain: &[u32]) -> Vec<u8> {
        chain
            .iter()
            .flat_map(|&cluster| {
                let pos = self.data_start + u64::from(cluster - 2) * self.cluster_size;
                self.disk.read_at(pos, self.cluster_size as usize)
            })
            .collect()
    }

    /// Check the entries of a directory, from its content. `cluster` and
    /// `parent` are 0 for the root directory.
    fn dir(&mut self, data: &[u8], cluster: u32, parent: u32, depth: usize) {
        for (i, entry) in data.chunks_exact(32).enumerate() {
            let attributes = entry[11];
            if entry[0] == 0 {
                break;
            }
            // Deleted, long name or volume label
            if entry[0] == 0xE5 || attributes & 0x08 != 0 {
                continue;
            }
            let name = String::from_utf8_lossy(&entry[..11]).into_owned();
            let mut first = u16_at(entry, 26);
            if self.bits == FatBits::Fat32 {
                first |= u16_at(entry, 20) << 16;
            }
            let size = u32_at(entry, 28);
            if depth > 0 && i < 2 {
                let (expected_name, expected) = [(".", cluster), ("..", parent)][i];
                assert_eq!(name.trim_end(), expected_name, "fsck: dot entries");
                assert_eq!(first, expected, "fsck: cluster of {expected_name:?}");
            } else if attributes & 0x10 != 0 {
                assert_eq!(size, 0, "fsck: size of directory {name:?}");
                let chain = self.chain(first, &name);
                let data = self.read_chain(&chain);
                self.dir(&data, first, cluster, depth + 1);
            } else if size == 0 {
                assert_eq!(first, 0, "fsck: cluster of empty file {name:?}");
            } else {
                let chain = self.chain(first, &name);
                assert_eq!(
                    chain.len() as u64,
                    u64::from(size).div_ceil(self.cluster_size),
                    "fsck: clusters of {name:?}, {size} bytes"
                );
            }
        }
    }
}

/// Check the structure of the file system, without fatfs: FAT copies, cluster
/// chains, `.` and `..` entries.
///
/// fatfs allocates the cluster of a new directory before checking its name and
/// doesn't free it on errors: up to `failed_dirs` clusters may be lost.
fn fsck(disk: &SparseDisk, failed_dirs: usize) -> FatBits {
    let boot = disk.read_at(0, 512);
    assert_eq!(u16_at(&boot, 11), SECTOR_SIZE as u32);
    assert_eq!(boot[510..], [0x55, 0xAA]);
    let or = |small: u32, large: u32| if small == 0 { large } else { small };
    let sectors_per_cluster = u32::from(boot[13]);
    let reserved = u16_at(&boot, 14);
    let fats = u32::from(boot[16]);
    let root_sectors = (u16_at(&boot, 17) * 32).div_ceil(SECTOR_SIZE as u32);
    let sectors = or(u16_at(&boot, 19), u32_at(&boot, 32));
    let fat_sectors = or(u16_at(&boot, 22), u32_at(&boot, 36));
    assert!(u64::from(sectors) * SECTOR_SIZE <= disk.len);

    let root_start = reserved + fats * fat_sectors;
    let clusters = (sectors - root_start - root_sectors) / sectors_per_cluster;
    let bits = match clusters {
        0..4085 => FatBits::Fat12,
        4085..65525 => FatBits::Fat16,
        _ => FatBits::Fat32,
    };
    let fat_size = fat_sectors as usize * SECTOR_SIZE as usize;
    let copy = |n: u32| {
        let start = u64::from(reserved + n * fat_sectors) * SECTOR_SIZE;
        disk.read_at(start, fat_size)
    };
    let fat = copy(0);
    for n in 1..fats {
        assert!(copy(n) == fat, "fsck: FAT copies differ");
    }

    let mut fsck = Fsck {
        disk,
        bits,
        fat,
        clusters,
        cluster_size: u64::from(sectors_per_cluster) * SECTOR_SIZE,
        data_start: u64::from(root_start + root_sectors) * SECTOR_SIZE,
        used: HashSet::new(),
    };
    let root = if bits == FatBits::Fat32 {
        let chain = fsck.chain(u32_at(&boot, 44), "root");
        fsck.read_chain(&chain)
    } else {
        disk.read_at(
            u64::from(root_start) * SECTOR_SIZE,
            root_sectors as usize * SECTOR_SIZE as usize,
        )
    };
    fsck.dir(&root, 0, 0, 0);

    let allocated = (2..clusters + 2)
        .filter(|&cluster| fsck.fat_entry(cluster) != 0)
        .count();
    let lost = allocated - fsck.used.len();
    assert!(
        lost <= failed_dirs,
        "fsck: {lost} lost clusters, {failed_dirs} failed directories"
    );
    bits
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [(Size, FatBits); 3] = [
        (Size::Tiny(8000), FatBits::Fat12),
        (Size::Medium(30000), FatBits::Fat16),
        (Size::Large(0), FatBits::Fat32),
    ];

    fn raw(name: &str) -> Name {
        Name::Raw(name.to_owned())
    }

    fn file(parent: u8, name: &str, len: u32) -> Op {
        Op::File {
            parent,
            name: raw(name),
            timestamp: 1_700_000_001,
            content: Content::Pattern {
                seed: 1,
                len,
                write_size: 1000,
            },
            abort: false,
        }
    }

    fn dir(parent: u8, name: &str) -> Op {
        Op::Dir {
            parent,
            name: raw(name),
            timestamp: 0,
        }
    }

    fn count(volume: &Volume, f: impl Fn(&Entry) -> bool) -> usize {
        volume.model.values().filter(|entry| f(entry)).count()
    }

    #[test]
    fn fat_types() {
        for (size, bits) in SIZES {
            let ops = vec![
                dir(0, "dir"),
                dir(1, "sub dir é"),
                file(2, "a long file name.txt", 100_000),
                file(0, "empty", 0),
                Op::Fragment {
                    parent: 1,
                    name: raw("frag"),
                    count: 20,
                    size: 5000,
                    len: 200_000,
                    seed: 3,
                    timestamp: 0,
                },
                Op::Many {
                    parent: 2,
                    prefix: raw("a rather long name "),
                    count: 90,
                    dirs: false,
                    timestamp: i64::MAX,
                },
            ];
            let volume = execute(Input { size, ops }).unwrap();
            let files = count(&volume, |e| matches!(e, Entry::File { .. }));
            assert_eq!(files, 1 + 1 + 10 + 1 + 90);
            assert_eq!(volume.failed_dirs, 0);
            assert_eq!(fsck(&volume.disk, 0), bits);
            check(volume);
        }
    }

    #[test]
    fn same_dir_whatever_the_case() {
        let ops = vec![
            dir(0, "Été"),
            Op::CaseVariant {
                of: 0,
                flips: u64::MAX,
                dir: true,
                timestamp: 0,
                content: Content::Chunks(Vec::new()),
            },
            file(1, "f", 10),
        ];
        let size = Size::Tiny(8000);
        let volume = execute(Input { size, ops }).unwrap();
        assert_eq!(count(&volume, |e| matches!(e, Entry::Dir)), 1);
        fsck(&volume.disk, 0);
        check(volume);
    }

    #[test]
    fn full_volume() {
        let ops = vec![
            file(0, "a", 30_000),
            file(0, "too large", 1 << 20),
            file(0, "b", 10),
        ];
        let size = Size::Tiny(200);
        let volume = execute(Input { size, ops }).unwrap();
        assert!(!volume.model.contains_key("/too large"));
        assert_eq!(count(&volume, |e| matches!(e, Entry::File { .. })), 2);
        fsck(&volume.disk, 0);
        check(volume);
    }

    /// `fsck` notices two files sharing a cluster, though the reader can't.
    #[test]
    #[should_panic(expected = "used twice")]
    fn cross_linked_files() {
        let ops = vec![file(0, "a", 10), file(0, "b", 10)];
        let size = Size::Medium(0);
        let mut disk = execute(Input { size, ops }).unwrap().disk;
        let boot = disk.read_at(0, 512);
        let root = u64::from(u16_at(&boot, 14) + u32::from(boot[16]) * u16_at(&boot, 22)) * 512;
        let entries = disk.read_at(root, 512);
        let entry = |name: &[u8]| {
            entries
                .chunks(32)
                .position(|e| e.starts_with(name))
                .unwrap()
        };
        let (a, b) = (entry(b"A       "), entry(b"B       "));
        disk.seek(SeekFrom::Start(root + b as u64 * 32 + 26))
            .unwrap();
        disk.write_all(&entries[a * 32 + 26..a * 32 + 28]).unwrap();
        fsck(&disk, 0);
    }
}
