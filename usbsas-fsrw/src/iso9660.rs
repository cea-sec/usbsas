use crate::{Error, Result};
use crate::{FSRead, check_read_offset};
use hadris_iso::directory::DirectoryRecordHeader;
use hadris_iso::file::EntryType;
use hadris_iso::read::{DirEntry, IsoImage};
use std::cell::Cell;
use std::io::{self, Read, Seek, SeekFrom};
use std::rc::Rc;
use usbsas_proto::common::{FileInfo, FileType};

/// Most bytes read from the device per path component when looking up or
/// listing a directory. With Rock Ridge, hadris-iso follows the continuation
/// areas (CE) of each record of a directory, up to 16 of up to 1 MiB each,
/// which may all be the same: a directory of a few KiB could make it read
/// GiBs. 16 MiB is a directory of more than 60000 entries.
const DIR_READ_LIMIT: u64 = 16 * 1024 * 1024;

/// Most bytes read from the device to mount it. hadris-iso loads the whole path
/// table, whose size (up to 4 GiB) comes from the device. A path table has at
/// most 65535 directories, of about 40 bytes with the longest ISO9660 names (31
/// characters): less than 3 MiB.
const MOUNT_READ_LIMIT: u64 = 4 * 1024 * 1024;

/// The device, counting down the bytes it may still read in `read_left`, when
/// set: reads fail once it's 0 (see [`DIR_READ_LIMIT`] and
/// [`MOUNT_READ_LIMIT`]).
struct LimitedReader<T> {
    inner: T,
    read_left: Rc<Cell<Option<u64>>>,
}

impl<T: Read> Read for LimitedReader<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read_left = self.read_left.get();
        if read_left == Some(0) {
            return Err(io::Error::other("read limit reached"));
        }
        let len = self.inner.read(buf)?;
        if let Some(read_left) = read_left {
            self.read_left
                .set(Some(read_left.saturating_sub(len as u64)));
        }
        Ok(len)
    }
}

impl<T: Seek> Seek for LimitedReader<T> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// ISO9660 reader.
pub struct Iso9660<T: Read + Seek> {
    fs: IsoImage<LimitedReader<T>>,
    read_left: Rc<Cell<Option<u64>>>,
    // Joliet names are UTF-16BE and need decoding differently from the other
    // (ASCII-based) interchange levels.
    joliet: bool,
}

impl<T: Read + Seek> Iso9660<T> {
    /// Run `f`, a lookup of `path` or a listing of its entries, with the read
    /// limit of `path`'s depth. hadris-iso doesn't keep the messages of
    /// IO errors: reaching the limit is reported here.
    fn with_dir_read_limit<R>(
        &self,
        path: &str,
        f: impl FnOnce(&IsoImage<LimitedReader<T>>) -> Result<R>,
    ) -> Result<R> {
        let depth = path.split('/').filter(|c| !c.is_empty()).count() as u64;
        self.read_left
            .set(Some(DIR_READ_LIMIT.saturating_mul(depth.saturating_add(1))));
        let ret = f(&self.fs);
        let reached = self.read_left.get() == Some(0);
        self.read_left.set(None);
        match ret {
            Err(_) if reached => Err(Error::FSError(format!(
                "{path}: directory too large, or looping"
            ))),
            ret => ret,
        }
    }
}

fn find_entry<T: Read + Seek>(fs: &IsoImage<T>, path: &str) -> Result<DirEntry> {
    fs.find_path(path)?
        .ok_or_else(|| Error::Error("couldn't find path".to_string()))
}

// Directory records store filenames with a trailing ";<version>", strip this
fn strip_version(name: &str) -> &str {
    match name.rsplit_once(';') {
        Some((base, version))
            if !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()) =>
        {
            base
        }
        _ => name,
    }
}

fn entry_name(entry: &DirEntry, joliet: bool) -> String {
    let raw = if joliet {
        entry.record.joliet_name()
    } else {
        entry.display_name().into_owned()
    };
    strip_version(raw.trim_end_matches('\0')).to_string()
}

fn record_timestamp(header: &DirectoryRecordHeader) -> i64 {
    // DirDateTime doesn't expose its fields, but it's a bytemuck::Pod so its
    // raw on-disk bytes (ECMA-119 9.1.5) can be read directly.
    let raw = bytemuck::bytes_of(&header.date_time);
    let (year, month, day, hour, minute, second, gmt_offset) =
        (raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6] as i8);

    let date = time::Date::from_calendar_date(
        1900 + year as i32,
        time::Month::try_from(month).unwrap_or(time::Month::January),
        day,
    )
    .unwrap_or_else(|_| time::Date::from_calendar_date(0, time::Month::January, 1).unwrap());
    let time_of_day = time::Time::from_hms(hour, minute, second)
        .unwrap_or_else(|_| time::Time::from_hms(0, 0, 0).unwrap());
    let offset = time::UtcOffset::from_whole_seconds((gmt_offset as i32) * 15 * 60)
        .unwrap_or(time::UtcOffset::UTC);

    time::PrimitiveDateTime::new(date, time_of_day)
        .assume_offset(offset)
        .unix_timestamp()
}

impl<T: Read + Seek> FSRead<T> for Iso9660<T> {
    fn new(reader: T, _sector_size: u32) -> Result<Self> {
        let read_left = Rc::new(Cell::new(Some(MOUNT_READ_LIMIT)));
        let fs = IsoImage::open(LimitedReader {
            inner: reader,
            read_left: Rc::clone(&read_left),
        });
        let reached = read_left.replace(None) == Some(0);
        let fs = match fs {
            Err(_) if reached => {
                return Err(Error::FSError(
                    "volume descriptors or path table too large".to_string(),
                ));
            }
            fs => fs?,
        };
        let joliet = matches!(fs.root_dir().entry_type(), EntryType::Joliet { .. });
        Ok(Iso9660 {
            fs,
            read_left,
            joliet,
        })
    }

    fn get_attr(&mut self, path: &str) -> Result<(FileType, u64, i64)> {
        log::trace!("get_attr: '{path}'");
        if path.is_empty() || path == "/" {
            let pvd = self.fs.read_pvd()?;
            return Ok((
                FileType::Directory,
                0,
                record_timestamp(&pvd.dir_record.header),
            ));
        }
        let entry = self.with_dir_read_limit(path, |fs| find_entry(fs, path))?;
        let ts = record_timestamp(entry.header());
        let (ftype, size) = if entry.is_directory() {
            (FileType::Directory, 0)
        } else {
            (FileType::Regular, entry.total_size())
        };
        Ok((ftype, size, ts))
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<FileInfo>> {
        log::trace!("read_dir: '{path}'");
        let dir_entries = self.with_dir_read_limit(path, |fs| {
            let dir_ref = if path.trim_matches('/').is_empty() {
                fs.root_dir().dir_ref()
            } else {
                let entry = find_entry(fs, path)?;
                if !entry.is_directory() {
                    return Err(Error::Error(format!("{path} is not a directory")));
                }
                entry.as_dir_ref(fs)?
            };
            Ok(fs.open_dir(dir_ref).read_entries()?)
        })?;

        // Rock Ridge names are looked up as they are, other names ignoring
        // case and version (`;1`, already stripped from the listed names)
        let matching = if !self.joliet
            && dir_entries.iter().all(|entry| {
                entry.is_special()
                    || entry
                        .rrip
                        .as_ref()
                        .is_some_and(|rrip| rrip.alternate_name.is_some())
            }) {
            crate::NameMatch::Exact
        } else {
            crate::NameMatch::IgnoreAsciiCase
        };
        let mut entries: Vec<FileInfo> = Vec::new();
        for entry in dir_entries {
            if entry.is_special() {
                continue;
            }
            let name = entry_name(&entry, self.joliet);
            let Some(full_name) = crate::child_path(path, &name) else {
                continue;
            };
            let ts = record_timestamp(entry.header());
            let (ftype, size) = if entry.is_directory() {
                (FileType::Directory, 0)
            } else {
                (FileType::Regular, entry.total_size())
            };
            entries.push(FileInfo {
                path: full_name,
                size,
                ftype: ftype.into(),
                timestamp: ts,
            });
        }
        crate::drop_ambiguous(path, &mut entries, matching);
        Ok(entries)
    }

    fn read_file(
        &mut self,
        path: &str,
        buf: &mut Vec<u8>,
        offset: u64,
        bytes_to_read: u64,
    ) -> Result<u64> {
        log::trace!("read_file: '{path}'");
        let entry = self.with_dir_read_limit(path, |fs| find_entry(fs, path))?;
        let total = entry.total_size();
        check_read_offset(path, offset, total)?;
        let to_read = bytes_to_read.min(total - offset).min(buf.len() as u64) as usize;

        let mut remaining = to_read;
        let mut buf_pos = 0usize;
        let mut cur_offset = offset;
        let mut extent_start = 0u64;
        for extent in entry.extents() {
            if remaining == 0 {
                break;
            }
            let extent_len = extent.length as u64;
            let extent_end = extent_start + extent_len;
            if cur_offset < extent_end {
                let skip_in_extent = cur_offset - extent_start;
                let avail_in_extent = extent_len - skip_in_extent;
                let read_len = avail_in_extent.min(remaining as u64) as usize;
                let byte_offset = extent.sector.0 as u64 * 2048 + skip_in_extent;
                self.fs
                    .read_bytes_at(byte_offset, &mut buf[buf_pos..buf_pos + read_len])?;
                buf_pos += read_len;
                remaining -= read_len;
                cur_offset += read_len as u64;
            }
            extent_start = extent_end;
        }
        Ok(buf_pos as u64)
    }

    fn unmount_fs(self: Box<Self>) -> Result<T> {
        Ok(self.fs.into_inner().inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{big_bin, image};
    use std::io::Cursor;

    fn mount(name: &str) -> Iso9660<Cursor<Vec<u8>>> {
        Iso9660::new(image(name), 2048).unwrap()
    }

    fn sorted(mut files: Vec<FileInfo>) -> Vec<(String, FileType, u64, i64)> {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files
            .into_iter()
            .map(|f| (f.path.clone(), f.ftype(), f.size, f.timestamp))
            .collect()
    }

    #[test]
    fn strip_version_suffix() {
        assert_eq!(strip_version("FILE.TXT;1"), "FILE.TXT");
        assert_eq!(strip_version("FILE.TXT;32767"), "FILE.TXT");
        assert_eq!(strip_version("a;b;2"), "a;b");
        // Not a version: kept
        assert_eq!(strip_version("FILE.TXT"), "FILE.TXT");
        assert_eq!(strip_version("FILE.TXT;"), "FILE.TXT;");
        assert_eq!(strip_version("FILE;v1"), "FILE;v1");
        assert_eq!(strip_version(""), "");
    }

    fn header(date_time: [u8; 7]) -> DirectoryRecordHeader {
        let mut header: DirectoryRecordHeader = bytemuck::Zeroable::zeroed();
        bytemuck::bytes_of_mut(&mut header.date_time).copy_from_slice(&date_time);
        header
    }

    #[test]
    fn record_timestamps() {
        // 2023-11-14 22:13:20 UTC
        assert_eq!(
            record_timestamp(&header([123, 11, 14, 22, 13, 20, 0])),
            1_700_000_000
        );
        // Same instant at GMT+1 (offset in 15 minutes steps)
        assert_eq!(
            record_timestamp(&header([123, 11, 14, 23, 13, 20, 4])),
            1_700_000_000
        );
        // ... and at GMT-5
        assert_eq!(
            record_timestamp(&header([123, 11, 14, 17, 13, 20, (-20i8) as u8])),
            1_700_000_000
        );
        assert_eq!(record_timestamp(&header([70, 1, 1, 0, 0, 0, 0])), 0);
        // Invalid values don't panic: month and time of day fall back to
        // January and midnight, an invalid date to year 0
        assert_eq!(
            record_timestamp(&header([123, 13, 14, 22, 13, 20, 0])),
            record_timestamp(&header([123, 1, 14, 22, 13, 20, 0]))
        );
        assert_eq!(
            record_timestamp(&header([123, 11, 14, 25, 61, 61, 0])),
            record_timestamp(&header([123, 11, 14, 0, 0, 0, 0]))
        );
        assert_eq!(
            record_timestamp(&header([123, 2, 30, 0, 0, 0, 0])),
            -62_167_219_200
        );
        // Offset not representable (more than +-25:59:59): ignored
        assert_eq!(
            record_timestamp(&header([123, 11, 14, 22, 13, 20, 127])),
            1_700_000_000
        );
        // An all zero (unset) date doesn't panic either
        record_timestamp(&header([0; 7]));
    }

    /// A Joliet name with a `/` (`hel/o.txt`) is skipped.
    fn root(disk: Vec<u8>) -> Vec<String> {
        let mut fs = Iso9660::new(Cursor::new(disk), 2048).unwrap();
        sorted(fs.read_dir("/").unwrap())
            .into_iter()
            .map(|f| f.0)
            .collect()
    }

    /// Joliet names that differ only by case: lookups also compare the raw
    /// name ignoring case, both are skipped.
    #[test]
    fn joliet_case_duplicates_skipped() {
        use crate::test_utils::{patch, utf16};
        let mut disk = image("iso9660_joliet.iso").into_inner();
        let (from, to) = (utf16("empty.txt", true), utf16("HELLO.txt", true));
        assert!(patch(&mut disk, &from, &to) > 0);
        assert_eq!(root(disk), ["/dir"]);
    }

    /// Rock Ridge names are looked up as they are: names that differ only by
    /// case are both kept, the same name twice is skipped (here after a lossy
    /// conversion of invalid UTF-8).
    #[test]
    fn rockridge_duplicates() {
        use crate::test_utils::patch;
        let image = image("iso9660_rockridge.iso").into_inner();
        let mut disk = image.clone();
        assert_eq!(patch(&mut disk, b"empty.txt", b"HELLO.txt"), 1);
        assert_eq!(root(disk.clone()), ["/HELLO.txt", "/dir", "/hello.txt"]);
        let mut fs = Iso9660::new(Cursor::new(disk), 2048).unwrap();
        assert_eq!(fs.get_attr("/HELLO.txt").unwrap().1, 0);
        assert_eq!(fs.get_attr("/hello.txt").unwrap().1, 13);

        let mut disk = image;
        assert_eq!(patch(&mut disk, b"empty.txt", b"hell\xff.txt"), 1);
        assert_eq!(patch(&mut disk, b"hello.txt", b"hell\xfe.txt"), 1);
        assert_eq!(root(disk), ["/dir"]);
    }

    #[test]
    fn joliet_invalid_names_skipped() {
        use crate::test_utils::{patch, utf16};
        let mut disk = image("iso9660_joliet.iso").into_inner();
        assert!(
            patch(
                &mut disk,
                &utf16("hello.txt", true),
                &utf16("hel/o.txt", true)
            ) > 0
        );
        let mut fs = Iso9660::new(Cursor::new(disk), 2048).unwrap();
        let root: Vec<_> = sorted(fs.read_dir("/").unwrap())
            .into_iter()
            .map(|f| f.0)
            .collect();
        assert_eq!(root, ["/dir", "/empty.txt"]);
    }

    #[test]
    fn joliet_read_dir() {
        let mut fs = mount("iso9660_joliet.iso");
        assert!(fs.joliet);
        assert_eq!(
            sorted(fs.read_dir("/").unwrap()),
            [
                ("/dir".into(), FileType::Directory, 0, 1_650_000_000),
                ("/empty.txt".into(), FileType::Regular, 0, 1_600_000_000),
                ("/hello.txt".into(), FileType::Regular, 13, 1_700_000_000),
            ]
        );
        assert_eq!(fs.read_dir("").unwrap().len(), 3);
        assert_eq!(
            sorted(fs.read_dir("/dir/").unwrap()),
            [
                (
                    "/dir/big.bin".into(),
                    FileType::Regular,
                    200 * 1024,
                    1_650_000_100
                ),
                ("/dir/nested".into(), FileType::Directory, 0, 1_650_000_300),
            ]
        );
        assert_eq!(
            sorted(fs.read_dir("/dir/nested").unwrap()),
            [(
                "/dir/nested/deep.txt".into(),
                FileType::Regular,
                5,
                1_650_000_200
            )]
        );
    }

    #[test]
    fn plain_read_dir() {
        let mut fs = mount("iso9660_plain.iso");
        assert!(!fs.joliet);
        let root: Vec<_> = sorted(fs.read_dir("/").unwrap())
            .into_iter()
            .map(|(path, ..)| path)
            .collect();
        assert_eq!(root, ["/DIR", "/EMPTY.TXT", "/HELLO.TXT"]);
        assert_eq!(
            fs.get_attr("/DIR/NESTED/DEEP.TXT").unwrap(),
            (FileType::Regular, 5, 1_650_000_200)
        );
        let mut buf = vec![0; 64];
        assert_eq!(fs.read_file("/HELLO.TXT", &mut buf, 0, 64).unwrap(), 13);
        assert_eq!(&buf[..13], b"hello usbsas\n");
    }

    /// A directory containing itself: the record of `/DIR/NESTED` has the
    /// extent and size of `/DIR`. The reader lists it, as deep as asked, and
    /// each call returns (walking the tree is bounded by the caller's max
    /// depth).
    #[test]
    fn dir_containing_itself() {
        use crate::test_utils::{content, listed};
        let fs = mount("iso9660_plain.iso");
        let dir = find_entry(&fs.fs, "/DIR")
            .unwrap()
            .as_dir_ref(&fs.fs)
            .unwrap();
        let mut disk = Box::new(fs).unmount_fs().unwrap().into_inner();
        // The record of NESTED in /DIR: its length, extent (both endian, at
        // 2), data length (at 10), name length (at 32) and name (at 33)
        let start = dir.extent.0 * 2048;
        let mut off = start;
        let mut nested = None;
        while off < start + dir.size && disk[off] != 0 {
            let name_len = usize::from(disk[off + 32]);
            if disk[off + 33..off + 33 + name_len] == *b"NESTED" {
                nested = Some(off);
            }
            off += usize::from(disk[off]);
        }
        let nested = nested.unwrap();
        // /DIR's own record ".", the first one, has its extent and size
        let own = disk[start + 2..start + 18].to_vec();
        disk[nested + 2..nested + 18].copy_from_slice(&own);

        let mut fs = Iso9660::new(Cursor::new(disk), 2048).unwrap();
        assert_eq!(listed(&mut fs, "/DIR"), ["/DIR/BIG.BIN", "/DIR/NESTED"]);
        let deep = "/DIR/NESTED".to_owned() + &"/NESTED".repeat(50);
        assert_eq!(
            listed(&mut fs, &deep),
            [format!("{deep}/BIG.BIN"), format!("{deep}/NESTED")]
        );
        assert_eq!(fs.get_attr(&deep).unwrap().0, FileType::Directory);
        assert_eq!(content(&mut fs, &format!("{deep}/BIG.BIN")), big_bin());
    }

    /// A Rock Ridge continuation area (CE) entry: the area is `len` bytes
    /// at the start of `sector`.
    fn ce_entry(sector: u32, len: u32) -> Vec<u8> {
        let both = |v: u32| [v.to_le_bytes(), v.to_be_bytes()].concat();
        [b"CE\x1c\x01".to_vec(), both(sector), both(0), both(len)].concat()
    }

    /// The records of /many (`iso9660_ce.iso`) continue their system use
    /// areas in /area.bin, whose 1 MiB continue in itself: hadris-iso would
    /// read 16 MiB for each record (it follows 16 continuation areas), 512 MiB
    /// for each listing and lookup. The reads are bounded.
    #[test]
    fn rockridge_continuation_loop() {
        const LEN: u32 = 1024 * 1024;
        let fs = mount("iso9660_ce.iso");
        let area = find_entry(&fs.fs, "/area.bin").unwrap();
        let area = area.extents().next().unwrap().sector.0;
        let many = find_entry(&fs.fs, "/many")
            .unwrap()
            .as_dir_ref(&fs.fs)
            .unwrap();
        let mut disk = Box::new(fs).unmount_fs().unwrap().into_inner();

        let sector = u32::try_from(area).unwrap();
        let mut ce_area = ce_entry(sector, LEN);
        // Padding (PD) entries of at most 255 bytes (4 bytes entries would be
        // as many fields to parse for hadris-iso: slow, but bounded too)
        let mut rest = LEN as usize - ce_area.len();
        while rest > 0 {
            let len = if rest > 255 { 255.min(rest - 4) } else { rest };
            ce_area.extend([b'P', b'D', len as u8, 1]);
            ce_area.resize(ce_area.len() + len - 4, 0);
            rest -= len;
        }
        disk[area * 2048..area * 2048 + LEN as usize].copy_from_slice(&ce_area);
        // In the system use area of each file record (after its name), the
        // POSIX attributes (PX) become a CE and padding (PD)
        let start = many.extent.0 * 2048;
        let mut off = start;
        let mut patched = 0;
        while off < start + many.size {
            let len = usize::from(disk[off]);
            if len == 0 {
                // Records don't cross sectors: the rest of this one is empty
                off = (off / 2048 + 1) * 2048;
                continue;
            }
            let name_len = usize::from(disk[off + 32]);
            let mut su = off + 33 + name_len + (1 - name_len % 2);
            while name_len > 1 && su + 4 <= off + len && disk[su + 2] != 0 {
                let entry_len = usize::from(disk[su + 2]);
                if disk[su..su + 2] == *b"PX" {
                    let mut entry = ce_entry(sector, LEN);
                    entry.extend([b'P', b'D', (entry_len - 28) as u8, 1]);
                    entry.resize(entry_len, 0);
                    disk[su..su + entry_len].copy_from_slice(&entry);
                    patched += 1;
                    break;
                }
                su += entry_len;
            }
            off += len;
        }
        assert_eq!(patched, 32);

        let mut fs = Iso9660::new(Cursor::new(disk), 2048).unwrap();
        let err = fs.read_dir("/many").unwrap_err().to_string();
        assert!(err.contains("looping"), "{err}");
        let err = fs.get_attr("/many/f00").unwrap_err().to_string();
        assert!(err.contains("looping"), "{err}");
        // The limit is only for lookups and listings
        assert_eq!(fs.get_attr("/area.bin").unwrap().1, u64::from(LEN));
        let mut buf = vec![0; LEN as usize];
        assert_eq!(
            fs.read_file("/area.bin", &mut buf, 0, u64::from(LEN))
                .unwrap(),
            u64::from(LEN)
        );
        assert_eq!(buf, ce_area);
    }

    /// hadris-iso loads the path table when mounting, whatever its size: zeros
    /// are valid entries of 8 bytes, a large one would exhaust the memory. The
    /// reads are bounded.
    #[test]
    fn huge_path_table() {
        let mount_with_table = |size: u32| {
            let mut disk = image("iso9660_plain.iso").into_inner();
            // The path table is moved to the end of the image. In the primary
            // volume descriptor (sector 16): its size (both endian, at 132) and
            // the locations of the little (140) and big endian (148) tables
            let sector = u32::try_from(disk.len().div_ceil(2048)).unwrap();
            let pvd = 16 * 2048;
            disk[pvd + 132..pvd + 136].copy_from_slice(&size.to_le_bytes());
            disk[pvd + 136..pvd + 140].copy_from_slice(&size.to_be_bytes());
            disk[pvd + 140..pvd + 144].copy_from_slice(&sector.to_le_bytes());
            disk[pvd + 148..pvd + 152].copy_from_slice(&sector.to_be_bytes());
            disk.resize(sector as usize * 2048 + size as usize, 0);
            Iso9660::new(Cursor::new(disk), 2048)
        };
        let err = mount_with_table(8 * 1024 * 1024).err().unwrap().to_string();
        assert!(err.contains("path table too large"), "{err}");

        // Large, but possible. The limit is only for mounting
        let mut fs = mount_with_table(3 * 1024 * 1024).unwrap();
        assert_eq!(fs.read_left.get(), None);
        assert_eq!(fs.read_dir("/").unwrap().len(), 3);
    }

    #[test]
    fn rockridge_read_dir() {
        let mut fs = mount("iso9660_rockridge.iso");
        assert!(!fs.joliet);
        assert_eq!(
            sorted(fs.read_dir("/").unwrap()),
            [
                ("/dir".into(), FileType::Directory, 0, 1_650_000_000),
                ("/empty.txt".into(), FileType::Regular, 0, 1_600_000_000),
                ("/hello.txt".into(), FileType::Regular, 13, 1_700_000_000),
            ]
        );
        assert_eq!(
            fs.get_attr("/dir/nested/deep.txt").unwrap(),
            (FileType::Regular, 5, 1_650_000_200)
        );
        let mut buf = vec![0; 64];
        assert_eq!(fs.read_file("/hello.txt", &mut buf, 0, 64).unwrap(), 13);
        assert_eq!(&buf[..13], b"hello usbsas\n");
    }

    #[test]
    fn read_dir_errors() {
        let mut fs = mount("iso9660_joliet.iso");
        assert!(fs.read_dir("/nope").is_err());
        let err = fs.read_dir("/hello.txt").unwrap_err();
        assert_eq!(err.to_string(), "/hello.txt is not a directory");
    }

    #[test]
    fn get_attr() {
        let mut fs = mount("iso9660_joliet.iso");
        assert_eq!(
            fs.get_attr("/").unwrap(),
            (FileType::Directory, 0, 1_700_000_000)
        );
        assert_eq!(fs.get_attr("").unwrap().0, FileType::Directory);
        assert_eq!(
            fs.get_attr("/hello.txt").unwrap(),
            (FileType::Regular, 13, 1_700_000_000)
        );
        assert_eq!(
            fs.get_attr("/dir").unwrap(),
            (FileType::Directory, 0, 1_650_000_000)
        );
        assert_eq!(
            fs.get_attr("/dir/nested/deep.txt").unwrap(),
            (FileType::Regular, 5, 1_650_000_200)
        );
        assert!(fs.get_attr("/nope").is_err());
        assert!(fs.get_attr("/dir/nope").is_err());
    }

    #[test]
    fn read_file() {
        let mut fs = mount("iso9660_joliet.iso");
        let mut buf = vec![0; 13];
        assert_eq!(fs.read_file("/hello.txt", &mut buf, 0, 13).unwrap(), 13);
        assert_eq!(&buf, b"hello usbsas\n");

        // Offset, and less than asked at the end of the file
        let mut buf = vec![0; 64];
        assert_eq!(fs.read_file("/hello.txt", &mut buf, 6, 64).unwrap(), 7);
        assert_eq!(&buf[..7], b"usbsas\n");

        // At and past the end of the file
        assert_eq!(fs.read_file("/hello.txt", &mut buf, 13, 64).unwrap(), 0);
        assert!(fs.read_file("/hello.txt", &mut buf, 14, 64).is_err());
        assert!(fs.read_file("/hello.txt", &mut buf, u64::MAX, 64).is_err());

        assert_eq!(fs.read_file("/empty.txt", &mut buf, 0, 64).unwrap(), 0);
        assert!(fs.read_file("/nope", &mut buf, 0, 64).is_err());
    }

    #[test]
    fn read_file_bounded() {
        let mut fs = mount("iso9660_joliet.iso");
        // A buffer larger than asked: nothing more is read
        let mut buf = vec![0; 64];
        assert_eq!(fs.read_file("/hello.txt", &mut buf, 0, 5).unwrap(), 5);
        assert_eq!(&buf[..5], b"hello");
        assert!(buf[5..].iter().all(|&b| b == 0));

        // A buffer smaller than asked: bounded by the buffer
        let mut buf = vec![0; 4];
        assert_eq!(fs.read_file("/hello.txt", &mut buf, 0, 13).unwrap(), 4);
        assert_eq!(&buf, b"hell");
    }

    #[test]
    fn read_big_file_in_chunks() {
        let mut fs = mount("iso9660_joliet.iso");
        // Chunks not aligned on the 2 KiB sectors
        let mut content = Vec::new();
        let mut buf = vec![0; 3000];
        loop {
            let n = fs
                .read_file("/dir/big.bin", &mut buf, content.len() as u64, 3000)
                .unwrap();
            if n == 0 {
                break;
            }
            content.extend_from_slice(&buf[..n as usize]);
        }
        assert_eq!(content, big_bin());
    }

    #[test]
    fn unmount_returns_reader() {
        let img = image("iso9660_joliet.iso");
        let len = img.get_ref().len();
        let fs = Iso9660::new(img, 2048).unwrap();
        let back = Box::new(fs).unmount_fs().unwrap();
        assert_eq!(back.get_ref().len(), len);
    }

    #[test]
    fn not_iso9660() {
        assert!(Iso9660::new(Cursor::new(vec![0u8; 1024 * 1024]), 2048).is_err());
        assert!(Iso9660::new(Cursor::new(vec![]), 2048).is_err());
    }
}
