use crate::{Error, Result};
use crate::{FSRead, FSWrite, WriteSeek, check_read_offset};
use ntfs::NtfsReadSeek;
use std::{
    collections::{BTreeMap, HashMap},
    convert::TryFrom,
    io::{Read, Seek, SeekFrom, Write},
};
use usbsas_proto::common::{FileInfo, FileType, FsType};

/// NTFS writer (ntfs-3g). Timestamps are set when files are created.
pub struct NTFS3G<T> {
    volume: ntfs3g::Ntfs3g<T>,
}

impl<T: Read + Write + Seek> FSWrite<T> for NTFS3G<T> {
    fn mkfs(writer: T, sector_size: u64, sector_count: u64, _fstype: Option<FsType>) -> Result<Self>
    where
        Self: Sized,
    {
        Ok(NTFS3G {
            volume: ntfs3g::Ntfs3g::mkntfs(
                writer,
                i64::try_from(sector_size)?,
                i64::try_from(sector_count)?,
            )?,
        })
    }

    fn newfile(&mut self, path: &str, timestamp: i64) -> Result<Box<dyn WriteSeek + '_>> {
        log::trace!("new file {path}");
        let file: Box<dyn WriteSeek> = Box::new(
            self.volume
                .new_file(path, timestamp)
                .map_err(|err| Error::FSError(format!("Couldn't create file {path}: {err}")))?,
        );
        Ok(file)
    }

    fn newdir(&mut self, path: &str, timestamp: i64) -> Result<()> {
        log::trace!("new dir {path}");
        self.volume
            .new_dir(path, timestamp)
            .map_err(|err| Error::FSError(format!("Couldn't create dir {path}: {err}")))
    }

    fn removefile(&mut self, path: &str) -> Result<()> {
        log::trace!("remove file {path}");
        self.volume
            .remove_file(path)
            .map_err(|err| Error::FSError(format!("Couldn't remove file {path}: {err}")))
    }

    fn settimestamp(&mut self, _path: &str, _timestamp: i64) -> Result<()> {
        // Timestamp is set when creating file
        Ok(())
    }

    fn unmount_fs(self: Box<Self>) -> Result<T> {
        log::trace!("unmount fs");
        Ok(self.volume.into_inner()?)
    }
}

// Use ntfs rust crate for reading fs
/// NTFS reader. Timestamps are the creation time of files.
pub struct NTFS<T> {
    reader: T,
    fs: ntfs::Ntfs,
    file_cache: HashMap<String, u64>,
}

fn ntfs_file_from_path<'a, T: Read + Seek>(
    fs: &'a ntfs::Ntfs,
    reader: &mut T,
    path: &str,
    file_cache: &mut HashMap<String, u64>,
) -> Result<ntfs::NtfsFile<'a>> {
    let path = path.trim_end_matches('/');
    if let Some(file_record_number) = file_cache.get(path) {
        return Ok(fs.file(reader, *file_record_number)?);
    }
    let split_path = path.split('/');
    let mut cur_file = fs.root_directory(reader)?;
    let mut absolute_cur_path = String::from("");

    for cur_path in split_path {
        if cur_path.is_empty() {
            // Already opened root dir if path starts with a '/'
            continue;
        }
        let absolute_cur_path_new = format!("{absolute_cur_path}/{cur_path}");
        if let Some(file_record_number) = file_cache.get(&absolute_cur_path_new) {
            // We already walked this parent dir or cached the file
            absolute_cur_path = absolute_cur_path_new;
            cur_file = fs.file(reader, *file_record_number)?;
            continue;
        }
        // Cache current index
        let mut found = None;
        {
            let index = cur_file.directory_index(reader)?;
            let mut index_entries = index.entries();
            while let Some(entry) = index_entries.next(reader) {
                let entry = entry?.to_file(fs, reader)?;
                let Some(name_string) = ntfs_name_from_file(&entry, reader)? else {
                    continue;
                };
                // An invalid name (`a/b`) would be cached as another path
                if !crate::is_valid_name(&name_string) {
                    continue;
                }
                if name_string == cur_path {
                    found = Some(entry.file_record_number());
                }
                file_cache.insert(
                    format!("{absolute_cur_path}/{name_string}"),
                    entry.file_record_number(),
                );
            }
        }
        match found {
            None => return Err(Error::FSError(format!("didn't find file '{path}'"))),
            Some(file_record_number) => {
                // descend into the component we just found
                absolute_cur_path = absolute_cur_path_new;
                cur_file = fs.file(reader, file_record_number)?;
            }
        }
    }

    if let Some(file_record_number) = file_cache.get(path) {
        Ok(fs.file(reader, *file_record_number)?)
    } else {
        Err(Error::FSError(format!("didn't find file '{path}'")))
    }
}

/// Name of `file`, `None` (logged) if it isn't valid UTF-16: a lossy conversion
/// could give it the name of another file.
fn ntfs_name_from_file<T: Read + Seek>(
    file: &ntfs::NtfsFile,
    reader: &mut T,
) -> Result<Option<String>> {
    // Try to get the Posix name (it may not be the first registered) or
    // fallback to whatever there is.
    let name = if let Some(name) = file.name(
        reader,
        Some(ntfs::structured_values::NtfsFileNamespace::Posix),
        None,
    ) {
        name
    } else if let Some(name) = file.name(
        reader,
        Some(ntfs::structured_values::NtfsFileNamespace::Win32),
        None,
    ) {
        name
    } else if let Some(name) = file.name(
        reader,
        Some(ntfs::structured_values::NtfsFileNamespace::Win32AndDos),
        None,
    ) {
        name
    } else if let Some(name) = file.name(reader, None, None) {
        name
    } else {
        return Err(Error::FSError("Didn't find file name".to_string()));
    };

    let name = name?;
    let name = name.name();
    Ok(match name.to_string() {
        Ok(name) => Some(name),
        Err(_) => {
            log::warn!("skipping name that isn't valid UTF-16: {name:?}");
            None
        }
    })
}

fn ntfs_file_size<T: Read + Seek>(ntfs_file: &ntfs::NtfsFile, reader: &mut T) -> Result<u64> {
    if ntfs_file.is_directory() {
        Ok(0)
    } else {
        // Empty string here means we ask for the unnamed $DATA attribute
        let data_item = match ntfs_file.data(reader, "") {
            Some(data_item) => data_item?,
            None => return Err(Error::FSError("No ntfs data stream".into())),
        };
        Ok(data_item.to_attribute()?.value(reader)?.len())
    }
}

impl<T: Read + Seek> FSRead<T> for NTFS<T> {
    fn new(mut reader: T, _sector_size: u32) -> Result<Self> {
        // The ntfs crate panics (unreachable!) instead of returning an error
        // when the boot sector is truncated
        if reader.seek(SeekFrom::End(0))? < 512 {
            return Err(Error::FSError("ntfs: volume too small".into()));
        }
        let fs = ntfs::Ntfs::new(&mut reader)?;
        let mut file_cache = HashMap::new();
        let root_dir = fs.root_directory(&mut reader)?;
        file_cache.insert("".to_owned(), root_dir.file_record_number());
        file_cache.insert("/".to_owned(), root_dir.file_record_number());
        Ok(NTFS {
            reader,
            fs,
            file_cache,
        })
    }

    fn get_attr(&mut self, path: &str) -> Result<(FileType, u64, i64)> {
        log::trace!("get attr: {path}");
        let ntfs_file =
            ntfs_file_from_path(&self.fs, &mut self.reader, path, &mut self.file_cache)?;
        let file_type = if ntfs_file.is_directory() {
            FileType::Directory
        } else {
            FileType::Regular
        };
        let size = ntfs_file_size(&ntfs_file, &mut self.reader)?;
        // Convert ntfs timestamp to unix timestamp (e.g. nano sec to sec and
        // subtract ntfs "epoch" 01.01.1601 00:00:00
        let ts = ntfs_file.info()?.creation_time().nt_timestamp() as i64 / 10000000 - 11644473600;
        Ok((file_type, size, ts))
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<FileInfo>> {
        log::trace!("readdir {path}");
        let ntfs_dir = ntfs_file_from_path(&self.fs, &mut self.reader, path, &mut self.file_cache)?;
        let mut ntfs_entries: BTreeMap<u64, FileInfo> = BTreeMap::new();

        let ntfs_index = ntfs_dir.directory_index(&mut self.reader)?;
        let mut index_entries = ntfs_index.entries();
        while let Some(entry) = index_entries.next(&mut self.reader) {
            let ntfs_file = entry?.to_file(&self.fs, &mut self.reader)?;
            if ntfs_entries.contains_key(&ntfs_file.file_record_number()) {
                continue;
            }

            let Some(name_string) = ntfs_name_from_file(&ntfs_file, &mut self.reader)? else {
                continue;
            };
            // Filter MFT metafiles (https://en.wikipedia.org/wiki/NTFS#Metafiles)
            if ntfs_file.file_record_number() < 27 && name_string.starts_with('$') {
                continue;
            }

            if name_string == "." || name_string == ".." {
                continue;
            }
            let Some(entry_path) = crate::child_path(path, &name_string) else {
                continue;
            };
            // See get_attr() above
            let ts =
                ntfs_file.info()?.creation_time().nt_timestamp() as i64 / 10000000 - 11644473600;
            ntfs_entries.insert(
                ntfs_file.file_record_number(),
                FileInfo {
                    path: entry_path,
                    size: ntfs_file_size(&ntfs_file, &mut self.reader)?,
                    ftype: if ntfs_file.is_directory() {
                        FileType::Directory.into()
                    } else {
                        FileType::Regular.into()
                    },
                    timestamp: ts,
                },
            );
        }

        let mut entries = Vec::from_iter(ntfs_entries.into_values());
        crate::drop_ambiguous(path, &mut entries, crate::NameMatch::Exact);
        Ok(entries)
    }

    fn read_file(
        &mut self,
        path: &str,
        buf: &mut Vec<u8>,
        offset: u64,
        bytes_to_read: u64,
    ) -> Result<u64> {
        let ntfs_file =
            ntfs_file_from_path(&self.fs, &mut self.reader, path, &mut self.file_cache)?;

        let data_item = match ntfs_file.data(&mut self.reader, "") {
            Some(data_item) => data_item?,
            None => {
                return Err(Error::FSError(format!(
                    "No ntfs data stream for file {path}"
                )));
            }
        };
        let mut data_value = data_item.to_attribute()?.value(&mut self.reader)?;
        check_read_offset(path, offset, data_value.len())?;
        data_value.seek(&mut self.reader, SeekFrom::Start(offset))?;

        let len = usize::try_from(bytes_to_read)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let buf = &mut buf[..len];
        // read() while buffer isn't full or EOF is reached.
        // don't use read_exact() because it would ret an error and fuse always asks 4kb
        let mut bytes_read = 0;
        loop {
            match data_value.read(&mut self.reader, &mut buf[bytes_read..]) {
                Ok(size) => {
                    bytes_read += size;
                    if bytes_read == len || size == 0 {
                        return Ok(bytes_read as u64);
                    }
                }
                Err(err) => {
                    log::error!("read error: {err}");
                    return Err(err.into());
                }
            }
        }
    }

    fn unmount_fs(self: Box<Self>) -> Result<T> {
        drop(self.fs);
        Ok(self.reader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const SIZE: u64 = 16 * 1024 * 1024;

    #[test]
    fn roundtrip_ntfs3g_write_ntfs_read() {
        let disk = Cursor::new(vec![0u8; SIZE as usize]);
        let mut writer = Box::new(NTFS3G::mkfs(disk, 512, SIZE / 512, None).unwrap());
        writer.newdir("/dir", 1_700_000_000).unwrap();
        {
            let mut file = writer.newfile("/dir/file.txt", 1_600_000_000).unwrap();
            file.write_all(b"hello ntfs").unwrap();
        }
        // out of range timestamps are clamped, not overflowed
        writer.newfile("/old", i64::MIN).unwrap();
        writer.newfile("/new", i64::MAX).unwrap();
        writer.newfile("/rm", 0).unwrap();
        writer.removefile("/rm").unwrap();
        // Removed in a sub directory, then created again (path cache)
        {
            let mut file = writer.newfile("/dir/again.txt", 0).unwrap();
            file.write_all(b"first").unwrap();
        }
        writer.removefile("/dir/again.txt").unwrap();
        {
            let mut file = writer.newfile("/dir/again.txt", 0).unwrap();
            file.write_all(b"second").unwrap();
        }
        writer.newfile("/dir/gone", 0).unwrap();
        writer.removefile("/dir/gone").unwrap();
        let mut disk = writer.unmount_fs().unwrap();
        disk.set_position(0);

        let mut reader = NTFS::new(disk.clone(), 512).unwrap();
        // nested path looked up before its parent dir was listed
        assert_eq!(reader.get_attr("/dir/file.txt").unwrap().1, 10);
        assert!(reader.get_attr("/dir/nope").is_err());
        assert!(reader.get_attr("/nope/file.txt").is_err());

        let mut reader = NTFS::new(disk, 512).unwrap();
        let mut root: Vec<_> = reader
            .read_dir("/")
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        root.sort();
        assert_eq!(root, ["/dir", "/new", "/old"]);
        let (ftype, size, ts) = reader.get_attr("/dir/file.txt").unwrap();
        assert_eq!((ftype, size, ts), (FileType::Regular, 10, 1_600_000_000));
        assert_eq!(reader.get_attr("/dir").unwrap().2, 1_700_000_000);
        assert_eq!(reader.get_attr("/old").unwrap().2, -11_644_473_600);
        assert!(reader.get_attr("/new").unwrap().2 > 900_000_000_000);
        let mut buf = vec![0; 10];
        assert_eq!(
            reader.read_file("/dir/file.txt", &mut buf, 0, 10).unwrap(),
            10
        );
        assert_eq!(&buf, b"hello ntfs");
        let mut dir: Vec<_> = reader
            .read_dir("/dir")
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        dir.sort();
        assert_eq!(dir, ["/dir/again.txt", "/dir/file.txt"]);
        let mut buf = vec![0; 6];
        reader.read_file("/dir/again.txt", &mut buf, 0, 6).unwrap();
        assert_eq!(&buf, b"second");
        // A buffer larger than asked: nothing more is read
        let mut buf = vec![0; 64];
        assert_eq!(
            reader.read_file("/dir/file.txt", &mut buf, 6, 2).unwrap(),
            2
        );
        assert_eq!(&buf[..2], b"nt");
        assert!(buf[2..].iter().all(|&b| b == 0));
    }

    /// /hello.txt, /dir/big.bin (non resident data), /empty
    fn make_image() -> NTFS<Cursor<Vec<u8>>> {
        let disk = Cursor::new(vec![0u8; SIZE as usize]);
        let mut writer = Box::new(NTFS3G::mkfs(disk, 512, SIZE / 512, None).unwrap());
        writer.newdir("/dir", 1_650_000_000).unwrap();
        {
            let mut file = writer.newfile("/dir/big.bin", 1_650_000_100).unwrap();
            file.write_all(&crate::test_utils::big_bin()).unwrap();
        }
        {
            let mut file = writer.newfile("/hello.txt", 1_700_000_000).unwrap();
            file.write_all(b"hello usbsas\n").unwrap();
        }
        writer.newfile("/empty", 1_600_000_000).unwrap();
        let mut disk = writer.unmount_fs().unwrap();
        disk.set_position(0);
        NTFS::new(disk, 512).unwrap()
    }

    /// `/collideP.txt` and `/collideQ.txt`, renamed by `rename` in the
    /// image. Returns the root listing and the content of `/normal.txt`.
    fn renamed(rename: &[(&[u8], &[u8])]) -> (Vec<String>, Vec<u8>) {
        use crate::test_utils::{content, listed, patch};
        let disk = Cursor::new(vec![0u8; SIZE as usize]);
        let mut writer = Box::new(NTFS3G::mkfs(disk, 512, SIZE / 512, None).unwrap());
        for name in ["/collideP.txt", "/collideQ.txt", "/normal.txt"] {
            writer
                .newfile(name, 0)
                .unwrap()
                .write_all(name.as_bytes())
                .unwrap();
        }
        let mut disk = writer.unmount_fs().unwrap().into_inner();
        for (from, to) in rename {
            // In the file record and in the root directory index
            assert_eq!(patch(&mut disk, from, to), 2);
        }
        let mut reader = NTFS::new(Cursor::new(disk), 512).unwrap();
        let root = listed(&mut reader, "/");
        (root, content(&mut reader, "/normal.txt"))
    }

    /// Names that aren't valid UTF-16 (unpaired surrogates) are skipped, even
    /// alone: a lossy conversion could give them the name of another file.
    #[test]
    fn invalid_utf16_names_skipped() {
        use crate::test_utils::{utf16, utf16_with};
        let (root, normal) =
            renamed(&[(&utf16("collideP", false), &utf16_with("collide", 0xD800))]);
        assert_eq!(root, ["/collideQ.txt", "/normal.txt"]);
        assert_eq!(normal, b"/normal.txt");
    }

    /// Two entries with the same name: a lookup finds only one of them, both
    /// are skipped.
    #[test]
    fn same_names_skipped() {
        use crate::test_utils::utf16;
        let (root, _) = renamed(&[(&utf16("collideQ", false), &utf16("collideP", false))]);
        assert_eq!(root, ["/normal.txt"]);
    }

    /// A device's file name with a `/`: `/evil/name.txt` in the root, next to
    /// the real `/evil/name.txt`. It's skipped, and doesn't hide the real one.
    #[test]
    fn invalid_names_skipped() {
        use crate::test_utils::{content, listed, patch, utf16};
        let disk = Cursor::new(vec![0u8; SIZE as usize]);
        let mut writer = Box::new(NTFS3G::mkfs(disk, 512, SIZE / 512, None).unwrap());
        writer.newdir("/evil", 0).unwrap();
        writer
            .newfile("/evil/name.txt", 0)
            .unwrap()
            .write_all(b"real nested file")
            .unwrap();
        writer
            .newfile("/evilXname.txt", 0)
            .unwrap()
            .write_all(b"WEIRD root file")
            .unwrap();
        writer.newfile("/normal.txt", 0).unwrap();
        let mut disk = writer.unmount_fs().unwrap().into_inner();
        // In the file record and in the root directory index
        assert_eq!(
            patch(
                &mut disk,
                &utf16("evilXname", false),
                &utf16("evil/name", false)
            ),
            2
        );

        // Lookups fill a path cache: try them in different orders
        let reader = || NTFS::new(Cursor::new(disk.clone()), 512).unwrap();
        let mut r = reader();
        assert_eq!(content(&mut r, "/evil/name.txt"), b"real nested file");
        let mut r = reader();
        assert_eq!(listed(&mut r, "/"), ["/evil", "/normal.txt"]);
        assert_eq!(content(&mut r, "/evil/name.txt"), b"real nested file");
        let mut r = reader();
        assert_eq!(listed(&mut r, "/evil"), ["/evil/name.txt"]);
        assert_eq!(listed(&mut r, "/"), ["/evil", "/normal.txt"]);
        assert_eq!(content(&mut r, "/evil/name.txt"), b"real nested file");
    }

    /// Patch `bytes` at `pos` in `disk`, which mustn't overlap the last 2
    /// bytes of a sector: in file and index records, they're the update
    /// sequence number, their content is elsewhere (fixups).
    fn patch_at(disk: &mut [u8], pos: u64, bytes: &[u8]) {
        let pos = usize::try_from(pos).unwrap();
        assert!((pos % 512) + bytes.len() <= 510, "{pos:#x}");
        disk[pos..pos + bytes.len()].copy_from_slice(bytes);
    }

    /// A directory with a subdirectory that is itself: the entry of the
    /// subdirectory in its index references the file record of the directory. The reader lists it, as
    /// deep as asked, and each call returns (walking the tree is bounded by
    /// the caller's max depth).
    #[test]
    fn dir_containing_itself() {
        use crate::test_utils::{content, listed};
        let disk = Cursor::new(vec![0u8; SIZE as usize]);
        let mut writer = Box::new(NTFS3G::mkfs(disk, 512, SIZE / 512, None).unwrap());
        writer.newdir("/loop", 0).unwrap();
        writer.newdir("/loop/self", 0).unwrap();
        writer
            .newfile("/loop/file.txt", 0)
            .unwrap()
            .write_all(b"in the loop")
            .unwrap();
        let mut disk = writer.unmount_fs().unwrap();
        disk.set_position(0);

        let mut reader = NTFS::new(disk, 512).unwrap();
        let mut record = |path| {
            ntfs_file_from_path(&reader.fs, &mut reader.reader, path, &mut reader.file_cache)
                .unwrap()
                .file_record_number()
        };
        let (loop_record, self_record) = (record("/loop"), record("/loop/self"));
        let mut disk = Box::new(reader).unmount_fs().unwrap().into_inner();
        // The entry of "self" in the index of /loop: a file reference (record
        // number on 48 bits, sequence number), lengths, flags, then the key,
        // a $FILE_NAME (its name length at 64, the name at 66)
        let name = crate::test_utils::utf16("self", false);
        let entries: Vec<usize> = (0..disk.len() - 16 - 66 - name.len())
            .step_by(8)
            .filter(|&off| {
                disk[off..off + 6] == self_record.to_le_bytes()[..6]
                    && disk[off + 16 + 64] == 4
                    && disk[off + 16 + 66..off + 16 + 66 + name.len()] == *name
            })
            .collect();
        assert_eq!(entries.len(), 1);
        patch_at(
            &mut disk,
            entries[0] as u64,
            &loop_record.to_le_bytes()[..6],
        );

        let mut reader = NTFS::new(Cursor::new(disk), 512).unwrap();
        assert_eq!(listed(&mut reader, "/"), ["/loop"]);
        // Names are read from the file records: the entry "self" is /loop
        assert_eq!(
            listed(&mut reader, "/loop"),
            ["/loop/file.txt", "/loop/loop"]
        );
        let deep = "/loop".to_owned() + &"/loop".repeat(50);
        assert_eq!(
            listed(&mut reader, &deep),
            [format!("{deep}/file.txt"), format!("{deep}/loop")]
        );
        assert_eq!(reader.get_attr(&deep).unwrap().0, FileType::Directory);
        assert_eq!(
            content(&mut reader, &format!("{deep}/file.txt")),
            b"in the loop"
        );
    }

    /// A directory whose index B-tree loops: an entry of an internal node
    /// has this node as its subnode. Listing it, or looking up a name in it,
    /// fails instead of reading the same node forever.
    #[test]
    fn dir_index_subnode_loop() {
        use ntfs::structured_values::{NtfsIndexAllocation, NtfsIndexRoot};
        use ntfs::{NtfsAttributeType, indexes::NtfsFileNameIndex};
        const FILES: usize = 1500;
        let disk = Cursor::new(vec![0u8; SIZE as usize]);
        let mut writer = Box::new(NTFS3G::mkfs(disk, 512, SIZE / 512, None).unwrap());
        writer.newdir("/cycle", 0).unwrap();
        for i in 0..FILES {
            writer
                .newfile(&format!("/cycle/file_number_{i:04}"), 0)
                .unwrap();
        }
        let mut disk = writer.unmount_fs().unwrap();
        disk.set_position(0);

        // An internal node (index record with subnodes) of the index of
        // /cycle: its VCN, and the position of the subnode VCN of its first
        // entry (the last 8 bytes of the entry)
        let (vcn, subnode, subnode_vcn_pos) = {
            let mut reader = NTFS::new(disk.clone(), 512).unwrap();
            assert_eq!(reader.read_dir("/cycle").unwrap().len(), FILES);
            let r = &mut reader.reader;
            let dir = ntfs_file_from_path(&reader.fs, r, "/cycle", &mut reader.file_cache).unwrap();
            // $INDEX_ROOT comes before $INDEX_ALLOCATION
            let mut record_size = None;
            let mut found = None;
            let mut attributes = dir.attributes();
            while let Some(item) = attributes.next(r) {
                let item = item.unwrap();
                let attribute = item.to_attribute().unwrap();
                match attribute.ty().unwrap() {
                    NtfsAttributeType::IndexRoot => {
                        let root = attribute
                            .resident_structured_value::<NtfsIndexRoot>()
                            .unwrap();
                        record_size = Some(root.index_record_size());
                    }
                    NtfsAttributeType::IndexAllocation => {
                        let allocation = attribute
                            .structured_value::<_, NtfsIndexAllocation>(r)
                            .unwrap();
                        let mut records = allocation.records(record_size.unwrap());
                        while let Some(record) = records.next(r) {
                            let record = record.unwrap();
                            if !record.has_subnodes() {
                                continue;
                            }
                            let mut entries = record.entries::<NtfsFileNameIndex>().unwrap();
                            let entry = entries.next().unwrap().unwrap();
                            let subnode = entry.subnode_vcn().unwrap().unwrap();
                            let pos = entry.position().value().unwrap().get()
                                + u64::from(entry.index_entry_length())
                                - 8;
                            found = Some((record.vcn(), subnode, pos));
                            break;
                        }
                    }
                    _ => (),
                }
            }
            found.expect("no internal node, more files needed")
        };
        let mut disk = disk.into_inner();
        let pos = usize::try_from(subnode_vcn_pos).unwrap();
        assert_eq!(disk[pos..pos + 8], subnode.value().to_le_bytes());
        patch_at(&mut disk, subnode_vcn_pos, &vcn.value().to_le_bytes());

        let mut reader = NTFS::new(Cursor::new(disk), 512).unwrap();
        let err = reader.read_dir("/cycle").unwrap_err().to_string();
        assert!(err.contains("B-tree cycle"), "{err}");
        let err = reader.get_attr("/cycle/nope").unwrap_err().to_string();
        assert!(err.contains("B-tree cycle"), "{err}");
    }

    #[test]
    fn read_big_file_in_chunks() {
        let mut reader = make_image();
        assert_eq!(
            reader.get_attr("/dir/big.bin").unwrap(),
            (FileType::Regular, 200 * 1024, 1_650_000_100)
        );
        let mut content = Vec::new();
        let mut buf = vec![0; 3000];
        loop {
            let n = reader
                .read_file("/dir/big.bin", &mut buf, content.len() as u64, 3000)
                .unwrap();
            if n == 0 {
                break;
            }
            content.extend_from_slice(&buf[..n as usize]);
        }
        assert_eq!(content, crate::test_utils::big_bin());
    }

    #[test]
    fn read_file() {
        let mut reader = make_image();
        let mut buf = vec![0; 64];
        // Less than asked at the end of the file
        assert_eq!(reader.read_file("/hello.txt", &mut buf, 6, 64).unwrap(), 7);
        assert_eq!(&buf[..7], b"usbsas\n");
        // At and past the end of the file
        assert_eq!(reader.read_file("/hello.txt", &mut buf, 13, 64).unwrap(), 0);
        assert!(reader.read_file("/hello.txt", &mut buf, 14, 64).is_err());
        assert!(reader.read_file("/empty", &mut buf, 1, 64).is_err());
        assert_eq!(reader.read_file("/empty", &mut buf, 0, 64).unwrap(), 0);
        // A buffer smaller than asked: bounded by the buffer
        let mut buf = vec![0; 4];
        assert_eq!(reader.read_file("/hello.txt", &mut buf, 0, 13).unwrap(), 4);
        assert_eq!(&buf, b"hell");

        assert!(reader.read_file("/nope", &mut buf, 0, 4).is_err());
        assert!(reader.read_file("/dir", &mut buf, 0, 4).is_err());
    }

    #[test]
    fn get_attr_and_read_dir() {
        let mut reader = make_image();
        assert_eq!(reader.get_attr("/").unwrap().0, FileType::Directory);
        assert_eq!(
            reader.get_attr("/hello.txt").unwrap(),
            (FileType::Regular, 13, 1_700_000_000)
        );
        assert_eq!(
            reader.get_attr("/empty").unwrap(),
            (FileType::Regular, 0, 1_600_000_000)
        );
        // Trailing slash
        assert_eq!(
            reader.get_attr("/dir/").unwrap(),
            (FileType::Directory, 0, 1_650_000_000)
        );
        let mut root: Vec<_> = reader
            .read_dir("")
            .unwrap()
            .into_iter()
            .map(|f| (f.path, f.size))
            .collect();
        root.sort();
        assert_eq!(
            root,
            [
                ("/dir".into(), 0),
                ("/empty".into(), 0),
                ("/hello.txt".into(), 13)
            ]
        );
        assert!(reader.read_dir("/nope").is_err());
        assert!(reader.read_dir("/hello.txt").is_err());
    }

    #[test]
    fn writer_errors() {
        let disk = Cursor::new(vec![0u8; SIZE as usize]);
        let mut writer = NTFS3G::mkfs(disk, 512, SIZE / 512, None).unwrap();
        assert!(writer.newdir("/a/b", 0).is_err());
        assert!(writer.newfile("/a/b", 0).is_err());
        assert!(writer.removefile("/nope").is_err());
        // Volume too small
        let disk = Cursor::new(vec![0u8; 64 * 1024]);
        assert!(NTFS3G::mkfs(disk, 512, 128, None).is_err());
    }

    #[test]
    fn not_ntfs() {
        assert!(NTFS::new(Cursor::new(vec![0u8; 1024 * 1024]), 512).is_err());
        assert!(NTFS::new(Cursor::new(vec![]), 512).is_err());
    }
}
