//! Write a filesystem on a USB mass storage device (like dd) with usbsas.

use clap::{Arg, Command};
use std::{
    fs::{self, File},
    io::{self, SeekFrom, prelude::*},
    os::unix::io::AsRawFd,
    path::Path,
};
use thiserror::Error;
use usbsas_comm::{ComRqFs2Dev, ProtoReqFs2Dev, SendRecv, ToFd};
use usbsas_process::{ChildMngt, UsbsasChild, UsbsasChildSpawner};
use usbsas_proto as proto;
use usbsas_utils::SECTOR_SIZE;

#[derive(Error, Debug)]
enum Error {
    #[error("io error: {0}")]
    IO(#[from] std::io::Error),
    #[error("{0}")]
    Arg(String),
    #[error("{0}")]
    Write(String),
    #[error("sandbox: {0}")]
    Sandbox(#[from] usbsas_sandbox::Error),
    #[error("process: {0}")]
    Process(#[from] usbsas_process::Error),
    #[error("Bad Request")]
    BadRequest,
    #[error("aborted, nothing was written")]
    Aborted,
    #[error("progress error: {0}")]
    Progress(#[from] indicatif::style::TemplateError),
}
type Result<T> = std::result::Result<T, Error>;

/// Bytes of bit vector sent to fs2dev in one message (10 Mi sectors).
const BITVEC_CHUNK_SIZE: usize = 10 * 1024 * 1024 / 8;

/// USB devices in sysfs.
const SYSFS_USB_DEVICES: &str = "/sys/bus/usb/devices";

/// fs2dev and the image to write.
struct FsWriter {
    fs2dev: UsbsasChild<ComRqFs2Dev>,
    fs: File,
    fs_path: String,
    busnum: u32,
    devnum: u32,
    /// Description of the device to show before writing, `None` to write
    /// without asking
    confirm_with: Option<String>,
}

impl FsWriter {
    /// Spawn fs2dev, sandbox the tool and unlock fs2dev with the device.
    /// Unless `yes`, ask for confirmation before writing.
    fn new(fs_path: String, busnum: u32, devnum: u32, yes: bool) -> Result<Self> {
        let fs = File::open(&fs_path)?;
        // Read before the sandbox
        let confirm_with = (!yes).then(|| {
            device_description(Path::new(SYSFS_USB_DEVICES), busnum, devnum)
                .unwrap_or_else(|| "unknown device".to_string())
        });
        let mut fs2dev = UsbsasChildSpawner::new("usbsas-fs2dev")
            .arg(&fs_path)
            .wait_on_startup()
            .spawn::<ComRqFs2Dev>()?;

        usbsas_sandbox::fswriter::seccomp(
            fs.as_raw_fd(),
            fs2dev.comm.input_fd(),
            fs2dev.comm.output_fd(),
        )?;

        // unlock fs2dev with busnum / devnum
        fs2dev.unlock_with((u64::from(devnum) << 32) | u64::from(busnum))?;

        Ok(Self {
            fs2dev,
            fs,
            fs_path,
            busnum,
            devnum,
            confirm_with,
        })
    }

    /// Check the image fits on the device and write all its sectors.
    fn write_fs(&mut self) -> Result<()> {
        // check fs size doesn't exceed dev size
        let fs_size = self.fs.seek(SeekFrom::End(0))?;
        self.fs.rewind()?;
        let dev_size = self
            .fs2dev
            .comm
            .devsize(proto::fs2dev::RequestDevSize {})?
            .size;
        check_sizes(fs_size, dev_size)?;
        if let Some(description) = &self.confirm_with {
            eprintln!(
                "Device {}-{}: {description}, {}",
                self.busnum,
                self.devnum,
                indicatif::HumanBytes(dev_size)
            );
            let question = format!(
                "All the data on this device will be lost. Write '{}' ({}) on it?",
                self.fs_path,
                indicatif::HumanBytes(fs_size)
            );
            if !confirm(&mut io::stdin().lock(), &question)? {
                return Err(Error::Aborted);
            }
        }
        eprintln!(
            "Writing fs '{}' on device BUS {} DEV {}",
            self.fs_path, self.busnum, self.devnum
        );

        // Send 'full' bitvec to write the whole filesystem
        let bitvec = full_bitvec(fs_size / SECTOR_SIZE);
        let mut chunks = bitvec.chunks(BITVEC_CHUNK_SIZE).peekable();
        while let Some(chunk) = chunks.next() {
            self.fs2dev
                .comm
                .loadbitvec(proto::fs2dev::RequestLoadBitVec {
                    chunk: chunk.to_vec(),
                    last: chunks.peek().is_none(),
                })?;
        }

        // start copy with shiny progress bar
        use proto::fs2dev::response::Msg;
        self.fs2dev.comm.writefs(proto::fs2dev::RequestWriteFs {})?;
        let pb = indicatif::ProgressBar::new(fs_size);
        pb.set_style(
            indicatif::ProgressStyle::default_bar()
                .template("[{wide_bar}] {bytes}/{total_bytes} ({eta})")?
                .progress_chars("#>-"),
        );

        loop {
            let rep: proto::fs2dev::Response = self.fs2dev.comm.recv()?;
            match rep.msg.ok_or(Error::BadRequest)? {
                Msg::Status(status) => {
                    pb.set_position(status.current);
                    if status.done {
                        break;
                    }
                }
                Msg::Error(msg) => return Err(Error::Write(msg.err)),
                _ => return Err(Error::Write("bad resp from fs2dev".to_string())),
            }
        }

        eprintln!("Filesystem written successfully");

        Ok(())
    }
}

impl Drop for FsWriter {
    fn drop(&mut self) {
        if let Err(err) = self.fs2dev.end() {
            log::error!("Couldn't end fs2dev: {err}");
        }
    }
}

/// Check that an image of `fs_size` bytes can be written on a device of
/// `dev_size` bytes.
fn check_sizes(fs_size: u64, dev_size: u64) -> Result<()> {
    if fs_size == 0 {
        return Err(Error::Write("the filesystem is empty".to_string()));
    }
    if !fs_size.is_multiple_of(SECTOR_SIZE) {
        return Err(Error::Write(format!(
            "fs size ({fs_size}) % sector size ({SECTOR_SIZE}) != 0"
        )));
    }
    if fs_size > dev_size {
        return Err(Error::Write(format!(
            "filesystem size ({fs_size}) > device size ({dev_size}), aborting"
        )));
    }
    Ok(())
}

/// Bit vector of `sectors` sectors, all to write: bytes with the first sector
/// in the least significant bit, as fs2dev reads them (`BitVec<u8, Lsb0>`).
/// The bits after the last sector are cleared, or fs2dev would write after the
/// image.
fn full_bitvec(sectors: u64) -> Vec<u8> {
    let mut bytes = vec![0xff; (sectors / 8) as usize];
    let rem = sectors % 8;
    if rem != 0 {
        bytes.push((1u8 << rem) - 1);
    }
    bytes
}

/// `s` without control characters, which could fool the terminal: device
/// strings are chosen by the device.
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Description of the USB device `busnum`-`devnum` from its sysfs directory in
/// `sysfs` (manufacturer, product, IDs and serial), `None` if not found.
fn device_description(sysfs: &Path, busnum: u32, devnum: u32) -> Option<String> {
    let attr = |dir: &Path, name: &str| {
        fs::read_to_string(dir.join(name))
            .ok()
            .map(|value| printable(value.trim_end_matches('\n')))
    };
    let number = |dir: &Path, name: &str| attr(dir, name)?.parse::<u32>().ok();
    let dir = fs::read_dir(sysfs)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|dir| {
            number(dir, "busnum") == Some(busnum) && number(dir, "devnum") == Some(devnum)
        })?;
    let mut name: Vec<String> = ["manufacturer", "product"]
        .iter()
        .filter_map(|a| attr(&dir, a))
        .collect();
    if name.is_empty() {
        name.push("unknown".to_string());
    }
    let id = |a| attr(&dir, a).unwrap_or_else(|| "????".to_string());
    Some(format!(
        "{} ({}:{}), serial: {}",
        name.join(" "),
        id("idVendor"),
        id("idProduct"),
        attr(&dir, "serial").unwrap_or_else(|| "none".to_string())
    ))
}

/// Ask `question` on stderr, true if the answer read from `input` is yes.
fn confirm(input: &mut impl BufRead, question: &str) -> Result<bool> {
    eprint!("{question} [y/N] ");
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

fn cli() -> Command {
    Command::new("usbsas-fswriter")
        .about("Write a filesystem (from file) on a USB device (Mass Storage) with usbsas")
        .version("1.0")
        .arg(
            Arg::new("filesystem")
                .value_name("FILE")
                .index(1)
                .help("Path of the input filesystem")
                .num_args(1)
                .required(true),
        )
        .arg(
            Arg::new("busnum")
                .value_name("BUSNUM")
                .requires("devnum")
                .value_parser(clap::value_parser!(u32).range(1..))
                .help("Bus number of the output device")
                .index(2)
                .num_args(1)
                .required(true),
        )
        .arg(
            Arg::new("devnum")
                .value_name("DEVNUM")
                .requires("busnum")
                .value_parser(clap::value_parser!(u32).range(1..))
                .help("Device number of the output device")
                .index(3)
                .num_args(1)
                .required(true),
        )
        .arg(
            Arg::new("yes")
                .short('y')
                .long("yes")
                .help("Write without asking for confirmation")
                .action(clap::ArgAction::SetTrue),
        )
}

fn main() -> Result<()> {
    env_logger::builder().format_timestamp(None).init();
    let matches = cli().get_matches();

    let (fs_path, busnum, devnum) = match (
        matches.get_one::<String>("filesystem"),
        matches.get_one::<u32>("busnum"),
        matches.get_one::<u32>("devnum"),
    ) {
        (Some(fs), Some(bn), Some(dn)) => (fs, bn, dn),
        _ => return Err(Error::Arg("missing arg".to_string())),
    };

    let mut fswriter = FsWriter::new(
        fs_path.to_owned(),
        busnum.to_owned(),
        devnum.to_owned(),
        matches.get_flag("yes"),
    )?;
    fswriter.write_fs()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert!(check_sizes(SECTOR_SIZE, SECTOR_SIZE).is_ok());
        assert!(check_sizes(8 * SECTOR_SIZE, 1 << 30).is_ok());
        for (fs_size, dev_size) in [
            // Empty: fs2dev refuses it with an unclear "Bad Request"
            (0, 1 << 30),
            (0, 0),
            (SECTOR_SIZE + 1, 1 << 30),
            (SECTOR_SIZE - 1, 1 << 30),
            (2 * SECTOR_SIZE, SECTOR_SIZE),
            (SECTOR_SIZE, 0),
        ] {
            assert!(
                matches!(check_sizes(fs_size, dev_size), Err(Error::Write(_))),
                "{fs_size} {dev_size}"
            );
        }
    }

    #[test]
    fn bitvec() {
        for sectors in 0..40u64 {
            let bytes = full_bitvec(sectors);
            assert_eq!(bytes.len() as u64, sectors.div_ceil(8), "{sectors}");
            for bit in 0..bytes.len() as u64 * 8 {
                let set = bytes[(bit / 8) as usize] & (1 << (bit % 8)) != 0;
                assert_eq!(set, bit < sectors, "{sectors} {bit}");
            }
        }
        assert_eq!(full_bitvec(1), [0x01]);
        assert_eq!(full_bitvec(8), [0xff]);
        assert_eq!(full_bitvec(11), [0xff, 0x07]);
        // Several messages
        let bytes = full_bitvec(BITVEC_CHUNK_SIZE as u64 * 8 * 2 + 3);
        let chunks: Vec<&[u8]> = bytes.chunks(BITVEC_CHUNK_SIZE).collect();
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[2], [0x07]);
    }

    #[test]
    fn printable_strings() {
        assert_eq!(printable("SanDisk Ultra é"), "SanDisk Ultra é");
        assert_eq!(printable("a\x1b[2Jb\r\n\u{9b}c\0"), "a?[2Jb???c?");
    }

    /// Fake sysfs with a root hub, a USB key and its interface.
    fn sysfs() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, attrs) in [
            (
                "usb1",
                &[
                    ("busnum", "1"),
                    ("devnum", "1"),
                    ("product", "xHCI Host Controller"),
                ][..],
            ),
            (
                "1-2",
                &[
                    ("busnum", "1"),
                    ("devnum", "12"),
                    ("manufacturer", "Kingston"),
                    ("product", "DataTraveler\x1b[2J 3.0"),
                    ("idVendor", "0951"),
                    ("idProduct", "1666"),
                    ("serial", "60A44C42"),
                ],
            ),
            ("1-2:1.0", &[("bInterfaceClass", "08")]),
            ("1-3", &[("busnum", "1"), ("devnum", "13")]),
        ] {
            let dev = dir.path().join(name);
            fs::create_dir(&dev).unwrap();
            for (attr, value) in attrs {
                fs::write(dev.join(attr), format!("{value}\n")).unwrap();
            }
        }
        dir
    }

    #[test]
    fn description() {
        let sysfs = sysfs();
        assert_eq!(
            device_description(sysfs.path(), 1, 12).as_deref(),
            Some("Kingston DataTraveler?[2J 3.0 (0951:1666), serial: 60A44C42")
        );
        assert_eq!(
            device_description(sysfs.path(), 1, 13).as_deref(),
            Some("unknown (????:????), serial: none")
        );
        assert_eq!(device_description(sysfs.path(), 1, 14), None);
        assert_eq!(device_description(sysfs.path(), 2, 12), None);
        assert_eq!(device_description(&sysfs.path().join("nope"), 1, 12), None);
    }

    #[test]
    fn confirmation() {
        for (answer, yes) in [
            ("y\n", true),
            ("yes\n", true),
            ("Y\n", true),
            (" YES \n", true),
            ("y", true),
            ("\n", false),
            ("", false),
            ("n\n", false),
            ("no\n", false),
            ("yess\n", false),
            ("o\n", false),
        ] {
            let mut input = io::Cursor::new(answer);
            assert_eq!(confirm(&mut input, "Write?").unwrap(), yes, "{answer:?}");
        }
    }

    #[test]
    fn cli_valid() {
        cli().debug_assert();
        let matches = cli()
            .try_get_matches_from(["usbsas-fswriter", "fs.img", "3", "12"])
            .unwrap();
        assert_eq!(
            matches.get_one::<String>("filesystem").map(String::as_str),
            Some("fs.img")
        );
        assert_eq!(matches.get_one::<u32>("busnum"), Some(&3));
        assert_eq!(matches.get_one::<u32>("devnum"), Some(&12));
        assert!(!matches.get_flag("yes"));
        for yes in ["-y", "--yes"] {
            let matches = cli()
                .try_get_matches_from(["usbsas-fswriter", yes, "fs.img", "3", "12"])
                .unwrap();
            assert!(matches.get_flag("yes"));
        }
    }

    #[test]
    fn cli_invalid() {
        for args in [
            // 0 0 resets fs2dev
            &["usbsas-fswriter", "fs.img", "0", "0"][..],
            &["usbsas-fswriter", "fs.img", "0", "5"],
            &["usbsas-fswriter", "fs.img", "1", "0"],
            &["usbsas-fswriter", "fs.img", "-1", "5"],
            &["usbsas-fswriter", "fs.img", "1"],
            &["usbsas-fswriter"],
        ] {
            assert!(cli().try_get_matches_from(args).is_err(), "{args:?}");
        }
    }
}
