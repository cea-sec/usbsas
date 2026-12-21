//! FAT12/16/32 filesystem

use crate::{Error, Result};
use crate::{FSRead, FSWrite, WriteSeek, check_read_offset};
use fscommon::BufStream;
use std::{
    cell::{Cell, RefCell},
    convert::TryFrom,
    io::{self, Read, Seek, SeekFrom, Write},
    rc::Rc,
};
use usbsas_proto::common::{FileInfo, FileType, FsType};

/// 1980-01-01T00:00:00Z, the FAT epoch.
const DOS_EPOCH: i64 = 315_532_800;

fn unix_ts_to_fat_datetime(ts: i64) -> fatfs::DateTime {
    let dt = time::OffsetDateTime::from_unix_timestamp(ts)
        .unwrap_or_else(|_| time::OffsetDateTime::from_unix_timestamp(DOS_EPOCH).unwrap());
    fatfs::DateTime::new(
        fatfs::Date::new(
            dt.year().clamp(1980, 2107) as u16,
            u16::from(u8::from(dt.month())),
            u16::from(dt.day()),
        ),
        fatfs::Time::new(
            u16::from(dt.hour()),
            u16::from(dt.minute()),
            u16::from(dt.second()),
            dt.millisecond(),
        ),
    )
}

fn fat_datetime_to_unix_ts(dt: fatfs::DateTime) -> i64 {
    let date = time::Date::from_calendar_date(
        dt.date.year as i32,
        time::Month::try_from(dt.date.month as u8).unwrap_or(time::Month::January),
        dt.date.day as u8,
    )
    .unwrap_or_else(|_| time::Date::from_calendar_date(1980, time::Month::January, 1).unwrap());
    let time = time::Time::from_hms(dt.time.hour as u8, dt.time.min as u8, dt.time.sec as u8)
        .unwrap_or_else(|_| time::Time::from_hms(0, 0, 0).unwrap());
    time::PrimitiveDateTime::new(date, time)
        .assume_utc()
        .unix_timestamp()
}

thread_local! {
    static NEXT_TIMESTAMP: Cell<i64> = const { Cell::new(DOS_EPOCH) };
}

/// Time provider for Fat filesystem
#[derive(Debug)]
struct FatTimeProvider;

impl fatfs::TimeProvider for FatTimeProvider {
    fn get_current_date(&self) -> fatfs::Date {
        unix_ts_to_fat_datetime(NEXT_TIMESTAMP.with(Cell::get)).date
    }
    fn get_current_date_time(&self) -> fatfs::DateTime {
        unix_ts_to_fat_datetime(NEXT_TIMESTAMP.with(Cell::get))
    }
}

fn with_next_timestamp<R>(timestamp: i64, f: impl FnOnce() -> R) -> R {
    NEXT_TIMESTAMP.with(|c| c.set(timestamp));
    f()
}

fn io_err(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

/// Most bytes read from the device per path component when looking up or
/// listing a directory. A FAT directory has at most 65536 entries (2 MiB),
/// read through a 512 bytes buffer (see [`SharedReadIo`]) with the FAT between
/// its clusters (at most twice as much): `fatfs` doesn't detect cluster chains
/// that loop, a directory whose chain does would be read forever.
const DIR_READ_LIMIT: u64 = 8 * 1024 * 1024;

/// `fatfs::FileSystem<T>` requires `T: Read + Write + Seek` even when only
/// reading, and takes full ownership of `T` without ever giving it back. Both
/// wrappers below route IO through a `Rc<RefCell<Option<T>>>` so the inner
/// reader/writer can be reclaimed on `unmount_fs`, once the filesystem itself
/// has been dropped (same trick as `ext4fs.rs`).
/// The reader also counts down the bytes it may still read in `read_left`,
/// when set, and fails once it's 0 (see [`DIR_READ_LIMIT`]).
///
/// It has its own buffer, the last sector read: `fatfs` reads directory entries
/// field by field and seeks before each read, which empties the buffer of
/// `BufStream`. The sector would be read again for each field.
struct SharedReadIo<T> {
    inner: Rc<RefCell<Option<T>>>,
    read_left: Rc<Cell<Option<u64>>>,
    pos: u64,
    buf: [u8; READ_BUF_SIZE],
    /// Position of `buf`, aligned on its size
    buf_pos: u64,
    /// Valid bytes in `buf`
    buf_len: usize,
}

const READ_BUF_SIZE: usize = 512;

impl<T> SharedReadIo<T> {
    fn new(inner: Rc<RefCell<Option<T>>>, read_left: Rc<Cell<Option<u64>>>) -> Self {
        SharedReadIo {
            inner,
            read_left,
            pos: 0,
            buf: [0; READ_BUF_SIZE],
            buf_pos: 0,
            buf_len: 0,
        }
    }
}

impl<T: Read + Seek> SharedReadIo<T> {
    /// Read from the device at `pos`, until `buf` is full or the end
    fn read_device(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut inner = self.inner.borrow_mut();
        let inner = inner.as_mut().ok_or_else(|| io_err("inner reader gone"))?;
        inner.seek(SeekFrom::Start(pos))?;
        let mut len = 0;
        while len < buf.len() {
            let read_left = self.read_left.get();
            if read_left == Some(0) {
                return Err(io_err("directory too large, or looping"));
            }
            let n = match inner.read(&mut buf[len..]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            if let Some(read_left) = read_left {
                self.read_left.set(Some(read_left.saturating_sub(n as u64)));
            }
            len += n;
        }
        Ok(len)
    }
}

impl<T: Read + Seek> Read for SharedReadIo<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let offset = (self.pos % READ_BUF_SIZE as u64) as usize;
        let len = if offset == 0 && buf.len() >= READ_BUF_SIZE {
            // Whole sectors (content of files) don't need the buffer
            let len = buf.len() - buf.len() % READ_BUF_SIZE;
            self.read_device(self.pos, &mut buf[..len])?
        } else {
            let buf_pos = self.pos - offset as u64;
            if self.buf_len == 0 || self.buf_pos != buf_pos {
                let mut sector = [0; READ_BUF_SIZE];
                self.buf_len = self.read_device(buf_pos, &mut sector)?;
                self.buf = sector;
                self.buf_pos = buf_pos;
            }
            let available = self.buf[..self.buf_len].get(offset..).unwrap_or_default();
            let len = buf.len().min(available.len());
            buf[..len].copy_from_slice(&available[..len]);
            len
        };
        self.pos += len as u64;
        Ok(len)
    }
}

impl<T: Seek> Seek for SharedReadIo<T> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.pos = match pos {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(offset) => self
                .pos
                .checked_add_signed(offset)
                .ok_or(io::ErrorKind::InvalidInput)?,
            SeekFrom::End(_) => self
                .inner
                .borrow_mut()
                .as_mut()
                .ok_or_else(|| io_err("inner reader gone"))?
                .seek(pos)?,
        };
        Ok(self.pos)
    }
}

// FatFs's T needs read + write + seek but write not really needed in our case
impl<T> Write for SharedReadIo<T> {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "read only"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct SharedWriteIo<T>(Rc<RefCell<Option<T>>>);

impl<T: Read> Read for SharedWriteIo<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0
            .borrow_mut()
            .as_mut()
            .ok_or_else(|| io_err("inner writer gone"))?
            .read(buf)
    }
}

impl<T: Write> Write for SharedWriteIo<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .borrow_mut()
            .as_mut()
            .ok_or_else(|| io_err("inner writer gone"))?
            .write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0
            .borrow_mut()
            .as_mut()
            .ok_or_else(|| io_err("inner writer gone"))?
            .flush()
    }
}

impl<T: Seek> Seek for SharedWriteIo<T> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0
            .borrow_mut()
            .as_mut()
            .ok_or_else(|| io_err("inner writer gone"))?
            .seek(pos)
    }
}

type FatIo<IO> = fatfs::StdIoWrapper<IO>;
type FatFs<IO, TP = fatfs::NullTimeProvider> = fatfs::FileSystem<FatIo<IO>, TP>;
type FatDir<'fs, IO> =
    fatfs::Dir<'fs, FatIo<IO>, fatfs::NullTimeProvider, fatfs::LossyOemCpConverter>;
type FatDirEntry<'fs, IO> =
    fatfs::DirEntry<'fs, FatIo<IO>, fatfs::NullTimeProvider, fatfs::LossyOemCpConverter>;

/// Returns the directory at `path`, or the root directory
fn resolve_dir<'fs, T: Read + Write + Seek>(
    fs: &'fs FatFs<T>,
    path: &str,
) -> io::Result<FatDir<'fs, T>> {
    if path.trim_matches('/').is_empty() {
        Ok(fs.root_dir())
    } else {
        Ok(fs.root_dir().open_dir(path)?)
    }
}

/// Finds the `DirEntry` for `name` in `dir`. `fatfs` doesn't expose a "stat a
/// single entry" call, only `open_file`/`open_dir` (which require knowing
/// the entry type upfront), so listing the parent and matching the name is
/// the only way to get a `DirEntry` (and its size/timestamps) for `get_attr`.
fn find_entry<'fs, T: Read + Write + Seek>(
    dir: &FatDir<'fs, T>,
    name: &str,
) -> io::Result<FatDirEntry<'fs, T>> {
    for entry in dir.iter() {
        let entry = entry?;
        if entry.file_name().eq_ignore_ascii_case(name) {
            return Ok(entry);
        }
    }
    Err(io_err("no such file or directory"))
}

fn attr_of<T: Read + Write + Seek>(entry: &FatDirEntry<'_, T>) -> (FileType, u64, i64) {
    let ftype = if entry.is_dir() {
        FileType::Directory
    } else {
        FileType::Regular
    };
    (
        ftype,
        entry.len(),
        fat_datetime_to_unix_ts(entry.modified()),
    )
}

/// FAT12/16/32 reader.
pub struct FatReader<T: Read + Seek> {
    fs: FatFs<SharedReadIo<T>>,
    inner: Rc<RefCell<Option<T>>>,
    read_left: Rc<Cell<Option<u64>>>,
}

impl<T: Read + Seek> FatReader<T> {
    /// Run `f`, a lookup of `path` or a listing of its entries, with the read
    /// limit of `path`'s depth.
    fn with_dir_read_limit<R>(&self, path: &str, f: impl FnOnce() -> R) -> R {
        let depth = path.split('/').filter(|c| !c.is_empty()).count() as u64;
        self.read_left
            .set(Some(DIR_READ_LIMIT.saturating_mul(depth.saturating_add(1))));
        let ret = f();
        self.read_left.set(None);
        ret
    }
}

impl<T: Read + Seek> FSRead<T> for FatReader<T> {
    fn new(mut reader: T, _sector_size: u32) -> Result<Self> {
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|err| Error::FSError(format!("fatfs: couldn't seek to 0: {err}")))?;
        let inner = Rc::new(RefCell::new(Some(reader)));
        let read_left = Rc::new(Cell::new(None));
        let io = SharedReadIo::new(Rc::clone(&inner), Rc::clone(&read_left));
        let fs = fatfs::FileSystem::new(io, fatfs::FsOptions::new())
            .map_err(|err| Error::FSError(format!("fatfs: couldn't mount: {err}")))?;
        Ok(FatReader {
            fs,
            inner,
            read_left,
        })
    }

    fn get_attr(&mut self, path: &str) -> Result<(FileType, u64, i64)> {
        log::trace!("get attr {path}");

        // can't stat root dir
        if path.is_empty() || path == "/" {
            return Ok((FileType::Directory, 0, 0));
        }

        let trimmed = path.trim_matches('/');
        let (parent, name) = match trimmed.rfind('/') {
            Some(idx) => (&trimmed[..idx], &trimmed[idx + 1..]),
            None => ("", trimmed),
        };

        self.with_dir_read_limit(path, || {
            let dir = resolve_dir(&self.fs, parent)?;
            find_entry(&dir, name).map(|entry| attr_of(&entry))
        })
        .map_err(|err| Error::FSError(format!("fatfs: couldn't get attr for {path}: {err}")))
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<FileInfo>> {
        log::trace!("readdir {path}");
        self.with_dir_read_limit(path, || {
            let dir = resolve_dir(&self.fs, path)?;
            let mut files_info = vec![];
            for entry in dir.iter() {
                let entry = entry?;
                let name = entry.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                let Some(entry_path) = crate::child_path(path, &name) else {
                    continue;
                };
                let (ftype, size, timestamp) = attr_of(&entry);
                files_info.push(FileInfo {
                    path: entry_path,
                    size,
                    timestamp,
                    ftype: ftype.into(),
                });
            }
            // Lookups compare names ignoring case (see find_entry())
            crate::drop_ambiguous(path, &mut files_info, crate::NameMatch::IgnoreAsciiCase);
            Ok(files_info)
        })
        .map_err(|err: io::Error| Error::FSError(format!("fatfs: couldn't read dir {path}: {err}")))
    }

    fn read_file(
        &mut self,
        path: &str,
        buf: &mut Vec<u8>,
        offset: u64,
        bytes_to_read: u64,
    ) -> Result<u64> {
        log::trace!("read_file {path}");
        let mut file = self
            .with_dir_read_limit(path, || self.fs.root_dir().open_file(path))
            .map_err(|err| Error::FSError(format!("fatfs: couldn't open {path}: {err}")))?;
        let size = file
            .seek(SeekFrom::End(0))
            .map_err(|err| Error::FSError(format!("fatfs: couldn't seek in {path}: {err}")))?;
        check_read_offset(path, offset, size)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|err| Error::FSError(format!("fatfs: couldn't seek in {path}: {err}")))?;

        let len = usize::try_from(bytes_to_read)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let buf = &mut buf[..len];
        // read() while buffer isn't full or EOF is reached.
        // don't use read_exact() because it would ret an error and fuse always asks 4kb
        let mut bytes_read = 0;
        loop {
            match file.read(&mut buf[bytes_read..]) {
                Ok(size) => {
                    bytes_read += size;
                    if bytes_read == len || size == 0 {
                        return Ok(bytes_read as u64);
                    }
                }
                Err(err) => {
                    log::error!("fatfs: read error: {err}");
                    return Err(Error::FSError(format!(
                        "fatfs: couldn't read {path}: {err}"
                    )));
                }
            }
        }
    }

    fn unmount_fs(self: Box<Self>) -> Result<T> {
        log::trace!("unmount_fs");
        drop(self.fs);
        self.inner
            .borrow_mut()
            .take()
            .ok_or_else(|| Error::FSError("fatfs: couldn't get inner reader".into()))
    }
}

/// FAT writer, the FAT type (12, 16 or 32) is chosen by `fatfs` from the
/// volume size.
pub struct FatWriter<T: Read + Write + Seek> {
    fs: FatFs<BufStream<SharedWriteIo<T>>, FatTimeProvider>,
    inner: Rc<RefCell<Option<T>>>,
}

impl<T: Read + Write + Seek> FSWrite<T> for FatWriter<T> {
    fn mkfs(
        mut writer: T,
        sector_size: u64,
        sector_count: u64,
        fstype: Option<FsType>,
    ) -> Result<Self>
    where
        Self: Sized,
    {
        match fstype {
            Some(FsType::Fat) => (),
            _ => return Err(Error::FSError("fatfs: unsupported fstype".into())),
        }
        let bytes_per_sector = u16::try_from(sector_size)?;
        let total_sectors = u32::try_from(sector_count)?;

        writer
            .seek(SeekFrom::Start(0))
            .map_err(|err| Error::FSError(format!("fatfs: couldn't seek to 0: {err}")))?;
        let inner = Rc::new(RefCell::new(Some(writer)));
        let io = SharedWriteIo(Rc::clone(&inner));
        let mut disk = BufStream::new(io);

        fatfs::format_volume(
            &mut fatfs::StdIoWrapper::new(&mut disk),
            fatfs::FormatVolumeOptions::new()
                .bytes_per_sector(bytes_per_sector)
                .total_sectors(total_sectors),
        )
        .map_err(|err| Error::FSError(format!("fatfs: couldn't format volume: {err}")))?;
        disk.seek(SeekFrom::Start(0))
            .map_err(|err| Error::FSError(format!("fatfs: couldn't seek to 0: {err}")))?;

        let fs =
            fatfs::FileSystem::new(disk, fatfs::FsOptions::new().time_provider(FatTimeProvider))
                .map_err(|err| Error::FSError(format!("fatfs: couldn't mount: {err}")))?;

        Ok(FatWriter { fs, inner })
    }

    fn newfile(&mut self, path: &str, timestamp: i64) -> Result<Box<dyn WriteSeek + '_>> {
        log::trace!("new file {path}");
        // create_file() opens the file if it already exists, names are compared
        // ignoring case
        match self.fs.root_dir().open_file(path) {
            Err(fatfs::Error::NotFound) => {}
            Ok(_) => {
                return Err(Error::FSError(format!(
                    "Couldn't create file {path}: already exists"
                )));
            }
            Err(err) => {
                return Err(Error::FSError(format!(
                    "Couldn't create file {path}: {err}"
                )));
            }
        }
        let file = with_next_timestamp(timestamp, || self.fs.root_dir().create_file(path))
            .map_err(|err| Error::FSError(format!("Couldn't create file {path}: {err}")))?;
        Ok(Box::new(file))
    }

    fn newdir(&mut self, path: &str, timestamp: i64) -> Result<()> {
        log::trace!("new dir: {path}");
        with_next_timestamp(timestamp, || self.fs.root_dir().create_dir(path))
            .map_err(|err| Error::FSError(format!("Couldn't create dir {path}: {err}")))?;
        Ok(())
    }

    fn removefile(&mut self, path: &str) -> Result<()> {
        log::trace!("rm file {path}");
        self.fs
            .root_dir()
            .remove(path)
            .map_err(|err| Error::FSError(format!("Couldn't rm file {path}: {err}")))
    }

    fn settimestamp(&mut self, _path: &str, _timestamp: i64) -> Result<()> {
        // Timestamps are handled by TimeProvider
        Ok(())
    }

    fn unmount_fs(self: Box<Self>) -> Result<T> {
        log::trace!("unmount_fs");
        drop(self.fs);
        self.inner
            .borrow_mut()
            .take()
            .ok_or_else(|| Error::FSError("fatfs: writer is gone".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn mkfs() -> FatWriter<Cursor<Vec<u8>>> {
        let disk = Cursor::new(vec![0u8; 16 * 1024 * 1024]);
        FatWriter::mkfs(disk, 512, 16 * 1024 * 1024 / 512, Some(FsType::Fat)).unwrap()
    }

    /// A device's file name with a `/`: `/evil/name.txt` in the root, next to
    /// the real `/evil/name.txt`. It's skipped, and doesn't hide the real one.
    #[test]
    fn invalid_names_skipped() {
        use crate::test_utils::{content, listed, patch, utf16};
        let mut writer = mkfs();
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
        let mut disk = Box::new(writer).unmount_fs().unwrap().into_inner();
        // The first part of the long file name entry
        assert_eq!(
            patch(&mut disk, &utf16("evilX", false), &utf16("evil/", false)),
            1
        );

        let mut reader = FatReader::new(Cursor::new(disk), 512).unwrap();
        assert_eq!(listed(&mut reader, "/"), ["/evil", "/normal.txt"]);
        assert_eq!(listed(&mut reader, "/evil"), ["/evil/name.txt"]);
        assert_eq!(content(&mut reader, "/evil/name.txt"), b"real nested file");
    }

    /// `/Paaaa_long_name.txt` and `/Qaaaa_long_name.txt` (long file names),
    /// whose first 5 characters (contiguous in the entry) are renamed to `p`
    /// and `q`. Returns the root listing and the content of `/normal.txt`.
    fn renamed(p: &[u8], q: &[u8]) -> (Vec<String>, Vec<u8>) {
        use crate::test_utils::{content, listed, patch, utf16};
        let mut writer = mkfs();
        for name in [
            "/Paaaa_long_name.txt",
            "/Qaaaa_long_name.txt",
            "/normal.txt",
        ] {
            writer
                .newfile(name, 0)
                .unwrap()
                .write_all(name.as_bytes())
                .unwrap();
        }
        let mut disk = Box::new(writer).unmount_fs().unwrap().into_inner();
        assert_eq!(patch(&mut disk, &utf16("Paaaa", false), p), 1);
        assert_eq!(patch(&mut disk, &utf16("Qaaaa", false), q), 1);
        let mut reader = FatReader::new(Cursor::new(disk), 512).unwrap();
        let root = listed(&mut reader, "/");
        (root, content(&mut reader, "/normal.txt"))
    }

    /// Long file names that aren't valid UTF-16 (unpaired surrogates): fatfs
    /// converts both to `Z\u{fffd}aaa_long_name.txt`, they are skipped.
    #[test]
    fn lossy_names_skipped() {
        use crate::test_utils::utf16_units;
        let z = u16::from(b'Z');
        let a = u16::from(b'a');
        let (root, normal) = renamed(
            &utf16_units(&[z, 0xD800, a, a, a]),
            &utf16_units(&[z, 0xDC00, a, a, a]),
        );
        assert_eq!(root, ["/normal.txt"]);
        assert_eq!(normal, b"/normal.txt");
    }

    /// Names that differ only by case: lookups ignore it, both are skipped.
    #[test]
    fn case_insensitive_duplicates_skipped() {
        use crate::test_utils::utf16;
        let (root, _) = renamed(&utf16("Xaaaa", false), &utf16("xAAAA", false));
        assert_eq!(root, ["/normal.txt"]);
        // Different names are kept
        let (root, _) = renamed(&utf16("Xaaaa", false), &utf16("Yaaaa", false));
        assert_eq!(
            root,
            [
                "/Xaaaa_long_name.txt",
                "/Yaaaa_long_name.txt",
                "/normal.txt"
            ]
        );
    }

    /// Layout of a FAT12/16 image (the 16 MiB test images are FAT16), from
    /// its boot sector: (bytes per cluster, offset of the first FAT, size of a
    /// FAT, number of FATs).
    fn layout(disk: &[u8]) -> (usize, usize, usize, usize) {
        let u16_at = |off: usize| usize::from(u16::from_le_bytes([disk[off], disk[off + 1]]));
        let bytes_per_sector = u16_at(11);
        let cluster_size = bytes_per_sector * usize::from(disk[13]);
        let fat_offset = u16_at(14) * bytes_per_sector;
        let fat_count = usize::from(disk[16]);
        let fat_size = u16_at(22) * bytes_per_sector;
        assert_ne!(fat_size, 0, "FAT32 isn't handled");
        (cluster_size, fat_offset, fat_size, fat_count)
    }

    /// Offset of the short name entry of the directory `sfn` (11 bytes, space
    /// padded), which must be unique in `disk`.
    fn dir_entry(disk: &[u8], sfn: &[u8; 11]) -> usize {
        let offsets: Vec<usize> = (0..disk.len() - 32)
            .step_by(32)
            .filter(|&off| disk[off..off + 11] == *sfn && disk[off + 11] & 0x10 != 0)
            .collect();
        assert_eq!(offsets.len(), 1, "{:?}", String::from_utf8_lossy(sfn));
        offsets[0]
    }

    /// First cluster of the directory entry at `off` (FAT12/16).
    fn first_cluster(disk: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([disk[off + 26], disk[off + 27]])
    }

    /// A directory with a subdirectory that is itself: its entry points to
    /// the cluster of its parent. The reader lists it, but fails to open it:
    /// the tree would be infinite.
    #[test]
    fn dir_containing_itself() {
        use crate::test_utils::{content, listed};
        let mut writer = mkfs();
        writer.newdir("/LOOP", 0).unwrap();
        writer.newdir("/LOOP/SELF", 0).unwrap();
        writer
            .newfile("/LOOP/FILE.TXT", 0)
            .unwrap()
            .write_all(b"in the loop")
            .unwrap();
        let mut disk = Box::new(writer).unmount_fs().unwrap().into_inner();
        let loop_cluster = first_cluster(&disk, dir_entry(&disk, b"LOOP       "));
        let self_entry = dir_entry(&disk, b"SELF       ");
        disk[self_entry + 26..self_entry + 28].copy_from_slice(&loop_cluster.to_le_bytes());

        let mut reader = FatReader::new(Cursor::new(disk), 512).unwrap();
        assert_eq!(listed(&mut reader, "/"), ["/LOOP"]);
        assert_eq!(
            listed(&mut reader, "/LOOP"),
            ["/LOOP/FILE.TXT", "/LOOP/SELF"]
        );
        assert_eq!(
            reader.get_attr("/LOOP/SELF").unwrap().0,
            FileType::Directory
        );
        assert!(reader.read_dir("/LOOP/SELF").is_err());
        assert!(reader.get_attr("/LOOP/SELF/FILE.TXT").is_err());
        let mut buf = vec![0; 16];
        assert!(
            reader
                .read_file("/LOOP/SELF/FILE.TXT", &mut buf, 0, 16)
                .is_err()
        );
        // The rest is still readable
        assert_eq!(content(&mut reader, "/LOOP/FILE.TXT"), b"in the loop");
    }

    /// A directory whose cluster chain loops: its first cluster, full of
    /// entries (no end of directory marker), is followed by itself. Listing
    /// it, or looking up a name in it, fails instead of reading the same
    /// entries forever.
    #[test]
    fn dir_cluster_chain_loop() {
        const FILES: usize = 100;
        let mut writer = mkfs();
        writer.newdir("/CYCLE", 0).unwrap();
        // More 8.3 entries than a cluster holds: the first one is full
        for i in 0..FILES {
            writer.newfile(&format!("/CYCLE/F{i:04}.TXT"), 0).unwrap();
        }
        let mut disk = Box::new(writer).unmount_fs().unwrap().into_inner();
        let (cluster_size, fat_offset, fat_size, fat_count) = layout(&disk);
        assert!(FILES * 32 > cluster_size);
        let cluster = first_cluster(&disk, dir_entry(&disk, b"CYCLE      "));
        for fat in 0..fat_count {
            let entry = fat_offset + fat * fat_size + usize::from(cluster) * 2;
            disk[entry..entry + 2].copy_from_slice(&cluster.to_le_bytes());
        }

        let mut reader = FatReader::new(Cursor::new(disk), 512).unwrap();
        let err = reader.read_dir("/CYCLE").unwrap_err().to_string();
        assert!(err.contains("looping"), "{err}");
        assert!(reader.get_attr("/CYCLE/NOPE").is_err());
    }

    /// FAT names are case insensitive: creating a file whose name is already
    /// used, whatever the case, must fail and leave the existing one as is.
    #[test]
    fn newfile_existing_name() {
        use crate::test_utils::{content, listed};
        let mut writer = mkfs();
        for (path, data) in [("/a.txt", &b"first"[..]), ("/Empty é", b"")] {
            let mut file = writer.newfile(path, 0).unwrap();
            file.write_all(data).unwrap();
        }
        writer.newdir("/dir", 0).unwrap();
        for path in ["/a.txt", "/A.TXT", "/EMPTY É", "/dir", "/DIR"] {
            assert!(writer.newfile(path, 0).is_err(), "{path}");
        }
        // The name can be used again once the file is removed
        writer.newfile("/b.txt", 0).unwrap();
        writer.removefile("/b.txt").unwrap();
        writer.newfile("/B.txt", 0).unwrap();

        let disk = Box::new(writer).unmount_fs().unwrap();
        let mut reader = FatReader::new(disk, 512).unwrap();
        assert_eq!(
            listed(&mut reader, "/"),
            ["/B.txt", "/Empty é", "/a.txt", "/dir"]
        );
        assert_eq!(content(&mut reader, "/a.txt"), b"first");
    }

    /// Counts the bytes read from the device
    struct CountReads {
        inner: Cursor<Vec<u8>>,
        count: Rc<Cell<u64>>,
    }

    impl Read for CountReads {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let len = self.inner.read(buf)?;
            self.count.set(self.count.get() + len as u64);
            Ok(len)
        }
    }

    impl Seek for CountReads {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    /// The largest directory allowed by FAT, 65536 entries, is under the read
    /// limit: reading it isn't much more than its size.
    #[test]
    fn largest_dir() {
        const ENTRIES: usize = 65536;
        let mut writer = mkfs();
        // Written as a file, creating that many files is slow
        let mut entries = Vec::with_capacity(ENTRIES * 32);
        for i in 0..ENTRIES {
            let mut entry = [0; 32];
            entry[..11].copy_from_slice(format!("F{i:07}TXT").as_bytes());
            entries.extend_from_slice(&entry);
        }
        writer
            .newfile("/BIG", 0)
            .unwrap()
            .write_all(&entries)
            .unwrap();
        let mut disk = Box::new(writer).unmount_fs().unwrap().into_inner();
        let entry = (0..disk.len())
            .step_by(32)
            .find(|&off| disk[off..].starts_with(b"BIG        "))
            .unwrap();
        disk[entry + 11] = 0x10;
        disk[entry + 28..entry + 32].fill(0);

        let count = Rc::new(Cell::new(0));
        let inner = Cursor::new(disk);
        let mut reader = FatReader::new(
            CountReads {
                inner,
                count: Rc::clone(&count),
            },
            512,
        )
        .unwrap();
        count.set(0);
        assert_eq!(reader.read_dir("/BIG").unwrap().len(), ENTRIES);
        let max = 2 * entries.len() as u64 + 64 * 1024;
        assert!(count.get() <= max, "{} bytes read", count.get());
        assert_eq!(
            reader.get_attr("/BIG/F0065535.TXT").unwrap().0,
            FileType::Regular
        );
    }

    #[test]
    fn mkfs_rejects_non_fat() {
        let disk = Cursor::new(vec![0u8; 16 * 1024 * 1024]);
        assert!(
            FatWriter::mkfs(
                disk.clone(),
                512,
                16 * 1024 * 1024 / 512,
                Some(FsType::Exfat)
            )
            .is_err()
        );
        assert!(FatWriter::mkfs(disk, 512, 16 * 1024 * 1024 / 512, None).is_err());
    }

    #[test]
    fn roundtrip_read_write() {
        let mut writer = mkfs();
        writer.newdir("/quiche", 1_600_000_000).unwrap();
        {
            let mut f = writer.newfile("/quiche/tset.txt", 1_650_000_000).unwrap();
            f.write_all(b"This isn't gonna end well").unwrap();
        }
        {
            let mut f = writer.newfile("/usbsas.txt", 1_700_000_000).unwrap();
            f.write_all(b"random characters").unwrap();
        }
        writer
            .settimestamp("/quiche/tset.txt", 1_650_000_000)
            .unwrap();
        let disk = Box::new(writer).unmount_fs().unwrap();

        let mut reader = FatReader::new(disk, 512).unwrap();

        let root = reader.read_dir("/").unwrap();
        assert_eq!(root.len(), 2);

        let (ftype, size, ts) = reader.get_attr("/quiche/tset.txt").unwrap();
        assert_eq!(ftype, FileType::Regular);
        assert_eq!(size, 25);
        assert_eq!(ts, 1_650_000_000);

        let (ftype, _, _) = reader.get_attr("/quiche").unwrap();
        assert_eq!(ftype, FileType::Directory);

        let mut buf = vec![0u8; 64];
        let n = reader
            .read_file("/quiche/tset.txt", &mut buf, 0, 25)
            .unwrap();
        assert_eq!(&buf[..n as usize], b"This isn't gonna end well");

        // A buffer larger than asked: nothing more is read
        let mut buf = vec![0u8; 64];
        let n = reader
            .read_file("/quiche/tset.txt", &mut buf, 5, 4)
            .unwrap();
        assert_eq!(n, 4);
        assert_eq!(&buf[..4], b"isn'");
        assert!(buf[4..].iter().all(|&b| b == 0));

        let back = Box::new(reader).unmount_fs().unwrap();
        assert_eq!(back.get_ref().len(), 16 * 1024 * 1024);
    }

    #[test]
    fn remove_file() {
        let mut writer = mkfs();
        {
            let mut f = writer.newfile("/a.txt", 1_600_000_000).unwrap();
            f.write_all(b"bye").unwrap();
        }
        writer.removefile("/a.txt").unwrap();
        let disk = Box::new(writer).unmount_fs().unwrap();

        let mut reader = FatReader::new(disk, 512).unwrap();
        assert!(reader.get_attr("/a.txt").is_err());
        assert!(reader.read_dir("/").unwrap().is_empty());
    }

    fn dt(y: u16, mo: u16, d: u16, h: u16, mi: u16, sec: u16) -> fatfs::DateTime {
        // `new()` panics on out of range values, which are tested too
        let mut dt =
            fatfs::DateTime::new(fatfs::Date::new(1980, 1, 1), fatfs::Time::new(0, 0, 0, 0));
        (dt.date.year, dt.date.month, dt.date.day) = (y, mo, d);
        (dt.time.hour, dt.time.min, dt.time.sec) = (h, mi, sec);
        dt
    }

    fn fields(dt: fatfs::DateTime) -> (u16, u16, u16, u16, u16, u16) {
        (
            dt.date.year,
            dt.date.month,
            dt.date.day,
            dt.time.hour,
            dt.time.min,
            dt.time.sec,
        )
    }

    #[test]
    fn datetime_conversions() {
        // 2023-11-14 22:13:20 UTC
        assert_eq!(
            fields(unix_ts_to_fat_datetime(1_700_000_000)),
            (2023, 11, 14, 22, 13, 20)
        );
        assert_eq!(
            fat_datetime_to_unix_ts(dt(2023, 11, 14, 22, 13, 20)),
            1_700_000_000
        );
        assert_eq!(
            fat_datetime_to_unix_ts(unix_ts_to_fat_datetime(DOS_EPOCH)),
            DOS_EPOCH
        );
        // Years out of the FAT range are clamped (only the year)
        assert_eq!(fields(unix_ts_to_fat_datetime(0)), (1980, 1, 1, 0, 0, 0));
        assert_eq!(fields(unix_ts_to_fat_datetime(5_000_000_000)).0, 2107);
        // Not representable at all: the FAT epoch
        assert_eq!(
            fields(unix_ts_to_fat_datetime(i64::MAX)),
            (1980, 1, 1, 0, 0, 0)
        );
        assert_eq!(
            fields(unix_ts_to_fat_datetime(i64::MIN)),
            (1980, 1, 1, 0, 0, 0)
        );
        // Invalid values read from a (malicious) file system don't panic:
        // invalid month falls back to January, invalid time of day to
        // midnight, invalid date to 1980-01-01
        assert_eq!(
            fat_datetime_to_unix_ts(dt(2023, 13, 14, 22, 13, 20)),
            fat_datetime_to_unix_ts(dt(2023, 1, 14, 22, 13, 20))
        );
        assert_eq!(
            fat_datetime_to_unix_ts(dt(2023, 11, 14, 24, 60, 60)),
            fat_datetime_to_unix_ts(dt(2023, 11, 14, 0, 0, 0))
        );
        assert_eq!(fat_datetime_to_unix_ts(dt(2023, 2, 30, 0, 0, 0)), DOS_EPOCH);
    }

    /// /dir/, /dir/nested/, /dir/nested/deep.txt, /dir/big.bin (spans several
    /// clusters), /Hello.txt
    fn make_image() -> FatReader<Cursor<Vec<u8>>> {
        let mut writer = mkfs();
        writer.newdir("/dir", 1_650_000_000).unwrap();
        writer.newdir("/dir/nested", 1_650_000_100).unwrap();
        {
            let mut f = writer
                .newfile("/dir/nested/deep.txt", 1_650_000_200)
                .unwrap();
            f.write_all(b"deep\n").unwrap();
        }
        {
            let mut f = writer.newfile("/dir/big.bin", 1_650_000_300).unwrap();
            f.write_all(&crate::test_utils::big_bin()).unwrap();
        }
        {
            let mut f = writer.newfile("/Hello.txt", 1_700_000_000).unwrap();
            f.write_all(b"hello usbsas\n").unwrap();
        }
        let disk = Box::new(writer).unmount_fs().unwrap();
        FatReader::new(disk, 512).unwrap()
    }

    /// Sorted (path, type, size, timestamp). Timestamps of directories are
    /// left out (0), see `dir_timestamp_kept`.
    fn sorted(mut files: Vec<FileInfo>) -> Vec<(String, FileType, u64, i64)> {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files
            .into_iter()
            .map(|f| {
                let ts = if f.ftype() == FileType::Directory {
                    0
                } else {
                    f.timestamp
                };
                (f.path.clone(), f.ftype(), f.size, ts)
            })
            .collect()
    }

    #[test]
    fn read_dir_nested() {
        let mut reader = make_image();
        assert_eq!(
            sorted(reader.read_dir("").unwrap()),
            sorted(reader.read_dir("/").unwrap())
        );
        // "." and ".." are hidden
        assert_eq!(
            sorted(reader.read_dir("/dir/").unwrap()),
            [
                (
                    "/dir/big.bin".into(),
                    FileType::Regular,
                    200 * 1024,
                    1_650_000_300
                ),
                ("/dir/nested".into(), FileType::Directory, 0, 0),
            ]
        );
        assert_eq!(
            sorted(reader.read_dir("/dir/nested").unwrap()),
            [(
                "/dir/nested/deep.txt".into(),
                FileType::Regular,
                5,
                1_650_000_200
            )]
        );
        assert!(reader.read_dir("/nope").is_err());
        assert!(reader.read_dir("/Hello.txt").is_err());
    }

    #[test]
    fn get_attr() {
        let mut reader = make_image();
        assert_eq!(reader.get_attr("/").unwrap(), (FileType::Directory, 0, 0));
        assert_eq!(reader.get_attr("").unwrap(), (FileType::Directory, 0, 0));
        assert_eq!(
            reader.get_attr("/dir/nested/deep.txt").unwrap(),
            (FileType::Regular, 5, 1_650_000_200)
        );
        // Trailing slash on a dir
        assert_eq!(
            reader.get_attr("/dir/nested/").unwrap().0,
            FileType::Directory
        );
        // FAT names are case insensitive
        assert_eq!(reader.get_attr("/hello.TXT").unwrap().1, 13);
        assert!(reader.get_attr("/nope").is_err());
        assert!(reader.get_attr("/nope/deep.txt").is_err());
    }

    #[test]
    fn read_file() {
        let mut reader = make_image();
        let mut buf = vec![0; 64];
        // Less than asked at the end of the file
        assert_eq!(reader.read_file("/Hello.txt", &mut buf, 6, 64).unwrap(), 7);
        assert_eq!(&buf[..7], b"usbsas\n");
        // At and past the end of the file
        assert_eq!(reader.read_file("/Hello.txt", &mut buf, 13, 64).unwrap(), 0);
        assert!(reader.read_file("/Hello.txt", &mut buf, 14, 64).is_err());
        assert!(
            reader
                .read_file("/Hello.txt", &mut buf, u64::MAX, 64)
                .is_err()
        );
        // A buffer smaller than asked: bounded by the buffer
        let mut buf = vec![0; 4];
        assert_eq!(reader.read_file("/Hello.txt", &mut buf, 0, 13).unwrap(), 4);
        assert_eq!(&buf, b"hell");

        assert!(reader.read_file("/nope", &mut buf, 0, 4).is_err());
        assert!(reader.read_file("/dir", &mut buf, 0, 4).is_err());
    }

    #[test]
    fn read_big_file_in_chunks() {
        let mut reader = make_image();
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
    fn writer_errors() {
        let mut writer = mkfs();
        assert!(writer.newdir("/a/b", 0).is_err());
        assert!(writer.newfile("/a/b", 0).is_err());
        assert!(writer.removefile("/nope").is_err());
        // Sector size doesn't fit in u16, sector count in u32
        let disk = Cursor::new(vec![0u8; 1024 * 1024]);
        assert!(FatWriter::mkfs(disk.clone(), 1 << 16, 2048, Some(FsType::Fat)).is_err());
        assert!(FatWriter::mkfs(disk, 512, u64::MAX, Some(FsType::Fat)).is_err());
    }

    #[test]
    fn not_fat() {
        assert!(FatReader::new(Cursor::new(vec![0u8; 1024 * 1024]), 512).is_err());
        assert!(FatReader::new(Cursor::new(vec![]), 512).is_err());
    }
}
