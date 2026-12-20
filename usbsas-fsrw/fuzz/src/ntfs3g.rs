//! Fuzzing of the NTFS writer (ntfs-3g): create a file system, then directories and files
//! like usbsas-files2fs does, from names, timestamps and contents that come
//! from the source device, i.e. from the attacker. Then check the result with
//! the NTFS reader: every successful operation must be there, and nothing else.
//!
//! Besides single directories and files, operations aim at:
//! - names differing only by case, non-ASCII included (ntfs-3g creates POSIX
//!   names and looks them up case sensitively: they're distinct entries),
//! - many entries in a directory, to split its index B+tree,
//! - fragmented files on a nearly full volume: small files are created and
//!   every other one is removed (as usbsas does on write errors or aborts),
//!   then a large file fills the holes.

use arbitrary::Arbitrary;
use std::collections::BTreeMap;
use std::io::{Cursor, Seek, SeekFrom};
use usbsas_fsrw::{
    FSRead, FSWrite,
    ntfs::{NTFS, NTFS3G},
};
use usbsas_proto::common::FileType;

type Disk = Cursor<Vec<u8>>;

const SECTOR_SIZE: u64 = 512;
/// mkntfs needs a bit more than 1 MiB
const MIN_SECTORS: u64 = 3072;
/// Up to 8 MiB: `Input::size` sectors steps
const SECTORS_STEP: u64 = 52;
const MAX_OPS: usize = 64;
/// Bytes written in all files of an input (more than the largest volume)
const MAX_DATA: usize = 12 << 20;
/// Entries created by an input
const MAX_ENTRIES: usize = 8192;
/// Entries created by an `Op::Many`
const MAX_MANY: u16 = 4096;
/// Size of the writes of the large file of an `Op::Fragment`
pub(crate) const FRAGMENT_WRITE_SIZE: u32 = 64 * 1024;
/// Writes of a file: small writes are only for small files
const MAX_WRITES: usize = 4096;

/// NTFS timestamps range, see `unix_to_ntfs_time()` in ntfs3g
const NTFS_EPOCH_OFFSET: i64 = 11_644_473_600;
const MIN_TIMESTAMP: i64 = -NTFS_EPOCH_OFFSET;
const MAX_TIMESTAMP: i64 = i64::MAX / 10_000_000 - NTFS_EPOCH_OFFSET;

/// Pieces of names for `Name::Pieces`: case pairs whose case mappings are
/// special (length changes, several lower or upper cases, outside the BMP
/// where NTFS's per UTF-16 unit upcase table doesn't apply), decomposed vs
/// precomposed characters, and characters invalid in Win32 names.
const PIECES: &[&str] = &[
    "a", "A", "é", "É", "e\u{301}", "E\u{301}", "ß", "ẞ", "SS", "ı", "I", "i", "İ", "ǅ", "ǆ", "Ǆ",
    "Σ", "σ", "ς", "\u{212A}", "k", "K", "\u{212B}", "å", "Å", "ﬀ", "FF", "\u{2126}", "ω", "Ω",
    "ⅰ", "Ⅰ", "ⓐ", "Ⓐ", "\u{13A0}", "\u{AB70}", "𐐀", "𐐨", "ǰ", ".", " ", "~", ":", "\\", "*", "?",
    "\"", "<", "|", "\u{1}", "\u{7f}", "\u{feff}", "\u{ffff}", "$",
];

/// A fuzz input: the volume size and the operations.
#[derive(Arbitrary, Debug)]
pub struct Input {
    pub size: u8,
    pub ops: Vec<Op>,
}

#[derive(Arbitrary, Debug)]
pub enum Name {
    Raw(String),
    /// Concatenation of `PIECES`
    Pieces(Vec<u8>),
}

impl Name {
    pub(crate) fn build(&self) -> String {
        match self {
            // Source readers never give names with '/' (is_valid_name)
            Name::Raw(name) => name.replace('/', "_"),
            Name::Pieces(pieces) => pieces
                .iter()
                .map(|&piece| PIECES[usize::from(piece) % PIECES.len()])
                .collect(),
        }
    }
}

#[derive(Arbitrary, Debug)]
pub enum Content {
    /// Each chunk is written `repeat + 1` times, in one write
    Chunks(Vec<Chunk>),
    /// `len` bytes of `pattern(seed)`, written `write_size` bytes at a time
    /// (more if that's more than `MAX_WRITES` writes)
    Pattern { seed: u8, len: u32, write_size: u32 },
}

#[derive(Arbitrary, Debug)]
pub struct Chunk {
    pub data: Vec<u8>,
    pub repeat: u8,
}

/// Bytes that depend on their position, so that data written at the wrong
/// place is noticed.
pub(crate) fn pattern(seed: u8, start: usize, len: usize) -> Vec<u8> {
    (start..start + len)
        .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 24) as u8 ^ seed)
        .collect()
}

impl Content {
    /// The writes, at most `budget` bytes in all
    pub(crate) fn writes(&self, mut budget: usize) -> Vec<Vec<u8>> {
        let mut writes = Vec::new();
        match self {
            Content::Chunks(chunks) => {
                for chunk in chunks {
                    let mut data = chunk.data.repeat(usize::from(chunk.repeat) + 1);
                    data.truncate(budget);
                    budget -= data.len();
                    writes.push(data);
                }
            }
            Content::Pattern {
                seed,
                len,
                write_size,
            } => {
                let len = usize::try_from(*len).unwrap().min(budget);
                let write_size = usize::try_from(*write_size)
                    .unwrap()
                    .max(len.div_ceil(MAX_WRITES))
                    .max(1);
                let mut start = 0;
                while start < len {
                    let size = write_size.min(len - start);
                    writes.push(pattern(*seed, start, size));
                    start += size;
                }
            }
        }
        writes
    }
}

#[derive(Arbitrary, Debug)]
pub enum Op {
    /// New directory in the directory `parent` (index in the created ones)
    Dir {
        parent: u8,
        name: Name,
        timestamp: i64,
    },
    /// New file: sequential writes then close, or removal (write error or
    /// `abort`), like usbsas-files2fs
    File {
        parent: u8,
        name: Name,
        timestamp: i64,
        content: Content,
        abort: bool,
    },
    /// New directory or file next to the entry `of` (index in the created
    /// ones), its name with the case of the characters selected by `flips`
    /// (bit `i % 64` for the ith) changed
    CaseVariant {
        of: u16,
        flips: u64,
        dir: bool,
        timestamp: i64,
        content: Content,
    },
    /// `count` empty files or directories `<prefix><n>` in `parent`
    Many {
        parent: u8,
        prefix: Name,
        count: u16,
        dirs: bool,
        timestamp: i64,
    },
    /// `count` files `<name>.<n>` of `size` bytes in `parent`, remove every
    /// other one, then write the file `<name>` of `len` bytes
    Fragment {
        parent: u8,
        name: Name,
        count: u8,
        size: u16,
        len: u32,
        seed: u8,
        timestamp: i64,
    },
    /// Remove the file `file` (index in the created ones)
    Remove { file: u16 },
}

/// What the file system must contain
enum Entry {
    Dir {
        timestamp: i64,
    },
    File {
        timestamp: i64,
        content: Vec<u8>,
    },
    /// An operation failed midway: may or may not exist
    Unknown,
}

pub(crate) fn child(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

/// Pick the `index`th element of `items`, wrapping around
pub(crate) fn pick(items: &[String], index: usize) -> Option<&String> {
    (!items.is_empty()).then(|| &items[index % items.len()])
}

/// `name` with the case of the characters selected by `flips` changed
pub(crate) fn flip_case(name: &str, flips: u64) -> String {
    name.chars()
        .enumerate()
        .flat_map(|(i, c)| {
            let flip = flips >> (i % 64) & 1 == 1;
            let flipped: Vec<char> = if !flip {
                vec![c]
            } else if c.is_lowercase() {
                c.to_uppercase().collect()
            } else {
                c.to_lowercase().collect()
            };
            flipped
        })
        .collect()
}

struct State {
    fs: NTFS3G<Disk>,
    model: BTreeMap<String, Entry>,
    /// Created directories, "/" included
    dirs: Vec<String>,
    /// Created files
    files: Vec<String>,
    /// Created directories and files
    entries: Vec<String>,
    data_budget: usize,
    entries_budget: usize,
}

impl State {
    fn dir(&mut self, path: String, timestamp: i64) {
        if self.entries_budget == 0 {
            return;
        }
        self.entries_budget -= 1;
        match self.fs.newdir(&path, timestamp) {
            // Ok if it already exists (and then unchanged)
            Ok(()) => {
                if !self.model.contains_key(&path) {
                    self.model.insert(
                        path.clone(),
                        Entry::Dir {
                            timestamp: timestamp.clamp(MIN_TIMESTAMP, MAX_TIMESTAMP),
                        },
                    );
                    self.dirs.push(path.clone());
                    self.entries.push(path);
                }
            }
            Err(_) => {
                self.model.entry(path).or_insert(Entry::Unknown);
            }
        }
    }

    /// Write the file `path` like usbsas-files2fs. Returns whether it was
    /// created.
    fn file(&mut self, path: String, timestamp: i64, writes: Vec<Vec<u8>>, abort: bool) -> bool {
        if self.entries_budget == 0 {
            return false;
        }
        self.entries_budget -= 1;
        let mut file = match self.fs.newfile(&path, timestamp) {
            Ok(file) => file,
            Err(_) => {
                self.model.entry(path).or_insert(Entry::Unknown);
                return false;
            }
        };
        assert!(
            !matches!(
                self.model.get(&path),
                Some(Entry::Dir { .. } | Entry::File { .. })
            ),
            "created {path:?} over an existing entry"
        );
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
            return false;
        }
        self.fs.settimestamp(&path, timestamp).unwrap();
        self.model.insert(
            path.clone(),
            Entry::File {
                timestamp: timestamp.clamp(MIN_TIMESTAMP, MAX_TIMESTAMP),
                content,
            },
        );
        self.files.push(path.clone());
        self.entries.push(path);
        true
    }

    fn remove(&mut self, path: String) {
        match self.fs.removefile(&path) {
            Ok(()) => self.model.remove(&path),
            Err(_) => self.model.insert(path, Entry::Unknown),
        };
    }

    fn parent(&self, index: u8) -> &str {
        // never empty: contains "/"
        pick(&self.dirs, usize::from(index)).unwrap()
    }

    fn run(&mut self, op: Op) {
        match op {
            Op::Dir {
                parent,
                name,
                timestamp,
            } => {
                let path = child(self.parent(parent), &name.build());
                self.dir(path, timestamp);
            }
            Op::File {
                parent,
                name,
                timestamp,
                content,
                abort,
            } => {
                let path = child(self.parent(parent), &name.build());
                let writes = content.writes(self.data_budget);
                self.file(path, timestamp, writes, abort);
            }
            Op::CaseVariant {
                of,
                flips,
                dir,
                timestamp,
                content,
            } => {
                let Some(of) = pick(&self.entries, usize::from(of)) else {
                    return;
                };
                // entries are always "<parent>/<name>"
                let (parent, name) = of.rsplit_once('/').unwrap();
                let path = child(parent, &flip_case(name, flips));
                if dir {
                    self.dir(path, timestamp);
                } else {
                    let writes = content.writes(self.data_budget);
                    self.file(path, timestamp, writes, false);
                }
            }
            Op::Many {
                parent,
                prefix,
                count,
                dirs,
                timestamp,
            } => {
                let parent = self.parent(parent).to_owned();
                let prefix = prefix.build();
                for n in 0..count % MAX_MANY {
                    let path = child(&parent, &format!("{prefix}{n}"));
                    if dirs {
                        self.dir(path, timestamp);
                    } else {
                        self.file(path, timestamp, Vec::new(), false);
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
                let parent = self.parent(parent).to_owned();
                let name = name.build();
                let mut created = Vec::new();
                for n in 0..count {
                    let path = child(&parent, &format!("{name}.{n}"));
                    let data = pattern(seed, 0, usize::from(size));
                    if self.file(path.clone(), timestamp, vec![data], false) {
                        created.push(path);
                    }
                }
                for path in created.into_iter().step_by(2) {
                    self.remove(path);
                }
                let writes = Content::Pattern {
                    seed,
                    len,
                    write_size: FRAGMENT_WRITE_SIZE,
                }
                .writes(self.data_budget);
                self.file(child(&parent, &name), timestamp, writes, false);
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
    if let Some((disk, model)) = execute(input) {
        check(disk, &model);
    }
}

/// Create the file system and run the operations of `input`. Returns the
/// volume and what it must contain, or `None` if it couldn't be unmounted
/// (e.g. full): then it isn't checked.
fn execute(input: Input) -> Option<(Vec<u8>, BTreeMap<String, Entry>)> {
    let sectors = MIN_SECTORS + u64::from(input.size) * SECTORS_STEP;
    let disk_len = usize::try_from(sectors * SECTOR_SIZE).unwrap();
    let Ok(fs) = NTFS3G::mkfs(Cursor::new(vec![0; disk_len]), SECTOR_SIZE, sectors, None) else {
        panic!("mkntfs failed for {sectors} sectors");
    };

    let mut state = State {
        fs,
        model: BTreeMap::new(),
        dirs: vec!["/".to_owned()],
        files: Vec::new(),
        entries: Vec::new(),
        data_budget: MAX_DATA,
        entries_budget: MAX_ENTRIES,
    };
    for op in input.ops.into_iter().take(MAX_OPS) {
        state.run(op);
    }

    let disk = Box::new(state.fs).unmount_fs().ok()?.into_inner();
    assert_eq!(disk.len(), disk_len, "written past the end of the volume");
    Some((disk, state.model))
}

/// Read the file system back and compare it with `model`.
fn check(disk: Vec<u8>, model: &BTreeMap<String, Entry>) {
    let mut fs = NTFS::new(Cursor::new(disk), SECTOR_SIZE as u32)
        .expect("couldn't mount the new file system");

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
            found.insert(info.path, ftype);
        }
    }

    // And everything expected must be on the file system
    for (path, entry) in model {
        // The reader hides metafile names ($MFT...) whatever the record
        let hidden = path.rsplit('/').next().unwrap().starts_with('$');
        match entry {
            Entry::Unknown => {}
            _ if hidden && !found.contains_key(path) => {}
            Entry::Dir { timestamp } => {
                assert_eq!(found.get(path), Some(&FileType::Directory), "{path:?}");
                let (_, _, ts) = fs.get_attr(path).expect("get_attr");
                assert_eq!(ts, *timestamp, "{path:?} timestamp");
            }
            Entry::File { timestamp, content } => {
                assert_eq!(found.get(path), Some(&FileType::Regular), "{path:?}");
                let (_, size, ts) = fs.get_attr(path).expect("get_attr");
                assert_eq!(size, content.len() as u64, "{path:?} size");
                assert_eq!(ts, *timestamp, "{path:?} timestamp");
                let mut buf = vec![0; content.len()];
                let len = fs.read_file(path, &mut buf, 0, size).expect("read_file");
                assert_eq!(len, size, "{path:?} short read");
                assert!(buf == *content, "{path:?} content differs");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntfs::attribute_value::NtfsAttributeValue;
    use ntfs::indexes::NtfsFileNameIndex;
    use ntfs::{Ntfs, NtfsAttributeType, NtfsFile};

    fn raw(name: &str) -> Name {
        Name::Raw(name.to_owned())
    }

    fn pieces(pieces: &[&str]) -> Name {
        Name::Pieces(
            pieces
                .iter()
                .map(|piece| PIECES.iter().position(|p| p == piece).unwrap() as u8)
                .collect(),
        )
    }

    fn bytes(data: &[u8]) -> Content {
        Content::Chunks(vec![Chunk {
            data: data.to_vec(),
            repeat: 0,
        }])
    }

    /// Run `ops` on a volume of `size` and check it like the fuzz target.
    fn run_checked(size: u8, ops: Vec<Op>) -> (Vec<u8>, BTreeMap<String, Entry>) {
        let (disk, model) = execute(Input { size, ops }).expect("unmount failed");
        check(disk.clone(), &model);
        (disk, model)
    }

    /// Open the file `name` of the root directory with the ntfs crate and
    /// pass it to `f`.
    fn with_root_file<R>(
        disk: &[u8],
        name: &str,
        f: impl FnOnce(&NtfsFile, &mut Cursor<&[u8]>) -> R,
    ) -> R {
        let mut reader = Cursor::new(disk);
        let mut ntfs = Ntfs::new(&mut reader).unwrap();
        // needed to look names up
        ntfs.read_upcase_table(&mut reader).unwrap();
        let root = ntfs.root_directory(&mut reader).unwrap();
        let file = if name == "/" {
            root
        } else {
            let index = root.directory_index(&mut reader).unwrap();
            let mut finder = index.finder();
            NtfsFileNameIndex::find(&mut finder, &ntfs, &mut reader, name)
                .unwrap()
                .unwrap()
                .to_file(&ntfs, &mut reader)
                .unwrap()
        };
        f(&file, &mut reader)
    }

    #[test]
    fn case_variants() {
        let ops = vec![
            Op::Dir {
                parent: 0,
                name: raw("Été"),
                timestamp: 1,
            },
            // "éTÉ"
            Op::CaseVariant {
                of: 0,
                flips: u64::MAX,
                dir: true,
                timestamp: 2,
                content: bytes(b""),
            },
            // A file in each: dirs are "/", "/Été", "/éTÉ"
            Op::File {
                parent: 1,
                name: raw("f"),
                timestamp: 3,
                content: bytes("in Été".as_bytes()),
                abort: false,
            },
            Op::File {
                parent: 2,
                name: raw("f"),
                timestamp: 4,
                content: bytes("in éTÉ".as_bytes()),
                abort: false,
            },
            // The upper case of ß is SS
            Op::File {
                parent: 0,
                name: raw("straße"),
                timestamp: 5,
                content: bytes(b"lower"),
                abort: false,
            },
            Op::CaseVariant {
                of: 4,
                flips: u64::MAX,
                dir: false,
                timestamp: 6,
                content: bytes(b"upper"),
            },
            // Outside the BMP, and the Kelvin sign whose lower case is k
            Op::File {
                parent: 0,
                name: pieces(&["𐐀", "\u{212A}"]),
                timestamp: 7,
                content: bytes(b"deseret upper, kelvin"),
                abort: false,
            },
            Op::CaseVariant {
                of: 6,
                flips: u64::MAX,
                dir: false,
                timestamp: 8,
                content: bytes(b"deseret lower, k"),
            },
        ];
        let (_, model) = run_checked(0, ops);
        for path in ["/Été", "/éTÉ"] {
            assert!(matches!(model.get(path), Some(Entry::Dir { .. })), "{path}");
        }
        for path in [
            "/Été/f",
            "/éTÉ/f",
            "/straße",
            "/STRASSE",
            "/𐐀\u{212A}",
            "/𐐨k",
        ] {
            assert!(
                matches!(model.get(path), Some(Entry::File { .. })),
                "{path}"
            );
        }
    }

    /// The check notices files written in the wrong one of two directories
    /// differing only by case.
    #[test]
    #[should_panic(expected = "content differs")]
    fn case_variants_mixed_up() {
        let file = |parent, content: &str| Op::File {
            parent,
            name: raw("f"),
            timestamp: 0,
            content: bytes(content.as_bytes()),
            abort: false,
        };
        let ops = vec![
            Op::Dir {
                parent: 0,
                name: raw("Été"),
                timestamp: 0,
            },
            Op::CaseVariant {
                of: 0,
                flips: u64::MAX,
                dir: true,
                timestamp: 0,
                content: bytes(b""),
            },
            file(1, "first!"),
            file(2, "second"),
        ];
        let (disk, mut model) = execute(Input { size: 0, ops }).unwrap();
        let first = model.remove("/Été/f").unwrap();
        let second = model.remove("/éTÉ/f").unwrap();
        model.insert("/Été/f".to_owned(), second);
        model.insert("/éTÉ/f".to_owned(), first);
        check(disk, &model);
    }

    #[test]
    fn many_entries() {
        let ops = vec![Op::Many {
            parent: 0,
            prefix: raw("a_rather_long_name_to_fill_the_index_blocks_faster_"),
            count: 2000,
            dirs: false,
            timestamp: 0,
        }];
        let (disk, model) = run_checked(u8::MAX, ops);
        let files = model
            .values()
            .filter(|entry| matches!(entry, Entry::File { .. }))
            .count();
        assert_eq!(files, 2000);
        // The root's index doesn't fit in its MFT record anymore
        let has_index_allocation = with_root_file(&disk, "/", |root, reader| {
            let mut attributes = root.attributes();
            let mut found = false;
            while let Some(item) = attributes.next(reader) {
                let item = item.unwrap();
                found |= item.to_attribute().unwrap().ty().unwrap()
                    == NtfsAttributeType::IndexAllocation;
            }
            found
        });
        assert!(has_index_allocation);
    }

    #[test]
    fn fragmented_file() {
        let len = 192 * 1024;
        let ops = vec![Op::Fragment {
            parent: 0,
            name: raw("frag"),
            count: 64,
            size: 8192,
            len,
            seed: 7,
            timestamp: 0,
        }];
        let (disk, model) = run_checked(0, ops);
        let Some(Entry::File { content, .. }) = model.get("/frag") else {
            panic!("/frag wasn't written");
        };
        assert_eq!(content.len(), len as usize);
        let data_runs = with_root_file(&disk, "frag", |file, reader| {
            let item = file.data(reader, "").unwrap().unwrap();
            match item.to_attribute().unwrap().value(reader).unwrap() {
                NtfsAttributeValue::NonResident(value) => value.data_runs().count(),
                NtfsAttributeValue::AttributeListNonResident(_) => usize::MAX,
                NtfsAttributeValue::Resident(_) => 0,
            }
        });
        assert!(
            data_runs > 1,
            "/frag isn't fragmented ({data_runs} data run)"
        );
    }

    #[test]
    fn flip_case_changes_length() {
        assert_eq!(flip_case("straße", u64::MAX), "STRASSE");
        assert_eq!(flip_case("abc", 0b010), "aBc");
        assert_eq!(flip_case("İ", 1), "i\u{307}");
    }
}
