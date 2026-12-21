//! File systems parsing for usbsas.
//!
//! [`FSRead`] is implemented by the readers of the source file systems (FAT,
//! exFAT, NTFS, ext4, ISO9660), [`FSWrite`] by the writers of the destination
//! file systems (FAT, exFAT, NTFS).

#![forbid(unsafe_code)]

use std::io::{Seek, Write};
use thiserror::Error;
use usbsas_proto::common::{FileInfo, FileType, FsType};

/// ext4 reader
pub mod ext4fs;
pub mod fat;
/// exFAT reader and writer (FatFs)
pub mod ff;
/// ISO9660 reader (with Joliet extensions)
pub mod iso9660;
/// NTFS reader (ntfs crate) and writer (ntfs-3g)
pub mod ntfs;

/// Errors of this crate.
#[derive(Error, Debug)]
pub enum Error {
    #[error("io error: {0}")]
    IO(#[from] std::io::Error),
    #[error("int error: {0}")]
    Tryfromint(#[from] std::num::TryFromIntError),
    #[error("ntfs error: {0}")]
    Ntfs(#[from] ::ntfs::NtfsError),
    #[error("ext4 error: {0}")]
    Ext4(#[from] ext4_view::Ext4Error),
    #[error("iso error: {0}")]
    Iso9660(#[from] hadris_iso::Error),
    #[error("{0}")]
    Error(String),
    #[error("{0}")]
    FSError(String),
    #[error("Bad Request")]
    BadRequest,
    #[error("State error")]
    State,
}
impl From<anyhow::Error> for Error {
    fn from(err: anyhow::Error) -> Error {
        Error::Error(format!("{err}"))
    }
}
pub(crate) type Result<T> = std::result::Result<T, Error>;

/// Error if `offset` is past the end of the file `path` of `size` bytes.
fn check_read_offset(path: &str, offset: u64, size: u64) -> Result<()> {
    if offset > size {
        return Err(Error::FSError(format!(
            "read of '{path}' at offset {offset}, past its end ({size}B)"
        )));
    }
    Ok(())
}

/// Whether `name`, read from a device's file system, can be the name of a
/// directory entry: a single, non empty path component, without NUL. Other
/// names would be taken as paths (`a/b`, `..`) by the readers and by usbsas.
fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

/// Path of the entry `name` of the directory `dir`, or `None` (logged) if
/// `name` isn't valid (see [`is_valid_name`]): the entry is skipped.
fn child_path(dir: &str, name: &str) -> Option<String> {
    if is_valid_name(name) {
        Some(format!("{}/{name}", dir.trim_end_matches('/')))
    } else {
        log::warn!("skipping invalid name in '{dir}': {name:?}");
        None
    }
}

/// How the lookups of a reader compare names.
#[derive(Clone, Copy)]
enum NameMatch {
    Exact,
    /// fatfs and hadris-iso lookups
    IgnoreAsciiCase,
    /// FatFs (exFAT) lookups, with its up-case table
    IgnoreCase,
}

/// Remove (logged) the entries of the listing of `dir` whose path matches
/// another one, compared as the reader's lookups do. A lookup finds only one
/// of them, which would be read in place of the others. Names can match if
/// the reader converted them lossily (a `�` in place of invalid UTF-16 or
/// UTF-8), or if the file system has them twice.
fn drop_ambiguous(dir: &str, entries: &mut Vec<FileInfo>, matching: NameMatch) {
    let key = |path: &str| match matching {
        NameMatch::Exact => path.to_owned(),
        NameMatch::IgnoreAsciiCase => path.to_ascii_uppercase(),
        NameMatch::IgnoreCase => path.to_uppercase(),
    };
    let mut count = std::collections::HashMap::new();
    for entry in entries.iter() {
        *count.entry(key(&entry.path)).or_insert(0usize) += 1;
    }
    entries.retain(|entry| {
        let unique = count[&key(&entry.path)] == 1;
        if !unique {
            log::warn!("skipping ambiguous name in '{dir}': {:?}", entry.path);
        }
        unique
    });
}

/// `Write + Seek`, for the files returned by [`FSWrite::newfile`].
pub trait WriteSeek: Write + Seek {}
impl<T: Write + Seek> WriteSeek for T {}

/// File system reader.
pub trait FSRead<T> {
    /// Mount the file system from `reader`.
    fn new(reader: T, sector_size: u32) -> Result<Self>
    where
        Self: Sized;
    /// Get the type, size (bytes) and timestamp (Unix, seconds) of a file.
    fn get_attr(&mut self, path: &str) -> Result<(FileType, u64, i64)>;
    /// List the entries of a directory.
    fn read_dir(&mut self, path: &str) -> Result<Vec<FileInfo>>;
    /// Read `bytes_to_read` bytes of a file at `offset` into `buf` (which must
    /// be large enough). Returns the number of bytes read, less than asked at
    /// the end of the file (0 at the end). An `offset` past the end of the
    /// file is an error.
    fn read_file(
        &mut self,
        path: &str,
        buf: &mut Vec<u8>,
        offset: u64,
        bytes_to_read: u64,
    ) -> Result<u64>;
    /// Unmount the file system and return the reader.
    fn unmount_fs(self: Box<Self>) -> Result<T>;
}

/// File system writer, creating a new file system.
pub trait FSWrite<T> {
    /// Create a new file system on `fs_file`, `sector_count` sectors of
    /// `sector_size` bytes.
    // fstype as option because some implementor of this trait can handle multiple formats
    // (eg fat/exfat for ff)
    fn mkfs(
        fs_file: T,
        sector_size: u64,
        sector_count: u64,
        fstype: Option<FsType>,
    ) -> Result<Self>
    where
        Self: Sized;
    /// Create a file, its parent directory must exist.
    fn newfile(&mut self, path: &str, timestamp: i64) -> Result<Box<dyn WriteSeek + '_>>;
    /// Create a directory, its parent directory must exist.
    fn newdir(&mut self, path: &str, timestamp: i64) -> Result<()>;
    /// Remove a file (e.g. partially written).
    fn removefile(&mut self, path: &str) -> Result<()>;
    /// Set the modification time of a file.
    // Setting timestamp can be handled by this fn or directly when creating a file or a dir.
    fn settimestamp(&mut self, path: &str, timestamp: i64) -> Result<()>;
    /// Flush and unmount the file system, return the underlying stream.
    fn unmount_fs(self: Box<Self>) -> Result<T>;
}

/// Helpers shared by the unit tests.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for name in ["a", "a.txt", ".hidden", "...", "a b", "é", "a\\b", "a:b"] {
            assert!(is_valid_name(name), "{name:?}");
        }
        for name in ["", ".", "..", "a/b", "/", "../x", "a/", "a\0b"] {
            assert!(!is_valid_name(name), "{name:?}");
        }
        assert_eq!(child_path("", "a").as_deref(), Some("/a"));
        assert_eq!(child_path("/", "a").as_deref(), Some("/a"));
        assert_eq!(child_path("/dir/", "a").as_deref(), Some("/dir/a"));
        assert_eq!(child_path("/dir", "a/b"), None);
        assert_eq!(child_path("/dir", ".."), None);
    }
}

#[cfg(test)]
pub(crate) mod test_utils {
    use std::io::{Cursor, Read};

    /// Uncompress `tests/resources/<name>.gz` (see `gen_images.sh` there).
    pub(crate) fn image(name: &str) -> Cursor<Vec<u8>> {
        let path = format!("{}/tests/resources/{name}.gz", env!("CARGO_MANIFEST_DIR"));
        let file = std::fs::File::open(&path).unwrap_or_else(|err| panic!("{path}: {err}"));
        let mut data = Vec::new();
        flate2::read::GzDecoder::new(file)
            .read_to_end(&mut data)
            .unwrap();
        Cursor::new(data)
    }

    /// UTF-16 bytes of `s`, as stored by FAT and NTFS (little endian) or
    /// Joliet (big endian).
    pub(crate) fn utf16(s: &str, big_endian: bool) -> Vec<u8> {
        s.encode_utf16()
            .flat_map(|c| {
                if big_endian {
                    c.to_be_bytes()
                } else {
                    c.to_le_bytes()
                }
            })
            .collect()
    }

    /// UTF-16 (little endian) bytes of `units`, which can be invalid.
    pub(crate) fn utf16_units(units: &[u16]) -> Vec<u8> {
        units.iter().flat_map(|u| u.to_le_bytes()).collect()
    }

    /// UTF-16 (little endian) of `prefix` then the unit `last`.
    pub(crate) fn utf16_with(prefix: &str, last: u16) -> Vec<u8> {
        let mut units: Vec<u16> = prefix.encode_utf16().collect();
        units.push(last);
        utf16_units(&units)
    }

    /// Replace each `from` by `to` (same length) in `data`, as a device could
    /// have it. Returns the number of replacements.
    pub(crate) fn patch(data: &mut [u8], from: &[u8], to: &[u8]) -> usize {
        assert_eq!(from.len(), to.len());
        let mut count = 0;
        let mut i = 0;
        while i + from.len() <= data.len() {
            if data[i..i + from.len()] == *from {
                data[i..i + from.len()].copy_from_slice(to);
                count += 1;
                i += from.len();
            } else {
                i += 1;
            }
        }
        count
    }

    /// Paths listed by `read_dir`, sorted.
    pub(crate) fn listed<T>(reader: &mut impl crate::FSRead<T>, dir: &str) -> Vec<String> {
        let mut paths: Vec<String> = reader
            .read_dir(dir)
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        paths.sort();
        paths
    }

    /// Content of the file `path`.
    pub(crate) fn content<T>(reader: &mut impl crate::FSRead<T>, path: &str) -> Vec<u8> {
        let size = reader.get_attr(path).unwrap().1;
        let mut buf = vec![0; size as usize];
        let len = reader.read_file(path, &mut buf, 0, size).unwrap();
        buf.truncate(len as usize);
        buf
    }

    /// Content of `/dir/big.bin` in the test images.
    pub(crate) fn big_bin() -> Vec<u8> {
        (0..200 * 1024).map(|i| (i % 251) as u8).collect()
    }
}
