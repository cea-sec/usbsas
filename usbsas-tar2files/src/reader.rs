//! Tar archive reader.

use crate::{Error, Result};
use log::debug;
use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom},
};
use tar::Archive;
use usbsas_proto::common::{FileInfo, FileType};
use usbsas_utils::TAR_DATA_DIR;

/// Attributes of a file of the archive.
#[derive(Debug)]
pub struct Attrs {
    pub ftype: FileType,
    pub size: u64,
    pub timestamp: i64,
    /// Offset of the file data in the archive
    offset: u64,
}

/// Files of a tar archive.
pub struct TarReader<R> {
    /// Files of the archive, by path (without `data/` and leading '/')
    metadata: HashMap<String, Attrs>,
    archive: R,
}

impl<R: Read + Seek> TarReader<R> {
    /// Read the tar headers once: files under `data/` (by their path in it).
    pub fn new(tar: R) -> Result<Self> {
        let mut metadata = HashMap::new();
        let mut archive = Archive::new(tar);
        let data_dir = TAR_DATA_DIR.trim_end_matches('/').to_owned() + "/";

        for entry in archive.entries()? {
            let entry = entry?;
            // Paths are sent as UTF-8: a lossy conversion could map different
            // names to the same path
            let Ok(path_name) = String::from_utf8(entry.path_bytes().into_owned()) else {
                debug!(
                    "ignoring '{}': name isn't valid UTF-8",
                    entry.path_bytes().escape_ascii()
                );
                continue;
            };
            let ftype = match entry.header().entry_type() {
                tar::EntryType::Directory => FileType::Directory,
                tar::EntryType::Regular => FileType::Regular,
                _ => {
                    debug!("ignoring '{path_name}': not a file nor a directory");
                    continue;
                }
            };
            let name = if let Some(name) = path_name.strip_prefix(&data_dir) {
                name.trim_end_matches('/')
            } else {
                debug!("ignoring '{path_name}': not in '{data_dir}'");
                continue;
            };
            if name.is_empty() {
                continue;
            }
            if !is_valid_path(name) {
                debug!("ignoring '{path_name}': bad path");
                continue;
            }
            let header = entry.header();
            metadata.insert(
                name.to_owned(),
                Attrs {
                    ftype,
                    // Not the one of the header: a pax extension can override it
                    size: entry.size(),
                    // Above i64::MAX (binary encoding): clamped
                    timestamp: i64::try_from(header.mtime()?).unwrap_or(i64::MAX),
                    offset: entry.raw_file_position(),
                },
            );
        }
        Ok(TarReader {
            metadata,
            archive: archive.into_inner(),
        })
    }

    /// Attributes of a file, any leading or trailing '/' is ignored.
    pub fn get_attr(&self, path: &str) -> Result<&Attrs> {
        let path = path.trim_start_matches('/').trim_end_matches('/');
        self.metadata
            .get(path)
            .ok_or_else(|| Error::Error(format!("didn't find {path} in metadata")))
    }

    /// Read `size` bytes at `file_offset`, they must be in the file.
    pub fn read_file(&mut self, path: &str, file_offset: u64, size: usize) -> Result<Vec<u8>> {
        let entry = self.get_attr(path)?;
        if entry.ftype != FileType::Regular {
            return Err(Error::Error(format!("{path} isn't a regular file")));
        }
        if file_offset
            .checked_add(size as u64)
            .is_none_or(|end| end > entry.size)
        {
            return Err(Error::Error(format!(
                "read of {path} out of the file ({size}B at {file_offset}, size {}B)",
                entry.size
            )));
        }
        let entry_offset = entry.offset;
        let mut data = vec![0u8; size];

        self.archive
            .seek(SeekFrom::Start(entry_offset + file_offset))?;
        self.archive.read_exact(&mut data)?;
        Ok(data)
    }

    /// Entries of the directory `path`, sorted by path (the metadata map
    /// isn't ordered and the pages of a listing must be consistent).
    pub fn read_dir(&self, path: &str) -> Vec<FileInfo> {
        let path = path.trim_matches('/');
        let mut filesinfo = self
            .metadata
            .iter()
            .filter(|(entry, _)| parent_dir(entry) == path)
            .map(|(entry, attrs)| FileInfo {
                path: entry.clone(),
                ftype: attrs.ftype.into(),
                size: attrs.size,
                timestamp: attrs.timestamp,
            })
            .collect::<Vec<FileInfo>>();
        filesinfo.sort_by(|a, b| a.path.cmp(&b.path));
        filesinfo
    }
}

/// Path of an entry (relative to TAR_DATA_DIR, without trailing '/'): only
/// names, no empty, `.` or `..` component.
fn is_valid_path(path: &str) -> bool {
    path.split('/')
        .all(|name| !name.is_empty() && name != "." && name != "..")
}

/// Parent directory of an archive path (without leading or trailing '/'),
/// `""` for the root.
fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

#[cfg(test)]
mod tests {
    use super::{TarReader, is_valid_path, parent_dir};
    use std::{ffi::OsStr, io::Cursor, os::unix::ffi::OsStrExt};

    #[test]
    fn test_parent_dir() {
        assert_eq!(parent_dir("a"), "");
        assert_eq!(parent_dir("a/b"), "a");
        assert_eq!(parent_dir("ab"), "");
        assert_eq!(parent_dir("a/b/c"), "a/b");
    }

    #[test]
    fn valid_paths() {
        for path in ["a", "a/b", "a.txt", "..a", "a..", "...", ".a/b."] {
            assert!(is_valid_path(path), "{path}");
        }
        for path in [
            "", "/", "/a", "a/", "a//b", ".", "..", "./a", "a/.", "a/./b", "../a", "a/..", "a/../b",
        ] {
            assert!(!is_valid_path(path), "{path}");
        }
    }

    #[test]
    fn non_utf8_names() {
        let mut builder = tar::Builder::new(Vec::new());
        let names: [&[u8]; 4] = [b"data/a\xff", b"data/a\xfe", b"data/dir\xff/b", b"data/ok"];
        for name in names {
            let mut header = tar::Header::new_ustar();
            header.set_size(1);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, OsStr::from_bytes(name), &b"x"[..])
                .unwrap();
        }
        let reader = TarReader::new(Cursor::new(builder.into_inner().unwrap())).unwrap();
        let paths: Vec<String> = reader.read_dir("").into_iter().map(|f| f.path).collect();
        assert_eq!(paths, ["ok"]);
        assert!(reader.get_attr("a\u{fffd}").is_err());
        assert!(reader.read_dir("dir\u{fffd}").is_empty());
    }
}
