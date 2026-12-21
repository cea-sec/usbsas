use crate::{Error, Result};
use crate::{FSRead, FSWrite, WriteSeek};
use std::{
    collections::HashSet,
    convert::TryFrom,
    io::{Read, Seek, Write},
};
use usbsas_proto::common::{FileInfo, FileType, FsType};

/// exFAT reader.
pub struct ExFatFsReader<T> {
    fs: ff::FatFs<T>,
}

impl<T: Read + Seek> FSRead<T> for ExFatFsReader<T> {
    fn new(reader: T, sector_size: u32) -> Result<Self> {
        let fs = ff::FatFs::new(reader, sector_size)?;
        Ok(ExFatFsReader { fs })
    }

    fn get_attr(&mut self, path: &str) -> Result<(FileType, u64, i64)> {
        log::trace!("get attr {path}");
        if path.is_empty() || path == "/" {
            // can't stat root dir
            return Ok((FileType::Directory, 0, 0));
        }
        let file_info = self
            .fs
            .get_attr(path)
            .map_err(|err| Error::FSError(format!("Couldn't get attr for {path}: {err}")))?;
        if file_info.is_dir() {
            Ok((FileType::Directory, file_info.size, file_info.timestamp))
        } else {
            Ok((FileType::Regular, file_info.size, file_info.timestamp))
        }
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<FileInfo>> {
        log::trace!("readdir {path}");
        // A directory whose cluster chain loops returns the same entries again,
        // until ff detects the loop
        let mut names = HashSet::new();
        let mut entries: Vec<FileInfo> = self
            .fs
            .read_dir(path)
            .map_err(|err| Error::FSError(format!("Couldn't read dir {path}: {err}")))?
            .iter()
            .filter(|x| {
                let new = names.insert(x.name.as_str());
                if !new {
                    log::warn!("skipping duplicate name in '{path}': {:?}", x.name);
                }
                new
            })
            .filter_map(|x| {
                Some(FileInfo {
                    path: crate::child_path(path, &x.name)?,
                    size: x.size,
                    timestamp: x.timestamp,
                    ftype: if x.is_dir() {
                        FileType::Directory.into()
                    } else {
                        FileType::Regular.into()
                    },
                })
            })
            .collect();
        // FatFs compares names ignoring case
        crate::drop_ambiguous(path, &mut entries, crate::NameMatch::IgnoreCase);
        Ok(entries)
    }

    fn read_file(
        &mut self,
        path: &str,
        buf: &mut Vec<u8>,
        offset: u64,
        bytes_to_read: u64,
    ) -> Result<u64> {
        log::trace!("read_file {path}");
        self.fs
            .read_file(path, buf, offset, bytes_to_read)
            .map_err(|err| err.into())
    }

    fn unmount_fs(self: Box<Self>) -> Result<T> {
        log::trace!("unmount_fs");
        Ok(self.fs.into_inner()?)
    }
}

/// exFAT writer.
pub struct ExFatFsWriter<T> {
    fs: ff::FatFs<T>,
}

impl<T: Read + Write + Seek> FSWrite<T> for ExFatFsWriter<T> {
    fn mkfs(writer: T, sector_size: u64, sector_count: u64, fstype: Option<FsType>) -> Result<Self>
    where
        Self: Sized,
    {
        let fstype = match fstype {
            Some(FsType::Exfat) => ff::FM_EXFAT as u8,
            _ => return Err(Error::FSError("ff unsupported fstype".into())),
        };
        Ok(ExFatFsWriter {
            fs: ff::FatFs::mkfs(writer, u32::try_from(sector_size)?, sector_count, fstype)?,
        })
    }

    fn newfile(&mut self, path: &str, _timestamp: i64) -> Result<Box<dyn WriteSeek + '_>> {
        log::trace!("new file {path}");
        Ok(Box::new(self.fs.new_file(path).map_err(|err| {
            Error::FSError(format!("Couldn't create file {path}: {err}"))
        })?))
    }

    fn newdir(&mut self, path: &str, timestamp: i64) -> Result<()> {
        log::trace!("new dir: {path}");
        self.fs
            .new_dir(path)
            .map_err(|err| Error::FSError(format!("Couldn't create dir {path}: {err}")))?;
        self.settimestamp(path, timestamp)?;
        Ok(())
    }

    fn removefile(&mut self, path: &str) -> Result<()> {
        log::trace!("rm file {path}");
        self.fs
            .remove_file(path)
            .map_err(|err| Error::FSError(format!("Couldn't rm file {path}: {err}")))?;
        Ok(())
    }

    fn settimestamp(&mut self, path: &str, timestamp: i64) -> Result<()> {
        log::trace!("set timestamp");
        self.fs
            .set_timestamp(path, timestamp)
            .map_err(|err| Error::FSError(format!("Couldn't set timestamp of {path}: {err}")))?;
        Ok(())
    }

    fn unmount_fs(self: Box<Self>) -> Result<T> {
        log::trace!("unmount_fs");
        Ok(self.fs.into_inner()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, io::Cursor, rc::Rc, sync::Mutex};

    // ff has a single global volume: serialize tests
    static LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    const SS: u64 = 512;
    const COUNT: u64 = 16384; // 8 MiB

    fn mkfs() -> ExFatFsWriter<Cursor<Vec<u8>>> {
        let disk = Cursor::new(vec![0; (SS * COUNT) as usize]);
        ExFatFsWriter::mkfs(disk, SS, COUNT, Some(FsType::Exfat)).unwrap()
    }

    /// /dir/, /dir/file.txt, /dir/nested/, /root.txt (FAT timestamps have a
    /// 2 seconds resolution)
    fn make_image() -> Cursor<Vec<u8>> {
        let mut writer = mkfs();
        writer.newdir("/dir", 1_650_000_000).unwrap();
        writer.newdir("/dir/nested", 1_650_000_100).unwrap();
        {
            let mut file = writer.newfile("/dir/file.txt", 0).unwrap();
            file.write_all(b"hello exfat").unwrap();
        }
        writer.settimestamp("/dir/file.txt", 1_700_000_000).unwrap();
        {
            let mut file = writer.newfile("/root.txt", 0).unwrap();
            file.write_all(b"root").unwrap();
        }
        writer.settimestamp("/root.txt", 1_600_000_000).unwrap();
        let mut disk = Box::new(writer).unmount_fs().unwrap();
        disk.set_position(0);
        disk
    }

    fn sorted(mut files: Vec<FileInfo>) -> Vec<(String, FileType, u64, i64)> {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files
            .into_iter()
            .map(|f| (f.path.clone(), f.ftype(), f.size, f.timestamp))
            .collect()
    }

    #[test]
    fn mkfs_rejects_non_exfat() {
        let _l = lock();
        for fstype in [None, Some(FsType::Fat), Some(FsType::Ntfs)] {
            let disk = Cursor::new(vec![0; (SS * COUNT) as usize]);
            assert!(ExFatFsWriter::mkfs(disk, SS, COUNT, fstype).is_err());
        }
        // Too large
        let disk = Cursor::new(vec![0; (SS * COUNT) as usize]);
        assert!(ExFatFsWriter::mkfs(disk, SS, u64::MAX, Some(FsType::Exfat)).is_err());
    }

    #[test]
    fn roundtrip() {
        let _l = lock();
        let mut reader = ExFatFsReader::new(make_image(), SS as u32).unwrap();

        assert_eq!(
            sorted(reader.read_dir("/").unwrap()),
            [
                ("/dir".into(), FileType::Directory, 0, 1_650_000_000),
                ("/root.txt".into(), FileType::Regular, 4, 1_600_000_000),
            ]
        );
        assert_eq!(
            sorted(reader.read_dir("/dir/").unwrap()),
            [
                ("/dir/file.txt".into(), FileType::Regular, 11, 1_700_000_000),
                ("/dir/nested".into(), FileType::Directory, 0, 1_650_000_100),
            ]
        );
        assert!(reader.read_dir("/dir/nested").unwrap().is_empty());

        // Root dir can't be stat'ed by ff
        assert_eq!(reader.get_attr("/").unwrap(), (FileType::Directory, 0, 0));
        assert_eq!(reader.get_attr("").unwrap(), (FileType::Directory, 0, 0));
        assert_eq!(
            reader.get_attr("/dir/file.txt").unwrap(),
            (FileType::Regular, 11, 1_700_000_000)
        );
        assert_eq!(
            reader.get_attr("/dir").unwrap(),
            (FileType::Directory, 0, 1_650_000_000)
        );

        let mut buf = vec![0; 64];
        assert_eq!(
            reader.read_file("/dir/file.txt", &mut buf, 6, 64).unwrap(),
            5
        );
        assert_eq!(&buf[..5], b"exfat");
        // At and past the end of the file
        assert_eq!(
            reader.read_file("/dir/file.txt", &mut buf, 11, 64).unwrap(),
            0
        );
        assert!(reader.read_file("/dir/file.txt", &mut buf, 12, 64).is_err());
        // A buffer larger than asked: nothing more is read
        let mut buf = vec![0; 64];
        assert_eq!(
            reader.read_file("/dir/file.txt", &mut buf, 0, 5).unwrap(),
            5
        );
        assert_eq!(&buf[..5], b"hello");
        assert!(buf[5..].iter().all(|&b| b == 0));

        let back = Box::new(reader).unmount_fs().unwrap();
        assert_eq!(back.get_ref().len(), (SS * COUNT) as usize);
    }

    #[test]
    fn errors() {
        let _l = lock();
        let mut reader = ExFatFsReader::new(make_image(), SS as u32).unwrap();
        let mut buf = vec![0; 64];
        assert!(reader.get_attr("/nope").is_err());
        assert!(reader.read_dir("/nope").is_err());
        assert!(reader.read_dir("/root.txt").is_err());
        assert!(reader.read_file("/nope", &mut buf, 0, 64).is_err());
        assert!(reader.read_file("/dir", &mut buf, 0, 64).is_err());
    }

    #[test]
    fn writer_errors() {
        let _l = lock();
        let mut writer = mkfs();
        // Parent doesn't exist
        assert!(writer.newdir("/a/b", 0).is_err());
        assert!(writer.newfile("/a/b", 0).is_err());
        assert!(writer.removefile("/nope").is_err());
        assert!(writer.settimestamp("/nope", 0).is_err());
        // Creating an existing directory is not an error
        writer.newdir("/a", 0).unwrap();
        writer.newdir("/a", 0).unwrap();
    }

    #[test]
    fn remove_file() {
        let _l = lock();
        let mut writer = mkfs();
        {
            let mut file = writer.newfile("/a.txt", 0).unwrap();
            file.write_all(b"bye").unwrap();
        }
        writer.removefile("/a.txt").unwrap();
        // Created again with the same name
        {
            let mut file = writer.newfile("/a.txt", 0).unwrap();
            file.write_all(b"again").unwrap();
        }
        let mut disk = Box::new(writer).unmount_fs().unwrap();
        disk.set_position(0);

        let mut reader = ExFatFsReader::new(disk, SS as u32).unwrap();
        assert_eq!(reader.read_dir("/").unwrap().len(), 1);
        assert_eq!(reader.get_attr("/a.txt").unwrap().1, 5);
    }

    /// Offset of the directory entry set (file, stream extension, names) of
    /// the directory `name` (at most 15 characters), which must be unique.
    fn entry_set(disk: &[u8], name: &str) -> usize {
        entry_set_of(disk, name, true)
    }

    /// [`entry_set`] of a directory or a file.
    fn entry_set_of(disk: &[u8], name: &str, dir: bool) -> usize {
        let name = crate::test_utils::utf16(name, false);
        let offsets: Vec<usize> = (64..disk.len() - 32)
            .step_by(32)
            .filter(|&off| {
                disk[off] == 0xc1
                    && disk[off + 2..off + 2 + name.len()] == *name
                    && disk[off - 64] == 0x85
                    && (disk[off - 64 + 4] & 0x10 != 0) == dir
            })
            .map(|off| off - 64)
            .collect();
        assert_eq!(offsets.len(), 1);
        offsets[0]
    }

    /// Update the checksum of the entry set at `off`, checked by ff.
    fn update_set_checksum(disk: &mut [u8], off: usize) {
        let len = (usize::from(disk[off + 1]) + 1) * 32;
        let mut sum: u16 = 0;
        for (i, &b) in disk[off..off + len].iter().enumerate() {
            if i != 2 && i != 3 {
                sum = sum.rotate_right(1).wrapping_add(u16::from(b));
            }
        }
        disk[off + 2..off + 4].copy_from_slice(&sum.to_le_bytes());
    }

    /// A name with an unpaired surrogate is skipped, the other entries of
    /// the directory are listed and read.
    #[test]
    fn invalid_utf16_name_skipped() {
        use crate::test_utils::{content, listed, utf16_with};
        let _l = lock();
        let mut writer = mkfs();
        for name in ["/badX", "/good.txt"] {
            writer
                .newfile(name, 0)
                .unwrap()
                .write_all(name.as_bytes())
                .unwrap();
        }
        let mut disk = Box::new(writer).unmount_fs().unwrap().into_inner();
        let set = entry_set_of(&disk, "badX", false);
        // The name entry, after the file and stream extension entries
        let name = set + 64 + 2;
        disk[name..name + 8].copy_from_slice(&utf16_with("bad", 0xD800));
        update_set_checksum(&mut disk, set);

        let mut reader = ExFatFsReader::new(Cursor::new(disk), SS as u32).unwrap();
        assert_eq!(listed(&mut reader, "/"), ["/good.txt"]);
        assert_eq!(content(&mut reader, "/good.txt"), b"/good.txt");
    }

    /// A directory whose cluster chain loops: its first cluster, full of
    /// entries, is followed by itself. Its entries are listed once.
    #[test]
    fn dir_cluster_chain_loop() {
        const FILES: usize = 100;
        let _l = lock();
        let mut writer = mkfs();
        writer.newdir("/CYCLE", 0).unwrap();
        for i in 0..FILES {
            writer
                .newfile(&format!("/CYCLE/file_number_{i:04}.txt"), 0)
                .unwrap();
        }
        let mut disk = Box::new(writer).unmount_fs().unwrap().into_inner();
        let u32_at = |disk: &[u8], off: usize| {
            u32::from_le_bytes(disk[off..off + 4].try_into().unwrap()) as usize
        };
        let sector_size = 1 << disk[108];
        let cluster_size = sector_size << disk[109];
        // Each file takes 4 entries (2 for its name): the first cluster is
        // full, its last entry set ends with it (a set split by the loop would
        // be invalid, its checksum wrong)
        assert!(FILES * 4 * 32 > cluster_size, "{cluster_size}");
        assert_eq!(cluster_size % (4 * 32), 0);
        let fat_offset = u32_at(&disk, 80) * sector_size;
        let set = entry_set(&disk, "CYCLE");
        let stream = set + 32;
        assert_eq!(disk[stream], 0xc0);
        let cluster = u32_at(&disk, stream + 20);
        assert_eq!(u32_at(&disk, stream + 24), 4 * cluster_size);
        // Clear NoFatChain: the FAT gives the next cluster, itself
        disk[stream + 1] &= !2;
        update_set_checksum(&mut disk, set);
        let entry = fat_offset + cluster * 4;
        disk[entry..entry + 4].copy_from_slice(&(cluster as u32).to_le_bytes());

        let mut reader = ExFatFsReader::new(Cursor::new(disk), SS as u32).unwrap();
        // The entries of the first cluster are listed once
        let files: Vec<String> = reader
            .read_dir("/CYCLE")
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        let first_cluster: Vec<String> = (0..cluster_size / (4 * 32))
            .map(|i| format!("/CYCLE/file_number_{i:04}.txt"))
            .collect();
        assert_eq!(files, first_cluster);
        assert!(reader.get_attr("/CYCLE/nope").is_err());
    }

    /// Counts the bytes read from a disk
    struct CountReads(Cursor<Vec<u8>>, Rc<Cell<usize>>);

    impl Read for CountReads {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1.set(self.1.get() + n);
            Ok(n)
        }
    }

    impl Seek for CountReads {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.0.seek(pos)
        }
    }

    /// The root directory has no size: when its cluster chain loops, only the
    /// detection of the loop stops before the maximum size of an exFAT directory
    /// (256 MiB). All its entries are listed once, wherever the loop starts.
    #[test]
    fn root_cluster_chain_loop() {
        const FILES: usize = 200;
        let _l = lock();
        let mut writer = mkfs();
        let mut expected = Vec::new();
        for i in 0..FILES {
            // No entry set split between two clusters, listing would fail if the
            // loop is stopped there: the volume has 3 entries, these files have
            // 3 (3 times) then 4, a cluster 128
            let path = if i < 3 {
                format!("/{i}.txt")
            } else {
                format!("/file_number_{i:04}.txt")
            };
            writer.newfile(&path, 0).unwrap();
            expected.push(path);
        }
        let mut disk = Box::new(writer).unmount_fs().unwrap().into_inner();
        let u32_at = |disk: &[u8], off: usize| {
            u32::from_le_bytes(disk[off..off + 4].try_into().unwrap()) as usize
        };
        let sector_size = 1 << disk[108];
        let cluster_size = sector_size << disk[109];
        let fat = u32_at(&disk, 80) * sector_size;
        let data = u32_at(&disk, 88) * sector_size;
        let mut chain = vec![u32_at(&disk, 96)];
        loop {
            match u32_at(&disk, fat + chain[chain.len() - 1] * 4) {
                0xffff_ffff => break,
                next => chain.push(next),
            }
        }
        assert!(chain.len() > 4, "{chain:?}");
        // Free entries end the directory: mark them as deleted
        let last = chain[chain.len() - 1];
        let start = data + (last - 2) * cluster_size;
        for entry in disk[start..start + cluster_size].chunks_mut(32) {
            if entry[0] == 0 {
                entry[0] = 0x05;
            }
        }

        for &target in &chain {
            let mut disk = disk.clone();
            let entry = fat + last * 4;
            disk[entry..entry + 4].copy_from_slice(&(target as u32).to_le_bytes());
            let count = Rc::new(Cell::new(0));
            let disk = CountReads(Cursor::new(disk), count.clone());
            let mut reader = ExFatFsReader::new(disk, SS as u32).unwrap();
            // Every sector of a cluster is read, and one of the FAT
            let max = 4 * chain.len() * (cluster_size + sector_size);
            count.set(0);
            let files: Vec<String> = reader
                .read_dir("/")
                .unwrap()
                .into_iter()
                .map(|f| f.path)
                .collect();
            assert_eq!(files, expected);
            assert!(count.get() <= max, "{} > {max}", count.get());
            count.set(0);
            assert!(reader.get_attr("/nope").is_err());
            assert!(count.get() <= max, "{} > {max}", count.get());
        }
    }

    #[test]
    fn not_exfat() {
        let _l = lock();
        let disk = Cursor::new(vec![0; (SS * COUNT) as usize]);
        assert!(ExFatFsReader::new(disk, SS as u32).is_err());
    }
}
