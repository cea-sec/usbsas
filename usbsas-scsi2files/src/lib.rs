//! scsi2files is a usbsas process that requests sectors to dev2scsi and parses
//! file systems from data received.
//!
//! States: `Init` (spawn dev2scsi, sandbox) -> `ChildStarted` (`OpenDevice`) ->
//! `DevOpened` (`Partitions`, `ReadSectors`) -> `PartitionsListed`
//! (`Partitions`, `OpenPartition`) -> `PartitionOpened` (`GetAttr`, `ReadDir`,
//! `ReadFile`) -> `End`.
//!
//! A request failing, or unexpected in the current state, is answered with an
//! error and the state is kept. Errors that leave nothing to work with (device
//! not opened, file system not mounted) lead to `WaitEnd`. dev2scsi is always
//! ended with the process.

#![forbid(unsafe_code)]

use log::{error, trace};
use std::{
    convert::TryFrom,
    io::Write,
    sync::{Arc, RwLock},
};
use thiserror::Error;
use usbsas_comm::{
    ComRpFiles, ComRqScsi, ProtoReqCommon, ProtoReqScsi, ProtoRespCommon, ProtoRespFiles, SendRecv,
    ToFd,
};
use usbsas_fsrw::{FSRead, ext4fs, fat, ff, iso9660, ntfs};
use usbsas_mass_storage::MassStorageComm;
use usbsas_process::{UsbsasChild, UsbsasChildSpawner};
use usbsas_proto as proto;
use usbsas_proto::{
    common::PartitionInfo,
    files::{ReadDirCache, RequestReadDir, request::Msg},
};
use usbsas_utils::{PAGE_MAX_SIZE, READ_FILE_MAX_SIZE};

/// Errors of this process.
#[derive(Error, Debug)]
pub enum Error {
    #[error("io error: {0}")]
    IO(#[from] std::io::Error),
    #[error("{0}")]
    Error(String),
    #[error("int error: {0}")]
    Tryfromint(#[from] std::num::TryFromIntError),
    #[error("partition error: {0}")]
    Partition(String),
    #[error("fsrw: {0}")]
    Fsrw(#[from] usbsas_fsrw::Error),
    #[error("mass storage: {0}")]
    MassStorage(#[from] usbsas_mass_storage::Error),
    #[error("sandbox: {0}")]
    Sandbox(#[from] usbsas_sandbox::Error),
    #[error("process: {0}")]
    Process(#[from] usbsas_process::Error),
    #[error("Bad Request")]
    BadRequest,
    #[error("State error")]
    State,
}
/// Result type of this process.
pub type Result<T> = std::result::Result<T, Error>;

/// Unlock value telling dev2scsi to wait for `End` without opening a device.
const UNLOCK_NO_DEVICE: u64 = 0;

/// Sector sizes of mass storage devices (as checked by dev2scsi).
const BLOCK_SIZES: [u32; 4] = [0x200, 0x400, 0x800, 0x1000];

/// File systems that can be mounted, as named by dev2scsi.
const FILESYSTEMS: [&str; 5] = ["EXFAT", "FAT", "NTFS", "Linux/Ext", "ISO9660"];

/// Channel to dev2scsi, shared by the states.
type Dev2ScsiComm = Arc<RwLock<ComRqScsi>>;

/// States of the process, see the module documentation.
enum State {
    Init(InitState),
    ChildStarted(ChildStartedState),
    DevOpened(DevOpenedState),
    PartitionsListed(PartitionsListedState),
    PartitionOpened(PartitionOpenedState),
    WaitEnd(WaitEndState),
    End,
}

impl State {
    fn run(self, comm: &mut ComRpFiles) -> Result<Self> {
        match self {
            State::Init(s) => s.run(comm),
            State::ChildStarted(s) => s.run(comm),
            State::DevOpened(s) => s.run(comm),
            State::PartitionsListed(s) => s.run(comm),
            State::PartitionOpened(s) => s.run(comm),
            State::WaitEnd(s) => s.run(comm),
            State::End => Err(Error::State),
        }
    }

    /// Channel to dev2scsi, if it was started and the state has it.
    fn child_comm(&self) -> Option<Dev2ScsiComm> {
        match self {
            State::ChildStarted(ChildStartedState { usb_mass })
            | State::DevOpened(DevOpenedState { usb_mass })
            | State::PartitionsListed(PartitionsListedState { usb_mass, .. }) => {
                Some(usb_mass.comm.clone())
            }
            State::WaitEnd(WaitEndState { child_comm }) => child_comm.clone(),
            _ => None,
        }
    }
}

struct InitState {}

impl InitState {
    fn run(self, comm_parent: &mut ComRpFiles) -> Result<State> {
        let dev2scsi = UsbsasChildSpawner::new("usbsas-dev2scsi")
            .wait_on_startup()
            .spawn::<ComRqScsi>()?;
        let UsbsasChild { comm, .. } = dev2scsi;

        usbsas_sandbox::scsi2files::seccomp(
            vec![comm_parent.input_fd(), comm.input_fd()],
            vec![comm_parent.output_fd(), comm.output_fd()],
        )?;

        let usb_mass = MassStorageComm::new(comm);

        Ok(State::ChildStarted(ChildStartedState { usb_mass }))
    }
}

struct ChildStartedState {
    usb_mass: MassStorageComm,
}

struct DevOpenedState {
    usb_mass: MassStorageComm,
}

struct PartitionsListedState {
    usb_mass: MassStorageComm,
    partitions_infos: Vec<PartitionInfo>,
}

struct PartitionOpenedState {
    fs: Box<dyn FSRead<MassStorageComm>>,
    /// Listing of the directory being read, sent in pages
    readdir_cache: ReadDirCache,
}

struct WaitEndState {
    /// dev2scsi, to end it too if it was started
    child_comm: Option<Dev2ScsiComm>,
}

impl ChildStartedState {
    fn run(mut self, comm: &mut ComRpFiles) -> Result<State> {
        match comm.recv_req()? {
            Msg::OpenDevice(req) => {
                if let Err(err) = self.opendevice(comm, req.busnum, req.devnum) {
                    error!("err open device: {err}, waiting end");
                    comm.error(err)?;
                    return Ok(State::WaitEnd(WaitEndState {
                        child_comm: Some(self.usb_mass.comm.clone()),
                    }));
                }
            }
            Msg::End(_) => {
                // unlock and end dev2scsi
                self.unlock(UNLOCK_NO_DEVICE)?;
                self.usb_mass.comm()?.end()?;
                comm.end()?;
                return Ok(State::End);
            }
            _ => {
                comm.error(Error::BadRequest)?;
                return Ok(State::ChildStarted(self));
            }
        }
        Ok(State::DevOpened(DevOpenedState {
            usb_mass: self.usb_mass,
        }))
    }

    /// Send its unlock value to dev2scsi.
    fn unlock(&self, value: u64) -> Result<()> {
        self.usb_mass.comm()?.write_all(&value.to_le_bytes())?;
        Ok(())
    }

    /// Unlock dev2scsi with the device to open and forward its response.
    fn opendevice(&mut self, comm: &mut ComRpFiles, busnum: u32, devnum: u32) -> Result<()> {
        trace!("req opendevice");
        if busnum == 0 || devnum == 0 {
            // 0-0 would tell dev2scsi to wait for End without answering
            self.unlock(UNLOCK_NO_DEVICE)?;
            return Err(Error::Error(format!(
                "invalid device numbers {busnum}-{devnum}"
            )));
        }
        // unlock dev2scsi
        self.unlock((u64::from(devnum) << 32) | u64::from(busnum))?;
        let rep: proto::scsi::Response = self.usb_mass.comm()?.recv()?;
        match rep.msg.ok_or(Error::BadRequest)? {
            proto::scsi::response::Msg::OpenDevice(rep) => {
                let block_size = u32::try_from(rep.block_size)?;
                if !BLOCK_SIZES.contains(&block_size)
                    || !rep.dev_size.is_multiple_of(rep.block_size)
                {
                    return Err(Error::Error(format!(
                        "invalid device geometry: {}B of {}B blocks",
                        rep.dev_size, rep.block_size
                    )));
                }
                self.usb_mass.block_size = block_size;
                self.usb_mass.dev_size = rep.dev_size;
                comm.opendevice(proto::files::ResponseOpenDevice {
                    block_size: rep.block_size,
                    dev_size: rep.dev_size,
                })?;
            }
            proto::scsi::response::Msg::Error(rep) => return Err(Error::Error(rep.err)),
            _ => return Err(Error::BadRequest),
        }
        Ok(())
    }
}

impl DevOpenedState {
    fn run(self, comm: &mut ComRpFiles) -> Result<State> {
        loop {
            let res = match comm.recv_req()? {
                Msg::Partitions(_) => match self.partitions(comm) {
                    Ok(partitions_infos) => {
                        return Ok(State::PartitionsListed(PartitionsListedState {
                            usb_mass: self.usb_mass,
                            partitions_infos,
                        }));
                    }
                    Err(err) => Err(err),
                },
                Msg::ReadSectors(req) => self.read_sectors(comm, req.offset, req.count),
                Msg::End(_) => {
                    self.usb_mass.comm()?.end()?;
                    comm.end()?;
                    return Ok(State::End);
                }
                _ => Err(Error::BadRequest),
            };
            if let Err(err) = res {
                error!("{err}");
                comm.error(err)?;
            }
        }
    }

    fn partitions(&self, comm: &mut ComRpFiles) -> Result<Vec<PartitionInfo>> {
        trace!("req partitions");
        let rep = self
            .usb_mass
            .comm()?
            .partitions(proto::scsi::RequestPartitions {})?;
        comm.partitions(proto::files::ResponsePartitions {
            partitions: rep.partitions.clone(),
        })?;
        Ok(rep.partitions)
    }

    fn read_sectors(&self, comm: &mut ComRpFiles, offset: u64, count: u64) -> Result<()> {
        // Checks that dev2scsi sent `count` sectors
        let data = self.usb_mass.read_sectors(offset, count)?;
        comm.readsectors(proto::files::ResponseReadSectors { data })?;
        Ok(())
    }
}

impl PartitionsListedState {
    fn run(mut self, comm: &mut ComRpFiles) -> Result<State> {
        loop {
            match comm.recv_req()? {
                Msg::Partitions(_) => comm.partitions(proto::files::ResponsePartitions {
                    partitions: self.partitions_infos.clone(),
                })?,
                Msg::OpenPartition(req) => {
                    // Errors before mounting keep the device usable
                    let part_infos = match self.partitions_infos.get(req.index as usize) {
                        Some(infos) if FILESYSTEMS.contains(&infos.type_str.as_str()) => {
                            infos.clone()
                        }
                        Some(_) => {
                            comm.error(Error::Partition("Unsupported filesystem".into()))?;
                            continue;
                        }
                        None => {
                            comm.error(Error::Partition("Partition not found".into()))?;
                            continue;
                        }
                    };
                    if let Err(err) = self
                        .usb_mass
                        .open_partition(part_infos.start, part_infos.size)
                    {
                        comm.error(Error::Partition(err.to_string()))?;
                        continue;
                    }
                    // Keep comm in case of error so we can end dev2scsi properly
                    let comm_bk = self.usb_mass.comm.clone();
                    return match self.open_partition(comm, part_infos) {
                        Ok(fs) => Ok(State::PartitionOpened(PartitionOpenedState {
                            fs,
                            readdir_cache: ReadDirCache::default(),
                        })),
                        Err(err) => {
                            error!("err open partition: {err}, waiting end");
                            comm.error(err)?;
                            Ok(State::WaitEnd(WaitEndState {
                                child_comm: Some(comm_bk),
                            }))
                        }
                    };
                }
                Msg::End(_) => {
                    self.usb_mass.comm()?.end()?;
                    comm.end()?;
                    return Ok(State::End);
                }
                _ => comm.error(Error::BadRequest)?,
            }
        }
    }

    /// Mount the file system of a partition.
    fn open_partition(
        self,
        comm: &mut ComRpFiles,
        part_infos: PartitionInfo,
    ) -> Result<Box<dyn FSRead<MassStorageComm>>> {
        log::info!("Reading partition: {part_infos:?}");
        let sector_size = self.usb_mass.block_size;
        let fs: Box<dyn FSRead<MassStorageComm>> = match part_infos.type_str.as_str() {
            "EXFAT" => Box::new(ff::ExFatFsReader::new(self.usb_mass, sector_size)?),
            "FAT" => Box::new(fat::FatReader::new(self.usb_mass, sector_size)?),
            "NTFS" => Box::new(ntfs::NTFS::new(self.usb_mass, sector_size)?),
            "Linux/Ext" => Box::new(ext4fs::Ext4::new(self.usb_mass, sector_size)?),
            "ISO9660" => Box::new(iso9660::Iso9660::new(self.usb_mass, sector_size)?),
            _ => return Err(Error::Partition("Unsupported filesystem".into())),
        };
        comm.openpartition(proto::files::ResponseOpenPartition {})?;
        Ok(fs)
    }
}

impl PartitionOpenedState {
    fn run(mut self, comm: &mut ComRpFiles) -> Result<State> {
        loop {
            let res = match comm.recv_req()? {
                Msg::GetAttr(req) => self.getattr(comm, req.path),
                Msg::ReadDir(req) => self.readdir(comm, req),
                Msg::ReadFile(req) => self.readfile(comm, req.path, req.offset, req.size),
                Msg::End(_) => break,
                _ => Err(Error::BadRequest),
            };
            if let Err(err) = res {
                comm.error(err)?;
            };
        }
        let usb_mass = self.fs.unmount_fs()?;
        usb_mass.comm()?.end()?;
        comm.end()?;
        Ok(State::End)
    }

    fn getattr(&mut self, comm: &mut ComRpFiles, path: String) -> Result<()> {
        trace!("req getattr {path}");
        let (ftype, size, timestamp) = self.fs.get_attr(&path)?;
        comm.getattr(proto::files::ResponseGetAttr {
            ftype: ftype.into(),
            size,
            timestamp,
        })?;
        Ok(())
    }

    fn readdir(&mut self, comm: &mut ComRpFiles, req: RequestReadDir) -> Result<()> {
        trace!("req readdir {} (index {})", req.path, req.index);
        let fs = &mut self.fs;
        let page = self
            .readdir_cache
            .page(&req, PAGE_MAX_SIZE as usize, |path| fs.read_dir(path))?;
        comm.readdir(page)?;
        Ok(())
    }

    fn readfile(
        &mut self,
        comm: &mut ComRpFiles,
        path: String,
        offset: u64,
        size: u64,
    ) -> Result<()> {
        if size > READ_FILE_MAX_SIZE {
            return Err(Error::Error("max read size exceeded".to_string()));
        }
        let mut data = Box::new(vec![0u8; size as usize]);
        // The size asked comes from the file's metadata: less data means the
        // file system is inconsistent (or lying). Report it instead of sending
        // the zeroed end of the buffer.
        let len = self.fs.read_file(&path, &mut data, offset, size)?;
        if len != size {
            return Err(Error::Error(format!(
                "short read of '{path}' at offset {offset}: {len}B instead of {size}B"
            )));
        }
        comm.readfile(proto::files::ResponseReadFile { data: *data })?;
        Ok(())
    }
}

impl WaitEndState {
    fn run(self, comm: &mut ComRpFiles) -> Result<State> {
        trace!("wait end state");
        loop {
            match comm.recv_req()? {
                Msg::End(_) => {
                    if let Some(child_comm) = self.child_comm
                        && let Ok(mut child_comm) = child_comm.write()
                    {
                        child_comm.end()?;
                    }
                    comm.end()?;
                    break;
                }
                _ => {
                    error!("bad request");
                    comm.error("bad request")?;
                }
            }
        }
        Ok(State::End)
    }
}

/// Source file system reader process.
pub struct Scsi2Files {
    comm: ComRpFiles,
    state: State,
}

impl Scsi2Files {
    /// New reader, dev2scsi is spawned when the process starts.
    pub fn new(comm: ComRpFiles) -> Result<Self> {
        let state = State::Init(InitState {});
        Ok(Scsi2Files { comm, state })
    }

    /// Run the process until it receives `End`. On error, the error is sent to
    /// the parent and the process waits for `End`.
    pub fn main_loop(self) -> Result<()> {
        let (mut comm, mut state) = (self.comm, self.state);
        // Kept to end dev2scsi after an error (the file system reader owns it
        // once a partition is opened)
        let mut child_comm = None;
        loop {
            if let Some(comm) = state.child_comm() {
                child_comm = Some(comm);
            }
            state = match state.run(&mut comm) {
                Ok(State::End) => break,
                Ok(state) => state,
                Err(err) => {
                    error!("state run error: {err}, waiting end");
                    comm.error(err)?;
                    State::WaitEnd(WaitEndState {
                        child_comm: child_comm.take(),
                    })
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
