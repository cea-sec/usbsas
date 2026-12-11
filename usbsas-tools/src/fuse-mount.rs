//! Very basic fuse impl to mount (read-only) usb devices with usbsas

use clap::{Arg, Command};
use std::{ffi::OsStr, path::Path, sync::RwLock, time::Duration};

use thiserror::Error;
use usbsas_comm::{ComRqFiles, ProtoReqCommon, ProtoReqFiles};
use usbsas_process::{UsbsasChild, UsbsasChildSpawner};
use usbsas_proto as proto;

use fuse_mt::{
    CallbackResult, DirectoryEntry, RequestInfo, ResultEmpty, ResultEntry, ResultOpen,
    ResultReaddir, ResultSlice,
};

#[derive(Error, Debug)]
enum Error {
    #[error("io error: {0}")]
    IO(#[from] std::io::Error),
    #[error("int error: {0}")]
    Tryfromint(#[from] std::num::TryFromIntError),
    #[error("partition error: {0}")]
    Partition(String),
    #[error("sandbox: {0}")]
    Sandbox(#[from] usbsas_sandbox::Error),
    #[error("process: {0}")]
    Process(#[from] usbsas_process::Error),
}
type Result<T> = std::result::Result<T, Error>;

const TTL: Duration = Duration::from_secs(1);

fn system_time_from_timestamp(ts: i64) -> std::time::SystemTime {
    let datetime =
        time::OffsetDateTime::from_unix_timestamp(ts).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    datetime.into()
}

#[derive(Clone)]
/// Attributes of a file, converted to FUSE attributes.
struct Entry {
    size: u64,
    ftype: fuse_mt::FileType,
    ctime: i64,
}

impl From<&Entry> for fuse_mt::FileAttr {
    fn from(entry: &Entry) -> Self {
        let time = system_time_from_timestamp(entry.ctime);
        let perm = match entry.ftype {
            fuse_mt::FileType::Directory => 0o755,
            _ => 0o444,
        };
        fuse_mt::FileAttr {
            size: entry.size,
            blocks: 0,
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind: entry.ftype,
            perm,
            nlink: 2,
            uid: nix::unistd::getuid().into(),
            gid: nix::unistd::getgid().into(),
            rdev: 0,
            flags: 0,
        }
    }
}

/// FUSE file system backed by scsi2files.
struct UsbsasFS {
    scsi2files: RwLock<UsbsasChild<ComRqFiles>>,
}

impl UsbsasFS {
    /// Spawn scsi2files, open the device and mount the partition of index
    /// `partnum` (from 0).
    fn new(busnum: u32, devnum: u32, partnum: u32) -> Result<Self> {
        log::debug!("Opening device {busnum} {devnum}");
        // Built first so that scsi2files is ended (Drop) on errors
        let mut fs = Self {
            scsi2files: RwLock::new(
                UsbsasChildSpawner::new("usbsas-scsi2files").spawn::<ComRqFiles>()?,
            ),
        };
        let scsi2files = fs.scsi2files.get_mut().unwrap();
        let _ = scsi2files
            .comm
            .opendevice(proto::files::RequestOpenDevice { busnum, devnum })?;
        let parts = scsi2files
            .comm
            .partitions(proto::files::RequestPartitions {})?;
        if partnum as usize >= parts.partitions.len() {
            return Err(Error::Partition(format!(
                "partition {} not found, the device has {}",
                partnum + 1,
                parts.partitions.len()
            )));
        }
        log::debug!("Opening partition {}", partnum + 1);
        if let Err(err) = scsi2files
            .comm
            .openpartition(proto::files::RequestOpenPartition { index: partnum })
        {
            return Err(Error::Partition(format!(
                "couldn't open partition {} ({err})",
                partnum + 1
            )));
        }
        Ok(fs)
    }
}

impl Drop for UsbsasFS {
    fn drop(&mut self) {
        if let Err(err) = self.scsi2files.get_mut().unwrap().comm.end() {
            log::error!("Couldn't end scsi2files: {err}");
        };
    }
}

impl fuse_mt::FilesystemMT for UsbsasFS {
    fn getattr(&self, _req: RequestInfo, path: &Path, _fh: Option<u64>) -> ResultEntry {
        log::trace!("getattr: {path:?}");
        let path_str = path.to_string_lossy().to_string();

        if path_str == "/" {
            let entry = Entry {
                size: 0,
                ftype: fuse_mt::FileType::Directory,
                ctime: 0,
            };
            return Ok((TTL, fuse_mt::FileAttr::from(&entry)));
        }

        let mut scsi2files = self.scsi2files.write().unwrap();

        let rep = match scsi2files
            .comm
            .getattr(proto::files::RequestGetAttr { path: path_str })
        {
            Ok(rep) => rep,
            Err(err) => {
                // Often a lookup of a file that doesn't exist
                log::debug!("getattr err: {:?} {err}", path);
                return Err(libc::ENOENT);
            }
        };
        let ftype = match usbsas_proto::common::FileType::try_from(rep.ftype) {
            Ok(usbsas_proto::common::FileType::Directory) => fuse_mt::FileType::Directory,
            _ => fuse_mt::FileType::RegularFile,
        };
        let entry = Entry {
            size: rep.size,
            ftype,
            ctime: rep.timestamp,
        };
        Ok((TTL, fuse_mt::FileAttr::from(&entry)))
    }

    fn read(
        &self,
        _req: RequestInfo,
        path: &Path,
        _fh: u64,
        offset: u64,
        size: u32,
        callback: impl FnOnce(ResultSlice<'_>) -> CallbackResult,
    ) -> CallbackResult {
        log::debug!("read: {:?} ({offset}/{size})", path);
        let path = path.to_string_lossy().to_string();
        let mut scsi2files = self.scsi2files.write().unwrap();

        // The kernel asks for whole pages, scsi2files refuses to read past the
        // end of the file
        let file_size = match scsi2files
            .comm
            .getattr(proto::files::RequestGetAttr { path: path.clone() })
        {
            Ok(rep) => rep.size,
            Err(err) => {
                log::error!("read error {path:?}: {err}");
                return callback(Err(libc::EIO));
            }
        };
        let size = read_len(file_size, offset, size);
        if size == 0 {
            return callback(Ok(&[]));
        }

        match scsi2files.comm.readfile(proto::files::RequestReadFile {
            path: path.clone(),
            size,
            offset,
        }) {
            // Never more than asked, whatever scsi2files sent
            Ok(rep) => callback(Ok(&rep.data[..rep.data.len().min(size as usize)])),
            Err(err) => {
                log::error!("read error {:?} ({offset}/{size}): {:?}", path, err);
                callback(Err(libc::EIO))
            }
        }
    }

    fn opendir(&self, _req: RequestInfo, path: &Path, _flags: u32) -> ResultOpen {
        log::trace!("opendir: {path:?}");
        Ok((0, 0))
    }

    fn readdir(&self, _req: RequestInfo, path: &Path, _fh: u64) -> ResultReaddir {
        log::trace!("readdir: {path:?}");
        let mut dir_str = path.to_string_lossy().to_string();

        if dir_str == "/" {
            "".clone_into(&mut dir_str);
        }

        let mut scsi2files = self.scsi2files.write().unwrap();

        let mut result_entries: Vec<DirectoryEntry> = vec![];
        // The listing is sent in pages, requested by index
        let mut pages = proto::files::ReadDirPages::default();
        loop {
            let rep = scsi2files
                .comm
                .readdir(proto::files::RequestReadDir {
                    path: dir_str.to_string(),
                    index: pages.index(),
                })
                .map_err(|_| libc::EIO)?;
            if pages.add(rep).map_err(|_| libc::EIO)? {
                break;
            }
        }
        for attrs in pages.into_entries() {
            let ftype = match usbsas_proto::common::FileType::try_from(attrs.ftype) {
                Ok(usbsas_proto::common::FileType::Directory) => fuse_mt::FileType::Directory,
                _ => fuse_mt::FileType::RegularFile,
            };
            let Some(name) = entry_name(&dir_str, &attrs.path) else {
                log::warn!(
                    "readdir {dir_str:?}: skipping invalid entry {:?}",
                    attrs.path
                );
                continue;
            };
            result_entries.push(DirectoryEntry {
                name: name.into(),
                kind: ftype,
            });
        }
        Ok(result_entries)
    }

    fn releasedir(&self, _req: RequestInfo, path: &Path, _fh: u64, _flags: u32) -> ResultEmpty {
        log::trace!("releasedir: {:?}", path);
        Ok(())
    }
}

/// Name of the entry `path` listed in the directory `dir` (`""` for the
/// root). Names come from the device's file system: `None` if `path` isn't a
/// direct child of `dir`, or if its name is empty, `.`, `..`, or has a `/` or
/// a NUL (the kernel fails the whole listing on some of them).
fn entry_name<'a>(dir: &str, path: &'a str) -> Option<&'a str> {
    let name = path.strip_prefix(dir)?.strip_prefix('/')?;
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return None;
    }
    Some(name)
}

/// Bytes to read from scsi2files for a read of `size` bytes at `offset` in a
/// file of `file_size` bytes: no more than what is left in the file.
fn read_len(file_size: u64, offset: u64, size: u32) -> u64 {
    file_size.saturating_sub(offset).min(u64::from(size))
}

fn cli() -> Command {
    Command::new("usbsas-fuse-mount")
        .about("Mount a (fuse) filesystem with usbsas")
        .version("1.0")
        .arg(
            Arg::new("busnum")
                .index(1)
                .required(true)
                .value_name("BUSNUM")
                .value_parser(clap::value_parser!(u32).range(1..))
                .help("Bus number of the device to mount")
                .num_args(1),
        )
        .arg(
            Arg::new("devnum")
                .index(2)
                .required(true)
                .value_name("DEVNUM")
                .value_parser(clap::value_parser!(u32).range(1..))
                .help("Dev number of the device to mount")
                .num_args(1),
        )
        .arg(
            Arg::new("mountpoint")
                .index(3)
                .required(true)
                .help("Path to mount the device")
                .num_args(1),
        )
        .arg(
            Arg::new("part-num")
                .short('n')
                .long("part-num")
                .value_name("PARTNUM")
                .value_parser(clap::value_parser!(u32).range(1..))
                .help("Partition number to mount, from 1")
                .default_value("1")
                .num_args(1),
        )
}

fn main() -> Result<()> {
    env_logger::builder().format_timestamp(None).init();

    let matches = cli().get_matches();

    let mountpoint = matches.get_one::<String>("mountpoint").unwrap();

    let (busnum, devnum, partnum) = match (
        matches.get_one::<u32>("busnum"),
        matches.get_one::<u32>("devnum"),
        matches.get_one::<u32>("part-num"),
    ) {
        (Some(busnum), Some(devnum), Some(partnum)) => {
            (busnum.to_owned(), devnum.to_owned(), partnum.to_owned())
        }
        _ => {
            log::error!("Busnum / devnum / partnum must be u32");
            std::process::exit(1);
        }
    };

    // indexes are from 0
    let partnum = partnum - 1;

    let fuse_options: Vec<&OsStr> = vec![OsStr::new("-o"), OsStr::new("ro,nodev,noexec,nosuid")];

    let usbsas_fs = UsbsasFS::new(busnum, devnum, partnum)?;
    fuse_mt::mount(
        fuse_mt::FuseMT::new(usbsas_fs, 0),
        mountpoint,
        &fuse_options,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_valid() {
        cli().debug_assert();
        let matches = cli()
            .try_get_matches_from(["usbsas-fuse-mount", "3", "12", "/mnt"])
            .unwrap();
        assert_eq!(matches.get_one::<u32>("busnum"), Some(&3));
        assert_eq!(matches.get_one::<u32>("devnum"), Some(&12));
        assert_eq!(matches.get_one::<u32>("part-num"), Some(&1));
        let matches = cli()
            .try_get_matches_from(["usbsas-fuse-mount", "-n", "2", "3", "12", "/mnt"])
            .unwrap();
        assert_eq!(matches.get_one::<u32>("part-num"), Some(&2));
    }

    #[test]
    fn cli_invalid() {
        for args in [
            // Partition 0 used to mount partition 1
            &["usbsas-fuse-mount", "-n", "0", "3", "12", "/mnt"][..],
            &["usbsas-fuse-mount", "0", "12", "/mnt"],
            &["usbsas-fuse-mount", "3", "0", "/mnt"],
            &["usbsas-fuse-mount", "3", "12"],
        ] {
            assert!(cli().try_get_matches_from(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn entry_names() {
        assert_eq!(entry_name("", "/a.txt"), Some("a.txt"));
        assert_eq!(entry_name("/dir", "/dir/a.txt"), Some("a.txt"));
        assert_eq!(entry_name("/dir/sub", "/dir/sub/é b"), Some("é b"));
        for (dir, path) in [
            // Not a direct child
            ("/dir", "/dirx/a"),
            ("/dir", "/other/a"),
            ("/dir", "a"),
            ("", "a"),
            // Invalid names
            ("/dir", "/dir/"),
            ("/dir", "/dir"),
            ("/dir", "/dir/."),
            ("/dir", "/dir/.."),
            ("", "/.."),
            ("/dir", "/dir/a/b"),
            ("/dir", "/dir//a"),
            ("/dir", "/dir/a\0b"),
        ] {
            assert_eq!(entry_name(dir, path), None, "{dir:?} {path:?}");
        }
    }

    #[test]
    fn read_lengths() {
        // The kernel reads whole pages: used to fail on every small file
        assert_eq!(read_len(6, 0, 4096), 6);
        assert_eq!(read_len(10_000, 8192, 4096), 1808);
        assert_eq!(read_len(10_000, 0, 4096), 4096);
        assert_eq!(read_len(8192, 4096, 4096), 4096);
        // At or past the end
        assert_eq!(read_len(6, 6, 4096), 0);
        assert_eq!(read_len(6, 100, 4096), 0);
        assert_eq!(read_len(0, 0, 4096), 0);
        assert_eq!(read_len(u64::MAX, u64::MAX - 1, u32::MAX), 1);
        assert_eq!(read_len(10, 0, 0), 0);
    }
}
