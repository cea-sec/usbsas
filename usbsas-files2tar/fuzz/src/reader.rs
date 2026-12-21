//! Fuzz target of the archive reader: a tar not written by usbsas (downloaded
//! from a network source) is read with usbsas-tar2files.
//!
//! The files exposed must be the ones the tar crate finds.

use std::{
    collections::BTreeMap,
    io::{Cursor, Read},
    ops::Range,
};
use tar::{Archive, Builder, EntryType, GnuExtSparseHeader, Header};
use usbsas_proto::common::FileType;
use usbsas_tar2files::reader::TarReader;

const BLOCK: usize = 512;
const MAGIC: &[u8] = b"ustar";
const MAGIC_OFFSET: usize = 257;

/// Read an archive, returns the number of files checked or `None` if it is
/// refused.
pub fn run(data: &[u8]) -> Option<usize> {
    let mut reader = TarReader::new(Cursor::new(data)).ok()?;
    let expected = expected_files(data);

    for (path, (ftype, content)) in &expected {
        let attrs = reader
            .get_attr(path)
            .unwrap_or_else(|_| panic!("{path:?} not found"));
        assert_eq!(attrs.ftype, *ftype, "type of {path:?}");
        assert!(attrs.timestamp >= 0, "timestamp of {path:?}");
        let size = attrs.size;
        assert_eq!(size, content.len() as u64, "size of {path:?}");
        if *ftype == FileType::Regular {
            let read = reader.read_file(path, 0, content.len()).unwrap();
            assert!(read == *content, "content of {path:?}");
            // In two parts, then out of the file
            let half = content.len() / 2;
            let read = reader
                .read_file(path, half as u64, content.len() - half)
                .unwrap();
            assert!(read == content[half..], "end of {path:?}");
            assert!(reader.read_file(path, size, 1).is_err());
            assert!(reader.read_file(path, u64::MAX, 1).is_err());
        } else {
            assert!(reader.read_file(path, 0, 0).is_err());
        }
    }

    // Nothing else is listed
    let mut dirs: Vec<&str> = expected.keys().map(|path| parent(path)).collect();
    dirs.extend(expected.keys().map(String::as_str));
    dirs.extend(["", ".", ".."]);
    dirs.sort();
    dirs.dedup();
    let mut listed = 0;
    for dir in dirs {
        for file in reader.read_dir(dir) {
            assert!(expected.contains_key(&file.path), "{:?} listed", file.path);
            assert_eq!(parent(&file.path), dir);
            listed += 1;
        }
    }
    assert_eq!(listed, expected.len());
    Some(expected.len())
}

fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |pos| &path[..pos])
}

/// Files and directories in `data/` (names that aren't UTF-8 are skipped), the
/// last one wins if a path is repeated.
fn expected_files(data: &[u8]) -> BTreeMap<String, (FileType, Vec<u8>)> {
    let mut files = BTreeMap::new();
    for entry in Archive::new(data).entries().unwrap() {
        let mut entry = entry.unwrap();
        let ftype = match entry.header().entry_type() {
            EntryType::Regular => FileType::Regular,
            EntryType::Directory => FileType::Directory,
            _ => continue,
        };
        let Ok(path) = String::from_utf8(entry.path_bytes().into_owned()) else {
            continue;
        };
        let Some(path) = path.strip_prefix("data/") else {
            continue;
        };
        let path = path.trim_end_matches('/');
        if path.split('/').any(|name| matches!(name, "" | "." | "..")) {
            continue;
        }
        let mut content = vec![];
        entry.read_to_end(&mut content).unwrap();
        files.insert(path.to_owned(), (ftype, content));
    }
    files
}

/// A field of one of the headers, chosen with `seed`: most of the bytes of an
/// archive are padding, or unused by the reader.
pub fn header_field(data: &[u8], seed: usize) -> Option<Range<usize>> {
    // Name, size, mtime, type
    const FIELDS: [Range<usize>; 4] = [0..100, 124..136, 136..148, 156..157];
    let headers: Vec<usize> = (0..data.len() / BLOCK)
        .map(|block| block * BLOCK)
        .filter(|pos| data[pos + MAGIC_OFFSET..].starts_with(MAGIC))
        .collect();
    let pos = headers.get((seed / FIELDS.len()).checked_rem(headers.len())?)?;
    let field = &FIELDS[seed % FIELDS.len()];
    Some(pos + field.start..pos + field.end)
}

/// Fix the checksum of the headers, otherwise nearly all the mutated archives
/// are refused at the first one.
pub fn fix_checksums(data: &mut [u8]) {
    for block in data.as_chunks_mut::<BLOCK>().0 {
        if block[MAGIC_OFFSET..].starts_with(MAGIC) {
            let mut header = Header::new_old();
            *header.as_mut_bytes() = *block;
            header.set_cksum();
            *block = *header.as_bytes();
        }
    }
}

fn header(ftype: EntryType, size: usize) -> Header {
    let mut header = Header::new_ustar();
    header.set_entry_type(ftype);
    header.set_size(size as u64);
    header.set_mtime(1_600_000_000);
    header.set_mode(0o644);
    header
}

/// GNU sparse file of `count` blocks of data, each followed by a hole (but the
/// last). Above 4, they are described in an extended header.
fn add_sparse(builder: &mut Builder<Vec<u8>>, path: &str, count: usize) {
    let octal = |value: usize| {
        let mut field = [0; 12];
        field[..11].copy_from_slice(format!("{value:011o}").as_bytes());
        field
    };
    let mut header = Header::new_gnu();
    header.set_path(path).unwrap();
    header.set_entry_type(EntryType::GNUSparse);
    // Without the holes nor the extended header
    header.set_size((count * BLOCK) as u64);
    header.set_mtime(1_600_000_000);
    header.set_mode(0o644);
    let gnu = header.as_gnu_mut().unwrap();
    gnu.realsize = octal((2 * count - 1) * BLOCK);
    let extended = count > gnu.sparse.len();
    gnu.isextended = [extended.into()];
    let mut ext = GnuExtSparseHeader::new();
    let blocks = gnu.sparse.iter_mut().chain(&mut ext.sparse);
    for (i, block) in blocks.take(count).enumerate() {
        block.offset = octal(2 * i * BLOCK);
        block.numbytes = octal(BLOCK);
    }
    header.set_cksum();

    let mut data = vec![];
    if extended {
        data.extend(ext.as_bytes());
    }
    data.extend(vec![1; count * BLOCK]);
    builder.append(&header, &data[..]).unwrap();
}

/// The seeds, with their name.
pub fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    let build = |fill: &dyn Fn(&mut Builder<Vec<u8>>)| {
        let mut builder = Builder::new(vec![]);
        fill(&mut builder);
        builder.into_inner().unwrap()
    };
    let add = |builder: &mut Builder<Vec<u8>>, path: &str, ftype, data: &[u8]| {
        builder
            .append_data(&mut header(ftype, data.len()), path, data)
            .unwrap();
    };
    vec![
        (
            "usbsas",
            build(&|b| {
                add(b, "data/", EntryType::Directory, b"");
                add(b, "data/dir/", EntryType::Directory, b"");
                add(b, "data/dir/a.txt", EntryType::Regular, b"hello");
                add(b, "data/empty", EntryType::Regular, b"");
                add(b, "config.json", EntryType::Regular, b"{}");
            }),
        ),
        (
            "gnu_long_name",
            build(&|b| {
                let path = format!("data/{}", "long/".repeat(60));
                add(b, &(path + "a"), EntryType::Regular, b"long");
            }),
        ),
        (
            "pax",
            build(&|b| {
                b.append_pax_extensions([("path", &b"data/pax"[..]), ("mtime", b"1.5")])
                    .unwrap();
                add(b, "data/ustar", EntryType::Regular, b"pax");
            }),
        ),
        // The size of the extension overrides the one of the header
        (
            "pax_size",
            build(&|b| {
                b.append_pax_extensions([("size", &b"10"[..])]).unwrap();
                add(b, "data/size", EntryType::Regular, b"0123456789");
            }),
        ),
        // Ignored, but parsed by the tar crate
        (
            "gnu_sparse",
            build(&|b| {
                add_sparse(b, "data/sparse", 2);
                add_sparse(b, "data/extended", 5);
                add(b, "data/after", EntryType::Regular, b"after");
            }),
        ),
        (
            "other_types",
            build(&|b| {
                let mut link = header(EntryType::Symlink, 0);
                b.append_link(&mut link, "data/link", "/etc/passwd")
                    .unwrap();
                add(b, "data/fifo", EntryType::Fifo, b"");
                add(b, "data/twice", EntryType::Regular, b"1");
                add(b, "data/twice", EntryType::Regular, b"22");
            }),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_are_read() {
        let files: Vec<_> = seeds()
            .iter()
            .map(|(name, seed)| (*name, run(seed)))
            .collect();
        assert_eq!(
            files,
            [
                ("usbsas", Some(3)),
                ("gnu_long_name", Some(1)),
                ("pax", Some(1)),
                ("pax_size", Some(1)),
                ("gnu_sparse", Some(1)),
                ("other_types", Some(1)),
            ]
        );
    }

    #[test]
    fn checksums() {
        let mut seed = seeds().remove(0).1;
        let valid = seed.clone();
        fix_checksums(&mut seed);
        assert_eq!(run(&seed), run(&valid));
        // First letter of the name of the first entry
        seed[0] = b'x';
        assert_eq!(run(&seed), None);
        fix_checksums(&mut seed);
        assert_eq!(run(&seed), Some(3));
    }

    #[test]
    fn header_fields() {
        // Headers of the extension, then of the file, after its data
        let seeds = seeds();
        let pax = &seeds.iter().find(|seed| seed.0 == "pax_size").unwrap().1;
        assert_eq!(header_field(pax, 0), Some(0..100));
        assert_eq!(header_field(pax, 1), Some(124..136));
        assert_eq!(header_field(pax, 5), Some(1024 + 124..1024 + 136));
        assert_eq!(header_field(pax, 9), header_field(pax, 1));
        assert_eq!(header_field(&[0; 1024], 0), None);
        assert_eq!(header_field(&[], 0), None);
    }

    #[test]
    fn not_an_archive() {
        assert_eq!(run(&[]), Some(0));
        assert_eq!(run(&[1; 600]), None);
    }
}
