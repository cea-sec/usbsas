use crate::{Error, Result};
use crate::{FSRead, check_read_offset};
use ext4_view::{Ext4Read, FileType as Ext4FileType};
use std::cell::RefCell;
use std::io::{Read, Seek, SeekFrom};
use std::rc::Rc;
use usbsas_proto::common::{FileInfo, FileType};

struct SharedReader<T>(Rc<RefCell<Option<T>>>);

impl<T: Read + Seek> Ext4Read for SharedReader<T> {
    fn read(
        &mut self,
        start_byte: u64,
        dst: &mut [u8],
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync + 'static>> {
        let mut guard = self.0.borrow_mut();
        let reader = guard
            .as_mut()
            .ok_or_else(|| std::io::Error::other("ext4 reader error"))?;
        reader.seek(SeekFrom::Start(start_byte))?;
        reader.read_exact(dst)?;
        Ok(())
    }
}

/// ext4-view only takes absolute paths: "" is the root dir, like "/".
fn abs_path(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

fn ftype(ft: Ext4FileType) -> FileType {
    match ft {
        Ext4FileType::Regular => FileType::Regular,
        Ext4FileType::Directory => FileType::Directory,
        _ => FileType::Other,
    }
}

/// ext4 reader. Symlinks and special files are reported as `Other`.
pub struct Ext4<T> {
    fs: ext4_view::Ext4,
    inner: Rc<RefCell<Option<T>>>,
}

impl<T: Read + Seek + 'static> FSRead<T> for Ext4<T> {
    fn new(reader: T, _sector_size: u32) -> Result<Self> {
        let inner = Rc::new(RefCell::new(Some(reader)));
        let fs = ext4_view::Ext4::load(Box::new(SharedReader(Rc::clone(&inner))))?;
        Ok(Ext4 { fs, inner })
    }

    fn get_attr(&mut self, path: &str) -> Result<(FileType, u64, i64)> {
        let md = self.fs.symlink_metadata(abs_path(path))?;
        Ok((ftype(md.file_type()), md.len(), md.modified().seconds()))
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<FileInfo>> {
        let mut files_info = vec![];
        for entry in self.fs.read_dir(abs_path(path))? {
            let entry = entry?;
            let name = entry.file_name();
            if name == "." || name == ".." || name == "lost+found" {
                continue;
            }
            let name = match name.as_str() {
                Ok(name) => name,
                Err(_) => {
                    log::warn!("skipping non utf-8 filename: {}", name.display());
                    continue;
                }
            };
            let Some(entry_path) = crate::child_path(path, name) else {
                continue;
            };
            let md = entry.metadata()?;
            files_info.push(FileInfo {
                path: entry_path,
                ftype: ftype(md.file_type()).into(),
                size: md.len(),
                timestamp: md.modified().seconds(),
            });
        }
        crate::drop_ambiguous(path, &mut files_info, crate::NameMatch::Exact);
        Ok(files_info)
    }

    fn read_file(
        &mut self,
        path: &str,
        buf: &mut Vec<u8>,
        offset: u64,
        bytes_to_read: u64,
    ) -> Result<u64> {
        let mut file = self.fs.open(path)?;
        check_read_offset(path, offset, file.metadata().len())?;
        file.seek_to(offset)?;

        let len = usize::try_from(bytes_to_read)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let buf = &mut buf[..len];
        // read() while buffer isn't full or EOF is reached.
        // don't use read_exact() because it would ret an error and fuse always asks 4kb
        let mut bytes_read = 0;
        loop {
            match file.read_bytes(&mut buf[bytes_read..]) {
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
        let Ext4 { fs, inner } = *self;
        drop(fs);
        inner
            .borrow_mut()
            .take()
            .ok_or_else(|| Error::FSError("ext4 reader was taken".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{big_bin, image};
    use std::io::Cursor;

    fn mount() -> Ext4<Cursor<Vec<u8>>> {
        Ext4::new(image("ext4.img"), 512).unwrap()
    }

    fn sorted(mut files: Vec<FileInfo>) -> Vec<(String, FileType, u64, i64)> {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files
            .into_iter()
            .map(|f| (f.path.clone(), f.ftype(), f.size, f.timestamp))
            .collect()
    }

    #[test]
    fn read_dir_root() {
        let mut fs = mount();
        // ".", ".." and "lost+found" are hidden, the non UTF-8 name is
        // skipped, the symlink is reported as Other, the hardlink as a
        // regular file
        assert_eq!(
            sorted(fs.read_dir("/").unwrap()),
            [
                ("/dir".into(), FileType::Directory, 1024, 1_650_000_000),
                ("/empty.txt".into(), FileType::Regular, 0, 1_600_000_000),
                ("/hard.txt".into(), FileType::Regular, 13, 1_700_000_000),
                ("/hello.txt".into(), FileType::Regular, 13, 1_700_000_000),
                ("/link".into(), FileType::Other, 9, 1_700_000_000),
            ]
        );
        // Same with an empty path
        assert_eq!(
            sorted(fs.read_dir("").unwrap()),
            sorted(fs.read_dir("/").unwrap())
        );
    }

    #[test]
    fn read_dir_nested() {
        let mut fs = mount();
        assert_eq!(
            sorted(fs.read_dir("/dir/").unwrap()),
            [
                (
                    "/dir/big.bin".into(),
                    FileType::Regular,
                    200 * 1024,
                    1_650_000_100
                ),
                (
                    "/dir/nested".into(),
                    FileType::Directory,
                    1024,
                    1_650_000_300
                ),
            ]
        );
        assert_eq!(
            sorted(fs.read_dir("/dir/nested").unwrap()),
            [
                (
                    "/dir/nested/big_hard.bin".into(),
                    FileType::Regular,
                    200 * 1024,
                    1_650_000_100
                ),
                (
                    "/dir/nested/deep.txt".into(),
                    FileType::Regular,
                    5,
                    1_650_000_200
                ),
            ]
        );
    }

    #[test]
    fn read_dir_errors() {
        let mut fs = mount();
        assert!(fs.read_dir("/nope").is_err());
        assert!(fs.read_dir("/hello.txt").is_err());
    }

    #[test]
    fn get_attr() {
        let mut fs = mount();
        assert_eq!(
            fs.get_attr("/hello.txt").unwrap(),
            (FileType::Regular, 13, 1_700_000_000)
        );
        assert_eq!(
            fs.get_attr("/dir/nested/deep.txt").unwrap(),
            (FileType::Regular, 5, 1_650_000_200)
        );
        assert_eq!(fs.get_attr("/dir").unwrap().0, FileType::Directory);
        assert_eq!(fs.get_attr("/").unwrap().0, FileType::Directory);
        assert_eq!(fs.get_attr("").unwrap(), fs.get_attr("/").unwrap());
        // Not followed
        assert_eq!(fs.get_attr("/link").unwrap().0, FileType::Other);
        assert!(fs.get_attr("/nope").is_err());
        assert!(fs.get_attr("/hello.txt/nope").is_err());
    }

    #[test]
    fn read_file() {
        let mut fs = mount();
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
    }

    #[test]
    fn read_file_bounded() {
        let mut fs = mount();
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
        let mut fs = mount();
        let expected = big_bin();
        // Chunks not aligned on the 1 KiB blocks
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
        assert_eq!(content, expected);
    }

    #[test]
    fn hardlinks() {
        let mut fs = mount();
        // Same inode: same attributes and content as the original
        assert_eq!(
            fs.get_attr("/hard.txt").unwrap(),
            fs.get_attr("/hello.txt").unwrap()
        );
        assert_eq!(
            fs.get_attr("/dir/nested/big_hard.bin").unwrap(),
            fs.get_attr("/dir/big.bin").unwrap()
        );

        let mut buf = vec![0; 64];
        assert_eq!(fs.read_file("/hard.txt", &mut buf, 0, 64).unwrap(), 13);
        assert_eq!(&buf[..13], b"hello usbsas\n");
        assert_eq!(fs.read_file("/hard.txt", &mut buf, 6, 64).unwrap(), 7);
        assert_eq!(&buf[..7], b"usbsas\n");

        // Hardlink in another directory, spanning many blocks
        let mut buf = vec![0; 200 * 1024];
        assert_eq!(
            fs.read_file("/dir/nested/big_hard.bin", &mut buf, 0, 200 * 1024)
                .unwrap(),
            200 * 1024
        );
        assert_eq!(buf, big_bin());

        // Reading both names alternately
        let mut a = vec![0; 1000];
        let mut b = vec![0; 1000];
        for offset in (0..200 * 1024).step_by(10_000) {
            fs.read_file("/dir/big.bin", &mut a, offset, 1000).unwrap();
            fs.read_file("/dir/nested/big_hard.bin", &mut b, offset, 1000)
                .unwrap();
            assert_eq!(a, b);
        }
    }

    /// A directory containing itself (`ext4_loop.img`): `/loop/self` is a
    /// hard link to `/loop`. The reader lists it, as deep as asked, and each
    /// call returns (walking the tree is bounded by the caller's max depth).
    #[test]
    fn dir_containing_itself() {
        use crate::test_utils::{content, listed};
        let mut fs = Ext4::new(image("ext4_loop.img"), 512).unwrap();
        assert_eq!(listed(&mut fs, "/loop"), ["/loop/file.txt", "/loop/self"]);
        let deep = "/loop/self".to_owned() + &"/self".repeat(50);
        assert_eq!(
            listed(&mut fs, &deep),
            [format!("{deep}/file.txt"), format!("{deep}/self")]
        );
        assert_eq!(fs.get_attr(&deep).unwrap().0, FileType::Directory);
        assert_eq!(
            content(&mut fs, &format!("{deep}/file.txt")),
            b"in the loop\n"
        );
        // ext4-view limits paths to 4096 bytes
        let too_deep = "/loop".to_owned() + &"/self".repeat(1000);
        assert!(fs.read_dir(&too_deep).is_err());
    }

    #[test]
    fn read_file_errors() {
        let mut fs = mount();
        let mut buf = vec![0; 64];
        assert!(fs.read_file("/nope", &mut buf, 0, 64).is_err());
        assert!(fs.read_file("/dir", &mut buf, 0, 64).is_err());
    }

    #[test]
    fn unmount_returns_reader() {
        let img = image("ext4.img");
        let len = img.get_ref().len();
        let fs = Ext4::new(img, 512).unwrap();
        let back = Box::new(fs).unmount_fs().unwrap();
        assert_eq!(back.get_ref().len(), len);
    }

    #[test]
    fn not_ext4() {
        assert!(Ext4::new(Cursor::new(vec![0u8; 1024 * 1024]), 512).is_err());
        assert!(Ext4::new(Cursor::new(vec![]), 512).is_err());
    }
}
