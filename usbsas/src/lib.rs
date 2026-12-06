//! usbsas server, the parent process orchestrating every other usbsas process.
//!
//! The server is implemented as a state machine (see [`states`]): each state
//! handles requests from the client and drives the children (see
//! [`children`]) accordingly. This module contains the bookkeeping of a
//! transfer and the generation of its report.

#![forbid(unsafe_code)]

pub mod children;
pub mod socket;
use crate::children::Children;
pub mod filter;
pub mod states;

use std::{
    collections::{BTreeMap, HashMap},
    fs,
};
use usbsas_proto::common::{
    AnalyzeReport, FileInfoReport, FileType, FsType, TransferReport, UsbDevice, device::Device,
};

/// Available devices (USB, network, local directories, command), indexed by
/// their id.
type Devices = HashMap<u64, Device>;

/// Files of a transfer.
#[derive(Debug, Clone, Default)]
struct TransferFiles {
    /// Files and directories to transfer, indexed by path
    files: BTreeMap<String, FileInfo>,
    /// Paths excluded by the configured filters
    filtered: Vec<String>,
    /// Paths that couldn't be read
    errors: Vec<String>,
    /// Directories at the maximum depth whose content was skipped (or paths
    /// deeper than the maximum depth)
    depth_exceeded: Vec<String>,
}

impl TransferFiles {
    fn new() -> Self {
        TransferFiles {
            files: BTreeMap::new(),
            filtered: Vec::new(),
            errors: Vec::new(),
            depth_exceeded: Vec::new(),
        }
    }

    fn add(&mut self, path: &str, fi: FileInfo) {
        self.files.insert(path.to_string(), fi);
    }

    /// Whether `path` was already processed (added, filtered or in error).
    fn contains(&self, path: &str) -> bool {
        self.files.contains_key(path)
            || self.errors.contains(&path.to_string())
            || self.filtered.contains(&path.to_string())
            || self.depth_exceeded.contains(&path.to_string())
    }

    fn iter(&self) -> std::collections::btree_map::Iter<'_, std::string::String, FileInfo> {
        self.files.iter()
    }

    /// Mark a file as failed during the transfer.
    fn set_error(&mut self, path: &str) {
        if let Some(fileinfo) = self.files.get_mut(path) {
            fileinfo.status = FileStatus::Error;
        }
    }
}

/// Depth of a path
fn path_depth(path: &str) -> usize {
    path.split('/').filter(|part| !part.is_empty()).count()
}

/// Name of a file type, for logs. `ftype` is the raw protobuf value, which may
/// be out of range when it comes from a child.
fn ftype_name(ftype: i32) -> &'static str {
    match FileType::try_from(ftype) {
        Ok(FileType::Regular) => "regular file",
        Ok(FileType::Directory) => "directory",
        Ok(FileType::Other) => "other (symlink, device...)",
        Ok(FileType::Metadata) => "metadata",
        Err(_) => "unknown",
    }
}

/// Metadata of a file of the transfer.
#[derive(Debug, Clone)]
pub struct FileInfo {
    size: u64,
    ftype: FileType,
    timestamp: i64,
    status: FileStatus,
    /// SHA-256 of the file content (hex), computed when read from the source
    cksum: Option<String>,
}

impl From<&usbsas_proto::common::FileInfo> for FileInfo {
    fn from(fi: &usbsas_proto::common::FileInfo) -> Self {
        Self {
            size: fi.size,
            timestamp: fi.timestamp,
            status: FileStatus::Unknown,
            ftype: FileType::try_from(fi.ftype).unwrap_or(FileType::Other),
            cksum: None,
        }
    }
}

impl From<&usbsas_proto::files::ResponseGetAttr> for FileInfo {
    fn from(attrs: &usbsas_proto::files::ResponseGetAttr) -> Self {
        Self {
            size: attrs.size,
            timestamp: attrs.timestamp,
            status: FileStatus::Unknown,
            ftype: FileType::try_from(attrs.ftype).unwrap_or(FileType::Other),
            cksum: None,
        }
    }
}

/// Status of a file, updated by the analysis and the copy.
#[derive(Debug, Clone, PartialEq)]
enum FileStatus {
    /// Not analyzed
    Unknown,
    /// Analyzed and clean
    Clean,
    /// Analyzed and dirty, won't be copied
    Dirty,
    /// Couldn't be copied
    Error,
}

/// A file transfer in progress, passed from state to state.
#[derive(Debug)]
struct Transfer {
    src: Device,
    dst: Device,
    userid: String,
    /// File system to create on a USB destination
    outfstype: Option<FsType>,
    /// Maximum size of the files that can be written on the destination
    max_dst_size: Option<u64>,
    /// Total size of the selected files (minus dirty ones after analysis)
    selected_size: Option<u64>,
    /// Whether files must be analyzed before being written
    analyze: bool,
    files: TransferFiles,
    analyze_report: Option<AnalyzeReport>,
}

impl Transfer {
    /// Build the report of this transfer with the given status.
    fn to_report(&self, status: &str) -> TransferReport {
        report(
            "usbsas_transfer",
            status,
            Some(self.userid.clone()),
            Some(&self.src),
            Some(&self.dst),
            Some(&self.files),
            self.analyze_report.clone(),
        )
    }
}

/// Build a report.
///
/// Only regular files that are neither dirty nor in error are listed in
/// `file_names` / `files_info`; dirty files are listed in `rejected`.
fn report(
    title: &str,
    status: &str,
    user: Option<String>,
    source: Option<&Device>,
    destination: Option<&Device>,
    transfer_files: Option<&TransferFiles>,
    analyzereport: Option<AnalyzeReport>,
) -> TransferReport {
    let (hostname, time, datetime) = report_infos();
    let transfer_id = usbsas_utils::session::session_id()
        .unwrap_or("0")
        .to_string();
    let mut files_info: BTreeMap<String, FileInfoReport> = BTreeMap::new();
    let mut file_names = Vec::new();
    let (errors, filtered, rejected, depth_exceeded) = if let Some(tfiles) = transfer_files {
        tfiles
            .files
            .iter()
            .filter(|(_, fi)| {
                fi.ftype == FileType::Regular
                    && (fi.status != FileStatus::Dirty && fi.status != FileStatus::Error)
            })
            .for_each(|(path, fi)| {
                file_names.push(path.to_string());
                let _ = files_info.insert(
                    path.to_string(),
                    FileInfoReport {
                        size: fi.size,
                        timestamp: fi.timestamp,
                        sha256: fi.cksum.clone(),
                    },
                );
            });
        let mut errors = tfiles.errors.clone();
        errors.extend_from_slice(
            &tfiles
                .files
                .iter()
                .filter_map(|(path, fi)| {
                    if fi.status == FileStatus::Error {
                        Some(path.to_string())
                    } else {
                        None
                    }
                })
                .collect::<Vec<String>>(),
        );
        (
            errors,
            tfiles.filtered.clone(),
            tfiles
                .files
                .iter()
                .filter_map(|(path, fi)| {
                    if fi.status == FileStatus::Dirty {
                        Some(path.trim_start_matches('/').into())
                    } else {
                        None
                    }
                })
                .collect(),
            tfiles.depth_exceeded.clone(),
        )
    } else {
        (vec![], vec![], vec![], vec![])
    };
    TransferReport {
        title: format!("{title}_{datetime}_{transfer_id}"),
        datetime,
        hostname,
        timestamp: time.unix_timestamp(),
        transfer_id,
        status: status.into(),
        user,
        source: source.map(|x| x.into()),
        destination: destination.map(|x| x.into()),
        files_info,
        file_names,
        errors,
        filtered,
        rejected,
        analyzereport,
        depth_exceeded,
    }
}

/// Report of a disk image.
fn report_diskimg(device: UsbDevice) -> TransferReport {
    crate::report(
        "diskimg",
        "success",
        None,
        None,
        Some(&Device::Usb(device)),
        None,
        None,
    )
}

/// Report of a wipe.
fn report_wipe(device: UsbDevice) -> TransferReport {
    crate::report(
        "wipe",
        "success",
        None,
        Some(&Device::Usb(device)),
        None,
        None,
        None,
    )
}

/// Hostname, current time and its formatted version (`YYYYMMDDhhmmssms`),
/// used in reports.
fn report_infos() -> (String, time::OffsetDateTime, String) {
    #[cfg(not(feature = "integration-tests"))]
    let (hostname, time) = {
        let name = match nix::sys::utsname::uname() {
            Ok(utsname) => utsname.nodename().to_string_lossy().to_string(),
            _ => "unknown-usbsas".into(),
        };
        (name, time::OffsetDateTime::now_utc())
    };
    // Fixed values to keep a deterministic filesystem hash
    #[cfg(feature = "integration-tests")]
    let (hostname, time) = (
        "unknown-usbsas".into(),
        time::macros::datetime!(2020-01-01 0:00 UTC),
    );
    let datetime = format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}{:03}",
        time.year(),
        time.month() as u8,
        time.day(),
        time.hour(),
        time.minute(),
        time.second(),
        time.millisecond()
    );
    (hostname, time, datetime)
}

/// Working files of the session, removed on drop (unless `keep`). The socket is
/// always removed.
#[derive(Clone)]
pub struct TmpFiles {
    pub tar_path: String,
    pub clean_tar_path: String,
    pub fs_path: String,
    pub keep: bool,
}

impl Drop for TmpFiles {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.tar_path);
            let _ = fs::remove_file(&self.clean_tar_path);
            let _ = fs::remove_file(&self.fs_path);
        }
    }
}

/// Whether `name` is a working file of a session (`usbsas_<id>.tar`,
/// `usbsas_<id>_clean.tar` or `usbsas_<id>.img`). Disk images made from the
/// client (`usbsas_imgdisk_<id>.img`) are not working files.
fn is_tmp_file_name(name: &str) -> bool {
    match name.strip_prefix("usbsas_") {
        Some(rest) => {
            !rest.starts_with("imgdisk_")
                && [".tar", ".img"]
                    .iter()
                    .any(|ext| rest.len() > ext.len() && rest.ends_with(ext))
        }
        None => false,
    }
}

/// Remove the working files left in `out_dir` by previous sessions that
/// couldn't remove them (killed before [`TmpFiles`] was dropped). Only regular
/// files directly in `out_dir` are removed. Returns the removed paths.
pub fn remove_stale_tmp_files(out_dir: &str) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut removed = Vec::new();
    for entry in fs::read_dir(out_dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        // file_type() doesn't follow symlinks
        if !is_tmp_file_name(&name) || !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        match fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(err) => log::warn!("couldn't remove {}: {err}", path.display()),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::{FileInfo, FileStatus, TransferFiles, path_depth, report};
    use usbsas_proto::common::{FileType, UsbDevice, device::Device};

    fn file(ftype: FileType, size: u64, status: FileStatus, cksum: Option<&str>) -> FileInfo {
        FileInfo {
            size,
            ftype,
            timestamp: 42,
            status,
            cksum: cksum.map(String::from),
        }
    }

    #[test]
    fn transfer_files() {
        let mut files = TransferFiles::new();
        files.add("/a", file(FileType::Regular, 1, FileStatus::Unknown, None));
        files.errors.push("/b".into());
        files.filtered.push("/c".into());
        files.depth_exceeded.push("/d".into());
        for path in ["/a", "/b", "/c", "/d"] {
            assert!(files.contains(path), "{path}");
        }
        assert!(!files.contains("/e"));
        assert!(!files.contains("a"));

        files.set_error("/a");
        assert_eq!(files.files["/a"].status, FileStatus::Error);
        // not added
        files.set_error("/e");
        assert!(!files.contains("/e"));
    }

    #[test]
    fn report_files() {
        let mut files = TransferFiles::new();
        for (path, ftype, status, cksum) in [
            ("/dir", FileType::Directory, FileStatus::Unknown, None),
            (
                "/dir/copied",
                FileType::Regular,
                FileStatus::Unknown,
                Some("aa"),
            ),
            ("/clean", FileType::Regular, FileStatus::Clean, Some("bb")),
            (
                "/dir/dirty",
                FileType::Regular,
                FileStatus::Dirty,
                Some("cc"),
            ),
            ("/failed", FileType::Regular, FileStatus::Error, None),
            ("/link", FileType::Other, FileStatus::Unknown, None),
        ] {
            files.add(path, file(ftype, 10, status, cksum));
        }
        files.errors.push("/unreadable".into());
        files.filtered.push("/__MACOSX".into());
        files.depth_exceeded.push("/deep".into());

        let report = report(
            "usbsas_transfer",
            "success",
            Some("user".into()),
            None,
            None,
            Some(&files),
            None,
        );
        assert!(report.title.starts_with("usbsas_transfer_"));
        assert!(report.title.ends_with(&format!("_{}", report.transfer_id)));
        assert_eq!(report.status, "success");
        assert_eq!(report.user.as_deref(), Some("user"));
        // regular files, neither dirty nor in error
        assert_eq!(report.file_names, ["/clean", "/dir/copied"]);
        assert_eq!(
            report.files_info.keys().collect::<Vec<_>>(),
            ["/clean", "/dir/copied"]
        );
        let info = &report.files_info["/dir/copied"];
        assert_eq!((info.size, info.timestamp), (10, 42));
        assert_eq!(info.sha256.as_deref(), Some("aa"));
        assert_eq!(report.rejected, ["dir/dirty"]);
        assert_eq!(report.errors, ["/unreadable", "/failed"]);
        assert_eq!(report.filtered, ["/__MACOSX"]);
        assert_eq!(report.depth_exceeded, ["/deep"]);

        // without files
        let empty = super::report("t", "error", None, None, None, None, None);
        assert!(empty.file_names.is_empty() && empty.errors.is_empty());
    }

    #[test]
    fn report_devices() {
        let device = UsbDevice {
            manufacturer: "vendor".into(),
            ..Default::default()
        };
        let wipe = super::report_wipe(device.clone());
        assert!(wipe.title.starts_with("wipe_"));
        assert!(wipe.source.is_some() && wipe.destination.is_none());
        let img = super::report_diskimg(device.clone());
        assert!(img.title.starts_with("diskimg_"));
        assert!(img.source.is_none() && img.destination.is_some());
        let transfer = report(
            "t",
            "success",
            None,
            Some(&Device::Usb(device.clone())),
            Some(&Device::Usb(device)),
            None,
            None,
        );
        assert!(transfer.source.is_some() && transfer.destination.is_some());
    }

    #[test]
    fn ftype_names() {
        use super::ftype_name;
        assert_eq!(ftype_name(FileType::Regular.into()), "regular file");
        assert_eq!(ftype_name(FileType::Directory.into()), "directory");
        assert_eq!(
            ftype_name(FileType::Other.into()),
            "other (symlink, device...)"
        );
        assert_eq!(ftype_name(FileType::Metadata.into()), "metadata");
        assert_eq!(ftype_name(42), "unknown");
        assert_eq!(ftype_name(-1), "unknown");
    }

    #[test]
    fn depth() {
        assert_eq!(path_depth("/"), 0);
        assert_eq!(path_depth(""), 0);
        assert_eq!(path_depth("/a"), 1);
        assert_eq!(path_depth("/a/b/c.txt"), 3);
        assert_eq!(path_depth("a/b/"), 2);
        assert_eq!(path_depth("//a//b"), 2);
    }

    #[test]
    fn tmp_file_names() {
        use super::is_tmp_file_name;
        for name in [
            "usbsas_0123abcd.tar",
            "usbsas_0123abcd_clean.tar",
            "usbsas_0123abcd.img",
            "usbsas_integration-tests.img",
        ] {
            assert!(is_tmp_file_name(name), "{name}");
        }
        for name in [
            "usbsas_imgdisk_0123abcd.img",
            "usbsas_.tar",
            "usbsas_.img",
            "usbsas.tar",
            "device_image_abcdef.bin",
            "usbsas_0123abcd.tar.gz",
            "report_usbsas_0123abcd.tar",
            "usbsas_0123abcd.json",
        ] {
            assert!(!is_tmp_file_name(name), "{name}");
        }
    }

    #[test]
    fn remove_stale_tmp_files() {
        let dir = std::env::temp_dir().join(format!("usbsas-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("usbsas_sub.tar")).unwrap();
        let stale = ["usbsas_a.tar", "usbsas_a_clean.tar", "usbsas_a.img"];
        let kept = ["usbsas_imgdisk_a.img", "device_image_a.bin", "other.tar"];
        for name in stale.iter().chain(kept.iter()) {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        // symlink to a file that would be kept: neither is removed
        std::os::unix::fs::symlink(dir.join("other.tar"), dir.join("usbsas_link.tar")).unwrap();

        let mut removed = super::remove_stale_tmp_files(dir.to_str().unwrap()).unwrap();
        removed.sort();
        let mut expected: Vec<_> = stale.iter().map(|name| dir.join(name)).collect();
        expected.sort();
        assert_eq!(removed, expected);
        for name in kept.iter().chain(&["usbsas_sub.tar", "usbsas_link.tar"]) {
            assert!(dir.join(name).symlink_metadata().is_ok(), "{name}");
        }

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(super::remove_stale_tmp_files(dir.to_str().unwrap()).is_err());
    }
}
