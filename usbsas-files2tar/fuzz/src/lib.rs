//! Fuzz target of the session tar: files of a device (names, sizes, timestamps
//! and contents are untrusted) are written with usbsas-files2tar, like usbsas
//! does, then read back with usbsas-tar2files.
//!
//! What was written must be read, and nothing else.

pub mod reader;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    path::{Component, Path},
    rc::Rc,
};
use usbsas_files2tar::{
    ArchiveWriter,
    tarwriter::{TarOutput, TarWriter},
};
use usbsas_proto::common::FileType;
use usbsas_tar2files::reader::TarReader;

const REPORT: &[u8] = b"{\"title\": \"usbsas report\"}";
/// Largest time of a tar header, the writer clamps to it.
const MAX_TIMESTAMP: i64 = 0o777_7777_7777;

/// What was done, to check that the target does something.
#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub written: usize,
    pub refused: usize,
    pub aborted: usize,
}

/// Fuzzer input, followed by an infinity of zeros.
struct Script<'a>(&'a [u8]);

impl Script<'_> {
    fn u8(&mut self) -> u8 {
        self.0.split_off_first().copied().unwrap_or(0)
    }

    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }

    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(std::array::from_fn(|_| self.u8()))
    }

    fn string(&mut self) -> String {
        let len = usize::from(self.u8()).min(self.0.len());
        let bytes = self.0.split_off(..len).unwrap_or_default();
        // Names are converted by file system parsers, and sent as UTF-8
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn path(&mut self, kind: u8) -> String {
        let path = self.string();
        match kind {
            0..=2 => format!("/{path}"),
            // Too long for a tar header
            3 => format!("/{}/{path}", "d".repeat(usize::from(self.u8()))),
            4 => format!("{}{path}", "/dir".repeat(usize::from(self.u8()))),
            // Not something usbsas sends
            _ => path,
        }
    }
}

/// Archive in memory, still available when the writer is dropped.
#[derive(Clone, Default)]
struct Output(Rc<RefCell<Cursor<Vec<u8>>>>);

impl Output {
    fn len(&self) -> usize {
        self.0.borrow().get_ref().len()
    }
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Output {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.borrow_mut().seek(pos)
    }
}

impl TarOutput for Output {
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.0.borrow_mut().get_mut().truncate(len as usize);
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
struct File {
    ftype: FileType,
    timestamp: i64,
    data: Vec<u8>,
}

/// Versions of a file written at the same path, the last one wins.
#[derive(Default)]
struct Expected {
    versions: Vec<File>,
    /// Must be found. Otherwise, it was only written with an unusual path (like
    /// `/a//b`) which may be ignored by the reader.
    required: bool,
}

/// Path in the archive, and whether `path` is the usual one: `/a/b`.
fn normalize(path: &str) -> (String, bool) {
    let normalized = Path::new(path)
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    let usual = !normalized.is_empty() && *path == format!("/{normalized}");
    (normalized, usual)
}

/// Write files, some of them being refused or aborted, then read them back.
pub fn run(data: &[u8]) -> Summary {
    let mut summary = Summary::default();
    let mut script = Script(data);
    let output = Output::default();
    let mut writer = Box::new(TarWriter::new(output.clone()));
    writer.init().unwrap();
    let mut expected: BTreeMap<String, Expected> = BTreeMap::new();

    while !script.0.is_empty() {
        let op = script.u8();
        let path = script.path(op & 0b111);
        let ftype = match op >> 3 & 0b11 {
            0 => FileType::Directory,
            _ => FileType::Regular,
        };
        let abort = op >> 5 == 0b111;
        let timestamp = script.u64() as i64;
        let len = match ftype {
            FileType::Regular => usize::from(script.u16() % 2000),
            _ => 0,
        };
        let data: Vec<u8> = (0..len).map(|i| (i + summary.written) as u8).collect();
        // The size comes from the file system. If it's wrong, the file can't be
        // read and is aborted
        let size = if abort { script.u64() } else { len as u64 };

        let before = output.len();
        if writer.newfile(&path, ftype, size, timestamp).is_err() {
            assert_eq!(output.len(), before, "refused file in the archive");
            summary.refused += 1;
            continue;
        }
        for chunk in data.chunks(700) {
            writer.writefile(chunk).unwrap();
        }
        if abort {
            writer.abortfile().unwrap();
            assert_eq!(output.len(), before, "aborted file in the archive");
            summary.aborted += 1;
            continue;
        }
        writer.endfile(len).unwrap();
        summary.written += 1;

        assert!(
            !Path::new(&path)
                .components()
                .any(|component| component == Component::ParentDir),
            "{path:?} accepted"
        );
        let (normalized, usual) = normalize(&path);
        let expected = expected.entry(normalized).or_default();
        if usual {
            expected.versions.clear();
            expected.required = true;
        }
        expected.versions.push(File {
            ftype,
            timestamp: timestamp.clamp(0, MAX_TIMESTAMP),
            data,
        });
    }

    writer
        .newfile("config.json", FileType::Metadata, REPORT.len() as u64, 0)
        .unwrap();
    writer.writefile(REPORT).unwrap();
    writer.endfile(REPORT.len()).unwrap();
    writer.finish().unwrap();

    let archive = std::mem::take(output.0.borrow_mut().get_mut());
    check_archive(&archive, summary.written);
    check_files(&archive, &expected);
    summary
}

/// The archive, as read by the analyzer or `tar`: only regular files and
/// directories in `data/`, and the report.
fn check_archive(archive: &[u8], written: usize) {
    let mut count = 0;
    let mut reports = 0;
    for entry in tar::Archive::new(archive).entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().into_owned();
        assert!(matches!(
            entry.header().entry_type(),
            tar::EntryType::Regular | tar::EntryType::Directory
        ));
        assert!(
            path.components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "{path:?}"
        );
        if path == Path::new("config.json") {
            let mut data = vec![];
            entry.read_to_end(&mut data).unwrap();
            assert_eq!(data, REPORT);
            reports += 1;
        } else {
            assert!(path.starts_with("data"), "{path:?} not in data/");
            count += 1;
        }
    }
    assert_eq!(reports, 1);
    // And `data/` itself
    assert_eq!(count, written + 1);
}

/// The files, as usbsas reads them to write the destination.
fn check_files(archive: &[u8], expected: &BTreeMap<String, Expected>) {
    let mut reader = TarReader::new(Cursor::new(archive)).unwrap();
    let mut read = |path: &str| {
        let attrs = reader.get_attr(path).ok()?;
        let (ftype, size, timestamp) = (attrs.ftype, attrs.size as usize, attrs.timestamp);
        let data = match ftype {
            FileType::Regular => {
                assert!(reader.read_file(path, 1, size).is_err());
                reader.read_file(path, 0, size).unwrap()
            }
            _ => vec![],
        };
        Some(File {
            ftype,
            timestamp,
            data,
        })
    };

    for (path, expected) in expected.iter().filter(|(path, _)| !path.is_empty()) {
        match read(&format!("/{path}")) {
            Some(file) => assert!(
                expected.versions.contains(&file),
                "{path:?}: another file was read, {file:?}"
            ),
            None => assert!(!expected.required, "{path:?} not found"),
        }
    }

    // Nothing else is listed, but the report
    let dirs = expected
        .keys()
        .filter_map(|path| path.rsplit_once('/').map(|(parent, _)| parent))
        .chain([""]);
    for dir in dirs {
        for file in reader.read_dir(dir) {
            assert!(
                expected.contains_key(&file.path) || file.path == "config.json",
                "{:?} listed",
                file.path
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regular file of 3 bytes.
    const FILE: u8 = 1 << 3;
    const DIR: u8 = 0;
    const ABORT: u8 = 0b111 << 5;

    fn op(op: u8, path: &str) -> Vec<u8> {
        let mut data = vec![op, path.len() as u8];
        data.extend(path.as_bytes());
        // Path prefix
        if matches!(op & 0b111, 3 | 4) {
            data.push(90);
        }
        data.extend(1_600_000_000u64.to_le_bytes());
        if op & FILE != 0 {
            data.extend([3, 0]);
        }
        if op & ABORT == ABORT {
            data.extend(u64::MAX.to_le_bytes());
        }
        data
    }

    fn summary(written: usize, refused: usize, aborted: usize) -> Summary {
        Summary {
            written,
            refused,
            aborted,
        }
    }

    #[test]
    fn empty() {
        assert_eq!(run(&[]), summary(0, 0, 0));
    }

    #[test]
    fn files() {
        let data = [
            op(DIR, "a"),
            op(FILE, "a/b.txt"),
            op(FILE | 3, "long"),
            op(FILE | 4, "longer"),
            op(FILE | ABORT, "c"),
            op(FILE, "../d"),
            op(FILE, "a/b.txt"),
        ]
        .concat();
        assert_eq!(run(&data), summary(5, 1, 1));
    }

    #[test]
    fn normalized_paths() {
        assert_eq!(normalize("/a/b"), ("a/b".into(), true));
        for path in ["a/b", "/a//b", "/a/./b", "/a/b/", "/./a/b"] {
            assert_eq!(normalize(path), ("a/b".into(), false), "{path}");
        }
        assert_eq!(normalize("/"), ("".into(), false));
    }

    /// A file of the device with the name of the report.
    #[test]
    fn file_named_like_the_report() {
        run(&op(FILE, "config.json"));
    }
}
