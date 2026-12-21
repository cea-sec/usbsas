//! dev2scsi process of usbsas. It is responsible for opening the input USB
//! device, reading sectors from it and parsing its partition table.
//!
//! States: `Init` (wait for unlock value, open device, sandbox) -> `DevOpened`
//! (`Partitions`, `ReadSectors`) -> `PartitionsListed` (`ReadSectors`) -> `End`.

// Tests may only use `unsafe` where explicitly allowed (environment changes).
#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(test, deny(unsafe_code))]

pub mod partitions;

use byteorder::{ByteOrder, LittleEndian};
use log::{debug, error, trace};
use std::{io::prelude::*, os::unix::io::RawFd};
use thiserror::Error;
use usbsas_comm::{ComRpScsi, ProtoRespCommon, ProtoRespScsi};
use usbsas_proto as proto;
use usbsas_proto::scsi::request::Msg;
use usbsas_utils::MAX_PROTO_MESS_SIZE;
#[cfg(any(test, feature = "mock"))]
use {
    std::{env, fs::OpenOptions},
    usbsas_mock::mass_storage::MockMassStorage as MassStorage,
};
#[cfg(not(any(test, feature = "mock")))]
use {
    std::{fs::OpenOptions, os::unix::io::AsRawFd},
    usbsas_comm::ToFd,
    usbsas_mass_storage::{self, MassStorage},
};

/// Errors of this process.
#[derive(Error, Debug)]
pub enum Error {
    #[error("io error: {0}")]
    IO(#[from] std::io::Error),
    #[error("{0}")]
    Error(String),
    #[error("int error: {0}")]
    Tryfromint(#[from] std::num::TryFromIntError),
    #[error("sandbox error: {0}")]
    Sandbox(#[from] usbsas_sandbox::Error),
    #[error("partition error: {0}")]
    Partition(String),
    #[cfg(not(any(test, feature = "mock")))]
    #[error("mass storage: {0}")]
    MassStorage(#[from] usbsas_mass_storage::Error),
    #[error("var error: {0}")]
    VarError(#[from] std::env::VarError),
    #[error("Bad Request")]
    BadRequest,
    #[error("State error")]
    State,
}
/// Result type of this process.
pub type Result<T> = std::result::Result<T, Error>;

/// Max bytes read in one request: the response must fit in a message (with
/// room for the protobuf framing of the response).
const MAX_READ_SIZE: u64 = MAX_PROTO_MESS_SIZE - 64;
/// States of the process, see the module documentation.
enum State {
    Init(InitState),
    DevOpened(DevOpenedState),
    PartitionsListed(PartitionsListedState),
    WaitEnd(WaitEndState),
    End,
}

impl State {
    fn run(self, comm: &mut ComRpScsi) -> Result<Self> {
        match self {
            State::Init(s) => s.run(comm),
            State::DevOpened(s) => s.run(comm),
            State::PartitionsListed(s) => s.run(comm),
            State::WaitEnd(s) => s.run(comm),
            State::End => Err(Error::State),
        }
    }
}

struct InitState {}

struct DevOpenedState {
    usb_mass_storage: MassStorage,
}

struct PartitionsListedState {
    usb_mass_storage: MassStorage,
}

struct WaitEndState {}

/// Apply the seccomp filter: communication with the parent, and libusb on
/// `device_fd` if a device was opened.
#[cfg(not(any(test, feature = "mock")))]
fn sandbox(comm: &ComRpScsi, device_fd: Option<RawFd>) -> Result<()> {
    Ok(usbsas_sandbox::dev2scsi::seccomp(
        comm.input_fd(),
        comm.output_fd(),
        device_fd,
    )?)
}

#[cfg(any(test, feature = "mock"))]
fn sandbox(_: &ComRpScsi, _: Option<RawFd>) -> Result<()> {
    Ok(())
}

/// Open `/dev/bus/usb/BBB/DDD` and initialize the mass storage device. Returns
/// the device and its file descriptor, to allow it in the sandbox.
#[cfg(not(any(test, feature = "mock")))]
fn open_device(busnum: u32, devnum: u32) -> Result<(MassStorage, Option<RawFd>)> {
    let device_path = format!("/dev/bus/usb/{busnum:03}/{devnum:03}");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(device_path)?;
    let fd = file.as_raw_fd();
    Ok((MassStorage::from_opened_file(file)?, Some(fd)))
}

/// Open the file given by `USBSAS_MOCK_IN_DEV` as the device.
#[cfg(any(test, feature = "mock"))]
fn open_device(_: u32, _: u32) -> Result<(MassStorage, Option<RawFd>)> {
    let file = OpenOptions::new()
        .read(true)
        .write(false)
        .open(env::var("USBSAS_MOCK_IN_DEV")?)?;
    Ok((MassStorage::from_opened_file(file)?, None))
}

/// Check a read of `count` sectors at sector `offset`. Reads beyond the end of
/// the device or whose response wouldn't fit in a message are refused before
/// reading (or allocating) anything.
fn check_read(offset: u64, count: u64, block_size: u64, dev_size: u64) -> Result<()> {
    if count
        .checked_mul(block_size)
        .is_none_or(|len| len > MAX_READ_SIZE)
    {
        return Err(Error::Error(format!("read of too many sectors: {count}")));
    }
    if offset
        .checked_add(count)
        .is_none_or(|end| end > dev_size / block_size)
    {
        return Err(Error::Error(format!(
            "read out of device: {count} sectors at {offset}"
        )));
    }
    Ok(())
}

/// Read `count` sectors at sector `offset`, see [`check_read`].
fn read_sectors(ums: &mut MassStorage, offset: u64, count: u64) -> Result<Vec<u8>> {
    check_read(offset, count, ums.block_size.into(), ums.dev_size)?;
    Ok(ums.read_sectors(offset, count, ums.block_size as usize)?)
}

/// Answer a `ReadSectors` request, read errors are sent to the parent.
fn handle_read_sectors(
    ums: &mut MassStorage,
    comm: &mut ComRpScsi,
    req: proto::scsi::RequestReadSectors,
) -> Result<()> {
    match read_sectors(ums, req.offset, req.count) {
        Ok(data) => comm.readsectors(proto::scsi::ResponseReadSectors { data })?,
        Err(err) => {
            error!("{err}");
            comm.error(err)?;
        }
    }
    Ok(())
}

impl InitState {
    /// Wait for the bus and device numbers of the device (`0` to exit), open
    /// it, sandbox the process and send `ResponseOpenDevice`.
    fn run(self, comm: &mut ComRpScsi) -> Result<State> {
        let mut buf = [0u8; 8];
        if let Err(err) = comm.read_exact(&mut buf) {
            sandbox(comm, None)?;
            return Err(err.into());
        }

        let busnum = LittleEndian::read_u32(&buf[0..4]);
        let devnum = LittleEndian::read_u32(&buf[4..8]);

        debug!("unlocked, busnum: {busnum} devnum: {devnum}");

        // If the process is unlocked with 0-0, usbsas is resetting, go directly to the EndState
        if busnum == 0 && devnum == 0 {
            sandbox(comm, None)?;
            return Ok(State::WaitEnd(WaitEndState {}));
        }

        let (usb_mass_storage, device_fd) = match open_device(busnum, devnum) {
            Ok(dev) => dev,
            Err(err) => {
                error!("Error opening device: {err}, waiting end");
                sandbox(comm, None)?;
                comm.error(err)?;
                return Ok(State::WaitEnd(WaitEndState {}));
            }
        };

        sandbox(comm, device_fd)?;

        comm.opendevice(proto::scsi::ResponseOpenDevice {
            block_size: u64::from(usb_mass_storage.block_size),
            dev_size: usb_mass_storage.dev_size,
        })?;

        Ok(State::DevOpened(DevOpenedState { usb_mass_storage }))
    }
}

impl DevOpenedState {
    fn run(mut self, comm: &mut ComRpScsi) -> Result<State> {
        loop {
            match comm.recv_req()? {
                Msg::Partitions(_) => match self.partitions(comm) {
                    Ok(_) => break,
                    Err(err) => {
                        error!("{err}");
                        comm.error(err)?;
                    }
                },
                Msg::ReadSectors(req) => {
                    handle_read_sectors(&mut self.usb_mass_storage, comm, req)?
                }
                Msg::End(_) => {
                    comm.end()?;
                    return Ok(State::End);
                }
            }
        }
        Ok(State::PartitionsListed(PartitionsListedState {
            usb_mass_storage: self.usb_mass_storage,
        }))
    }

    fn partitions(&self, comm: &mut ComRpScsi) -> Result<()> {
        trace!("req partitions");
        let partitions = partitions::list(
            &self.usb_mass_storage,
            self.usb_mass_storage.block_size,
            self.usb_mass_storage.dev_size,
        )?;
        comm.partitions(proto::scsi::ResponsePartitions { partitions })?;
        Ok(())
    }
}

impl PartitionsListedState {
    fn run(mut self, comm: &mut ComRpScsi) -> Result<State> {
        loop {
            match comm.recv_req()? {
                Msg::ReadSectors(req) => {
                    handle_read_sectors(&mut self.usb_mass_storage, comm, req)?
                }
                Msg::End(_) => {
                    comm.end()?;
                    break;
                }
                Msg::Partitions(_) => {
                    error!("partitions already listed");
                    comm.error("unexpected request")?;
                }
            }
        }
        Ok(State::End)
    }
}

impl WaitEndState {
    fn run(self, comm: &mut ComRpScsi) -> Result<State> {
        trace!("wait end state");
        loop {
            match comm.recv_req()? {
                Msg::End(_) => {
                    comm.end()?;
                    break;
                }
                _ => {
                    error!("unexpected req");
                    comm.error("unexpected request")?;
                }
            }
        }
        Ok(State::End)
    }
}

/// Source device reader process.
pub struct Dev2Scsi {
    comm: ComRpScsi,
    state: State,
}

impl Dev2Scsi {
    /// New reader, the device is given at unlock.
    pub fn new(comm: ComRpScsi) -> Result<Self> {
        let state = State::Init(InitState {});
        Ok(Dev2Scsi { comm, state })
    }

    /// Run the process until it receives `End`. On error, the error is sent to
    /// the parent and the process waits for `End`.
    pub fn main_loop(self) -> Result<()> {
        let (mut comm, mut state) = (self.comm, self.state);
        loop {
            state = match state.run(&mut comm) {
                Ok(State::End) => break,
                Ok(state) => state,
                Err(err) => {
                    error!("state run error: {err}, waiting end");
                    comm.error(err)?;
                    State::WaitEnd(WaitEndState {})
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
