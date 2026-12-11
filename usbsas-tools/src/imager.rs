//! Make an image of a USB mass storage device (like dd) with usbsas.

use clap::{Arg, Command};
use std::{
    fs,
    io::{self, IsTerminal, Write},
    os::unix::{fs::OpenOptionsExt, io::AsRawFd},
    path::{self, PathBuf},
};
use thiserror::Error;
use usbsas_comm::{ComRqScsi, ProtoReqScsi, SendRecv, ToFd};
use usbsas_config::{conf_parse, conf_read};
use usbsas_process::{ChildMngt, UsbsasChild, UsbsasChildSpawner};
use usbsas_proto as proto;
use usbsas_utils::READ_FILE_MAX_SIZE;

#[derive(Error, Debug)]
enum Error {
    #[error("io error: {0}")]
    IO(#[from] std::io::Error),
    #[error("int error: {0}")]
    Tryfromint(#[from] std::num::TryFromIntError),
    #[error("{0}")]
    Arg(String),
    #[error("{0}")]
    Device(String),
    #[error("persist error: {0}")]
    Persist(#[from] tempfile::PersistError),
    #[error("sandbox: {0}")]
    Sandbox(#[from] usbsas_sandbox::Error),
    #[error("process: {0}")]
    Process(#[from] usbsas_process::Error),
    #[error("progress error: {0}")]
    Progress(#[from] indicatif::style::TemplateError),
}
type Result<T> = std::result::Result<T, Error>;

/// dev2scsi and the output.
struct Imager {
    dev2scsi: UsbsasChild<ComRqScsi>,
    writer: Box<dyn Write>,
    busnum: u32,
    devnum: u32,
}

impl Imager {
    /// Spawn dev2scsi and sandbox the tool. The output is `out_file`, or
    /// stdout if `None`.
    fn new(out_file: Option<fs::File>, busnum: u32, devnum: u32) -> Result<Self> {
        let mut pipes_read = vec![];
        let mut pipes_write = vec![];

        log::debug!("spawn dev2scsi ");
        let dev2scsi = UsbsasChildSpawner::new("usbsas-dev2scsi")
            .wait_on_startup()
            .spawn::<ComRqScsi>()?;
        pipes_read.push(dev2scsi.comm.input_fd());
        pipes_write.push(dev2scsi.comm.output_fd());

        let writer: Box<dyn Write> = if let Some(file) = out_file {
            pipes_write.push(file.as_raw_fd());
            Box::new(file)
        } else {
            pipes_write.push(1);
            Box::new(io::stdout())
        };

        usbsas_sandbox::imager::seccomp(pipes_read, pipes_write)?;

        Ok(Imager {
            dev2scsi,
            writer,
            busnum,
            devnum,
        })
    }

    /// Unlock dev2scsi with the device and copy all its sectors to the output.
    fn image_device(&mut self) -> Result<()> {
        // Unlock dev2scsi
        self.dev2scsi
            .unlock_with((u64::from(self.devnum) << 32) | u64::from(self.busnum))?;

        let rep: proto::scsi::Response = self.dev2scsi.comm.recv()?;
        let (dev_size, block_size) = match rep.msg {
            Some(proto::scsi::response::Msg::OpenDevice(rep)) => (rep.dev_size, rep.block_size),
            Some(proto::scsi::response::Msg::Error(err)) => {
                return Err(Error::Device(format!("Couldn't open device: {}", err.err)));
            }
            _ => return Err(Error::Device("Couldn't open device".to_string())),
        };

        // Shiny progress bar
        let pb = indicatif::ProgressBar::new(dev_size);
        pb.set_style(
            indicatif::ProgressStyle::default_bar()
                .template("[{wide_bar}] {bytes}/{total_bytes} ({eta})")?
                .progress_chars("#>-"),
        );

        let dev2scsi = &mut self.dev2scsi;
        copy_device(
            dev_size,
            block_size,
            |offset, count| {
                Ok(dev2scsi
                    .comm
                    .readsectors(proto::scsi::RequestReadSectors { offset, count })?
                    .data)
            },
            &mut self.writer,
            |pos| pb.set_position(pos),
        )?;
        drop(pb);

        Ok(())
    }
}

impl Drop for Imager {
    // Properly end children
    fn drop(&mut self) {
        log::debug!("End children");
        if let Err(err) = self.dev2scsi.end() {
            log::error!("Couldn't end dev2scsi: {err}");
        }
    }
}

/// Copy a device of `dev_size` bytes to `writer`, `READ_FILE_MAX_SIZE` bytes
/// at most at a time. `read_sectors(offset, count)` reads `count` sectors of
/// `block_size` bytes at sector `offset`, `progress` gets the number of bytes
/// copied so far.
///
/// The geometry and the data come from dev2scsi, which talks to the device:
/// they are checked so that a wrong answer stops the copy instead of looping
/// forever or giving a truncated image.
fn copy_device(
    dev_size: u64,
    block_size: u64,
    mut read_sectors: impl FnMut(u64, u64) -> Result<Vec<u8>>,
    writer: &mut impl Write,
    mut progress: impl FnMut(u64),
) -> Result<()> {
    if block_size == 0 || block_size > READ_FILE_MAX_SIZE || !dev_size.is_multiple_of(block_size) {
        return Err(Error::Device(format!(
            "invalid device geometry: {dev_size} bytes, blocks of {block_size} bytes"
        )));
    }
    let sectors = dev_size / block_size;
    let max_count = READ_FILE_MAX_SIZE / block_size;
    let mut offset = 0;
    while offset < sectors {
        let count = max_count.min(sectors - offset);
        let data = read_sectors(offset, count)?;
        if data.len() as u64 != count * block_size {
            return Err(Error::Device(format!(
                "read {} bytes instead of {} at sector {offset}",
                data.len(),
                count * block_size
            )));
        }
        writer.write_all(&data)?;
        writer.flush()?;
        offset += count;
        progress(offset * block_size);
    }
    Ok(())
}

fn cli() -> Command {
    Command::new("usbsas-imager")
        .about("Clone a usb device (Mass Storage) with usbsas")
        .version("1.0")
        .arg(
            Arg::new("busnum")
                .value_name("BUSNUM")
                .requires("devnum")
                .value_parser(clap::value_parser!(u32).range(1..))
                .help("Bus number of the device to clone")
                .index(1)
                .num_args(1)
                .required(true),
        )
        .arg(
            Arg::new("devnum")
                .value_name("DEVNUM")
                .requires("busnum")
                .value_parser(clap::value_parser!(u32).range(1..))
                .help("Device number of the device to clone")
                .index(2)
                .num_args(1)
                .required(true),
        )
        .arg(
            clap::Arg::new("config")
                .short('c')
                .long("config")
                .help("Path of the configuration file")
                .num_args(1)
                .default_value(usbsas_utils::USBSAS_CONFIG)
                .required(false),
        )
        .arg(
            Arg::new("output")
                .short('o')
                .long("output")
                .value_name("FILE")
                .help("Path of the output file")
                .conflicts_with("stdout")
                .num_args(1),
        )
        .arg(
            Arg::new("stdout")
                .short('O')
                .long("stdout")
                .help("Output to stdout (not a terminal)")
                .conflicts_with("output")
                .action(clap::ArgAction::SetTrue),
        )
}

fn main() -> Result<()> {
    env_logger::builder().format_timestamp(None).init();
    let matches = cli().get_matches();

    let config_path = matches.get_one::<String>("config").unwrap();
    // The image may hold confidential data: only readable by its owner, as
    // the temporary file below
    let (writer, out_path) = if let Some(path) = matches.get_one::<String>("output") {
        match fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
        {
            Ok(file) => (Some(file), Some(PathBuf::from(path))),
            Err(err) => {
                log::error!("Couldn't create file {path}: {err}");
                return Err(err.into());
            }
        }
    } else if matches.get_flag("stdout") {
        if io::stdout().is_terminal() {
            return Err(Error::Arg(
                "stdout is a terminal, redirect it to write the image".to_string(),
            ));
        }
        (None, None)
    } else {
        let config = conf_parse(&conf_read(config_path)?)?;
        let out_dir = path::Path::new(&config.out_directory);
        let (out_file, out_path) = tempfile::Builder::new()
            .prefix("device_image_")
            .suffix(".bin")
            .rand_bytes(6)
            .tempfile_in(out_dir)?
            .keep()?;
        eprintln!("Cloning to {}", out_path.display());
        (Some(out_file), Some(out_path))
    };

    let (busnum, devnum) = match (
        matches.get_one::<u32>("busnum"),
        matches.get_one::<u32>("devnum"),
    ) {
        (Some(busnum), Some(devnum)) => (busnum.to_owned(), devnum.to_owned()),
        _ => {
            return Err(Error::Arg(
                "Must specify both busnum and devnum".to_string(),
            ));
        }
    };

    if let Err(err) =
        Imager::new(writer, busnum, devnum).and_then(|mut imager| imager.image_device())
    {
        if let Some(out_path) = out_path {
            eprintln!("Image {} is incomplete", out_path.display());
        }
        return Err(err);
    }

    eprintln!("Device cloned successfully");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Device of `sectors` sectors of `block_size` bytes, each byte being its
    /// sector number (mod 256), with the reads it got.
    struct FakeDevice {
        block_size: u64,
        sectors: u64,
        reads: Vec<(u64, u64)>,
    }

    impl FakeDevice {
        fn new(block_size: u64, sectors: u64) -> Self {
            FakeDevice {
                block_size,
                sectors,
                reads: vec![],
            }
        }

        fn image(&self) -> Vec<u8> {
            (0..self.sectors)
                .flat_map(|sector| vec![sector as u8; self.block_size as usize])
                .collect()
        }

        fn read(&mut self, offset: u64, count: u64) -> Result<Vec<u8>> {
            self.reads.push((offset, count));
            assert!(offset + count <= self.sectors, "read out of device");
            Ok((offset..offset + count)
                .flat_map(|sector| vec![sector as u8; self.block_size as usize])
                .collect())
        }
    }

    /// Copy `dev`, returns the image and the progress positions.
    fn copy(dev: &mut FakeDevice) -> Result<(Vec<u8>, Vec<u64>)> {
        let (dev_size, block_size) = (dev.sectors * dev.block_size, dev.block_size);
        let mut out = vec![];
        let mut positions = vec![];
        copy_device(
            dev_size,
            block_size,
            |offset, count| dev.read(offset, count),
            &mut out,
            |pos| positions.push(pos),
        )?;
        Ok((out, positions))
    }

    #[test]
    fn copy_small() {
        let mut dev = FakeDevice::new(512, 10);
        let (out, positions) = copy(&mut dev).unwrap();
        assert_eq!(out, dev.image());
        assert_eq!(dev.reads, [(0, 10)]);
        assert_eq!(positions, [5120]);
    }

    #[test]
    fn copy_chunks() {
        for block_size in [512, 4096] {
            let max = READ_FILE_MAX_SIZE / block_size;
            // Exactly 2 chunks, then 2 chunks and one sector
            for sectors in [2 * max, 2 * max + 1] {
                let mut dev = FakeDevice::new(block_size, sectors);
                let (out, positions) = copy(&mut dev).unwrap();
                assert!(out == dev.image(), "{block_size} {sectors}");
                let mut expected = vec![(0, max), (max, max)];
                if sectors > 2 * max {
                    expected.push((2 * max, 1));
                }
                assert_eq!(dev.reads, expected);
                assert_eq!(positions.last(), Some(&(sectors * block_size)));
            }
        }
    }

    #[test]
    fn copy_empty() {
        let mut dev = FakeDevice::new(512, 0);
        let (out, positions) = copy(&mut dev).unwrap();
        assert!(out.is_empty() && positions.is_empty() && dev.reads.is_empty());
    }

    #[test]
    fn invalid_geometry() {
        for (dev_size, block_size) in [
            (5120, 0),
            (0, 0),
            // Not a whole number of sectors: used to loop forever
            (5121, 512),
            (100, 512),
            // Larger than a read: used to loop forever
            (2 * (READ_FILE_MAX_SIZE + 1), READ_FILE_MAX_SIZE + 1),
        ] {
            let mut out = vec![];
            let err = copy_device(
                dev_size,
                block_size,
                |_, _| panic!("no read expected"),
                &mut out,
                |_| (),
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::Device(_)),
                "{dev_size} {block_size}: {err}"
            );
        }
    }

    #[test]
    fn wrong_read_size() {
        for delta in [-1i64, 1, -512] {
            let mut out = vec![];
            let err = copy_device(
                5120,
                512,
                |_, count| Ok(vec![0; (count as i64 * 512 + delta) as usize]),
                &mut out,
                |_| (),
            )
            .unwrap_err();
            assert!(matches!(err, Error::Device(_)), "{delta}: {err}");
            // Nothing written from the bad read
            assert!(out.is_empty());
        }
    }

    #[test]
    fn read_error() {
        let mut out = vec![];
        let err = copy_device(
            5120,
            512,
            |_, _| Err(io::Error::other("usb error").into()),
            &mut out,
            |_| (),
        )
        .unwrap_err();
        assert!(matches!(err, Error::IO(_)));
    }

    #[test]
    fn cli_valid() {
        cli().debug_assert();
        let matches = cli()
            .try_get_matches_from(["usbsas-imager", "-o", "out.bin", "3", "12"])
            .unwrap();
        assert_eq!(matches.get_one::<u32>("busnum"), Some(&3));
        assert_eq!(matches.get_one::<u32>("devnum"), Some(&12));
        assert_eq!(
            matches.get_one::<String>("output").map(String::as_str),
            Some("out.bin")
        );
    }

    #[test]
    fn cli_invalid() {
        for args in [
            // 0 0 resets dev2scsi, which never answers: used to hang
            &["usbsas-imager", "0", "0"][..],
            &["usbsas-imager", "0", "5"],
            &["usbsas-imager", "1", "0"],
            &["usbsas-imager", "-1", "5"],
            &["usbsas-imager", "1"],
            &["usbsas-imager", "-o", "out.bin", "-O", "1", "2"],
        ] {
            assert!(cli().try_get_matches_from(args).is_err(), "{args:?}");
        }
    }
}
