//! States of the usbsas server.
//!
//! Each state is a struct implementing [`RunState`]: `run()` consumes the
//! state, handles the requests it expects (or performs its work) and returns
//! the next [`State`]. Data needed later (configuration, `Transfer`...) is
//! moved from state to state.
//!
//! ```text
//! Init ─┬─ Wipe ─────────────────────────────────────────────────────┐
//!       ├─ ImgDisk ──────────────────────────────────────────────────┤
//!       ├─ OpenSrcUsb ─> BrowseSrc ─┐                                │
//!       ├─ BrowseSrc ───────────────┼─> FileSelection                │
//!       └─ DownloadSrc ─────────────┘    │                           │
//!                                        ├─> Analyze ─> WriteDstFile ┤
//!                                        ├─> WriteDstFile ───┐       │
//!                                        └───────────────────┴─> TransferDst ─> End ─> Exit
//! ```

use crate::{
    Children, Devices, FileInfo, FileStatus, Transfer, TransferFiles, TransferReport,
    filter::Rules, ftype_name, path_depth,
};
use anyhow::{Context, Result, anyhow, bail};
use base16ct::HexDisplay;
use log::{debug, error, info, trace, warn};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use usbsas_comm::{
    ComRqFiles, ComRqWriteDst, ProtoReqAnalyzer, ProtoReqCmdExec, ProtoReqCommon,
    ProtoReqDownloader, ProtoReqFiles, ProtoReqFs2Dev, ProtoReqIdentifier, ProtoReqUploader,
    ProtoReqUsbDev, ProtoReqWriteDst, ProtoRespUsbsas,
};
use usbsas_config::Config;
use usbsas_process::{ChildMngt, UsbsasChild};
use usbsas_proto::{
    self as proto,
    common::{
        AnalyzeReport, FileType, FsType, Network, OutFileType, Status, UsbDevice, device::Device,
    },
    files::ReadDirPages,
    usbsas::{SelectedPages, request::Msg},
};
use usbsas_utils::{MAX_PROTO_MESS_SIZE, READ_FILE_MAX_SIZE};

/// Maximum size of a report chunk sent to the client, leaving room in
/// `MAX_PROTO_MESS_SIZE` for the `Response` / `ResponseReport` framing.
const REPORT_CHUNK_MAX_SIZE: usize = MAX_PROTO_MESS_SIZE as usize - 1024;

/// State of the server, see the module documentation for transitions.
pub enum State {
    Init(InitState),
    OpenSrcUsb(OpenSrcUsbState),
    BrowseSrc(BrowseSrcState),
    DownloadSrc(DownloadSrcState),
    FileSelection(FileSelectionState),
    Analyze(AnalyzeState),
    WriteDstFile(WriteDstFileState),
    TransferDst(TransferDstState),
    ImgDisk(ImgDiskState),
    Wipe(WipeState),
    End(EndState),
    /// Children are ended, the server exits
    Exit,
}

impl State {
    /// Run the current state and return the next one.
    pub fn run(self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<Self> {
        match self {
            State::Init(s) => s.run(comm, children),
            State::OpenSrcUsb(s) => s.run(comm, children),
            State::BrowseSrc(s) => s.run(comm, children),
            State::DownloadSrc(s) => s.run(comm, children),
            State::FileSelection(s) => s.run(comm, children),
            State::Analyze(s) => s.run(comm, children),
            State::WriteDstFile(s) => s.run(comm, children),
            State::TransferDst(s) => s.run(comm, children),
            State::Wipe(s) => s.run(comm, children),
            State::ImgDisk(s) => s.run(comm, children),
            State::End(s) => s.run(comm, children),
            State::Exit => Ok(State::Exit),
        }
    }
}

/// A state of the server, with request handlers shared between states.
pub trait RunState {
    /// Run the state until it transitions to the next one.
    fn run(self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State>;

    /// Refresh plugged USB devices and send the device list to the client,
    /// alternative (non USB) devices are included if `include_alt`.
    fn devices(
        &mut self,
        comm: &mut impl ProtoRespUsbsas,
        children: &mut Children,
        include_alt: bool,
        devices: &mut Devices,
    ) -> Result<()> {
        trace!("handle req devices");
        // refresh plugged usb devices
        let mut usb_devices = children
            .usbdev
            .comm
            .devices(proto::usbdev::RequestDevices {})?
            .devices;
        devices.retain(|_, dev| !matches!(dev, Device::Usb(_)));
        while let Some(dev) = usb_devices.pop() {
            let device = Device::Usb(dev);
            devices.insert(device.id(), device);
        }
        comm.devices(proto::usbsas::ResponseDevices {
            devices: devices
                .iter_mut()
                .filter(|(_, dev)| match dev {
                    Device::Usb(_) => true,
                    _ => include_alt,
                })
                .map(|(_, dev)| dev.clone().into())
                .collect(),
        })?;
        Ok(())
    }

    /// Get the user id from the identifier and send it to the client. Returns
    /// `None` (and sends an error) if the user isn't identified.
    fn userid(
        &self,
        comm: &mut impl ProtoRespUsbsas,
        children: &mut Children,
    ) -> Result<Option<String>> {
        trace!("handle req ID");
        let userid = children
            .identifier
            .comm
            .userid(proto::identifier::RequestUserId {})?
            .userid;
        if userid.is_empty() {
            warn!("user not identified");
            comm.error("empty ID")?;
            return Ok(None);
        }
        info!("user identified: '{userid}'");
        comm.userid(proto::usbsas::ResponseUserId {
            userid: userid.clone(),
        })?;
        Ok(Some(userid))
    }

    /// Forward the bit vector of the sectors used by the new file system from
    /// files2fs to fs2dev, so that only those are written to the device.
    fn forward_bitvec(&self, children: &mut Children) -> Result<()>
    where
        Self: Sized,
    {
        loop {
            let rep = children
                .files2fs
                .comm
                .bitvec(proto::writedst::RequestBitVec {})?;
            children
                .fs2dev
                .comm
                .loadbitvec(proto::fs2dev::RequestLoadBitVec {
                    chunk: rep.chunk,
                    last: rep.last,
                })?;
            if rep.last {
                break;
            }
        }
        Ok(())
    }

    /// Forward status updates of a child to the client until it's done.
    fn forward_status(
        &self,
        comm: &mut impl ProtoRespUsbsas,
        child_comm: &mut impl ProtoReqCommon,
    ) -> Result<()> {
        loop {
            let status = child_comm.recv_status()?;
            comm.status(
                status.current,
                status.total,
                status.done,
                status.status.try_into()?,
            )?;
            if status.done {
                break;
            }
        }
        Ok(())
    }

    /// Write `report` as a JSON file at `path` with `writer`.
    fn write_report(
        &self,
        writer: &mut UsbsasChild<ComRqWriteDst>,
        report: &TransferReport,
        path: String,
    ) -> Result<()> {
        let report_data = serde_json::to_vec_pretty(&json!(report))?;
        writer.comm.newfile(proto::writedst::RequestNewFile {
            path: path.clone(),
            size: report_data.len() as u64,
            ftype: FileType::Metadata.into(),
            timestamp: report.timestamp,
        })?;

        let mut offset = 0u64;
        for chunk in report_data.chunks(READ_FILE_MAX_SIZE as usize) {
            writer.comm.writefile(proto::writedst::RequestWriteFile {
                path: path.clone(),
                offset,
                data: chunk.to_vec(),
            })?;
            offset += chunk.len() as u64;
        }
        writer
            .comm
            .endfile(proto::writedst::RequestEndFile { path })?;
        Ok(())
    }
}

/// First state: waits for the client to identify the user, select devices and
/// start an operation (transfer, wipe or disk image).
pub struct InitState {
    pub config: Config,
    pub plugged_devices: Vec<UsbDevice>,
}

impl RunState for InitState {
    fn run(mut self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        let mut userid: Option<String> = None;
        let mut devices: Devices = HashMap::new();

        // Get alt devices from config
        self.config.networks.as_ref().inspect(|networks| {
            networks.iter().for_each(|network| {
                let mut net = Network::from(network);
                net.is_dst = true;
                let device = Device::Network(net);
                devices.insert(device.id(), device);
            })
        });
        self.config.source_network.as_ref().inspect(|network| {
            let mut net = proto::common::Network::from(*network);
            net.is_src = true;
            let device = Device::Network(net);
            devices.insert(device.id(), device);
        });
        self.config.src_local_dirs.as_ref().inspect(|dirs| {
            dirs.iter().for_each(|dir| {
                let mut directory = proto::common::LocalDir::from(dir);
                directory.is_src = true;
                let device = Device::LocalDir(directory);
                devices.insert(device.id(), device);
            })
        });
        self.config.command.as_ref().inspect(|command| {
            let device = Device::Command(proto::common::Command::from(*command));
            devices.insert(device.id(), device);
        });

        loop {
            match comm.recv_req()? {
                Msg::UserId(_) => {
                    userid = self.userid(comm, children)?;
                }
                Msg::Devices(req) => self
                    .devices(comm, children, req.include_alt, &mut devices)
                    .context("listing devices")?,
                Msg::InitTransfer(req) => {
                    let outfstype = match self.init_checks(&req, userid.clone(), &devices) {
                        Ok(outfstype) => outfstype,
                        Err(err) => {
                            warn!("transfer request rejected: {err}");
                            comm.error(err)?;
                            continue;
                        }
                    };
                    return self.init_transfer(
                        comm,
                        children,
                        req,
                        userid.clone(),
                        outfstype,
                        &mut devices,
                    );
                }
                Msg::ImgDisk(_) if let Err(err) = check_disk_images(&self.config) => {
                    warn!("disk image request rejected: {err}");
                    comm.error(err)?;
                    continue;
                }
                Msg::ImgDisk(req) => match devices.remove(&req.id) {
                    Some(Device::Usb(dev)) => {
                        return Ok(State::ImgDisk(ImgDiskState {
                            device: dev,
                            config: self.config,
                        }));
                    }
                    _ => {
                        warn!("disk image request rejected: no matching device");
                        comm.error("no matching device for imaging")?;
                        continue;
                    }
                },
                Msg::Wipe(req) => match devices.remove(&req.id) {
                    Some(Device::Usb(dev)) => {
                        let outfstype = if let Ok(fstype) = FsType::try_from(req.fstype) {
                            fstype
                        } else {
                            bail!("no matching out fs type, waiting end");
                        };
                        return Ok(State::Wipe(WipeState {
                            device: dev,
                            quick: req.quick,
                            outfstype,
                        }));
                    }
                    _ => {
                        bail!("wipe request rejected: no matching device, waiting end");
                    }
                },
                Msg::End(_) => {
                    info!("session ended by client");
                    children.end_wait_all(comm)?;
                    break;
                }
                _ => {
                    error!("bad req");
                    comm.error("bad request")?;
                    continue;
                }
            }
        }
        Ok(State::Exit)
    }
}

impl InitState {
    /// Check that a transfer request is valid and return the file system to
    /// create on the destination (if it's a USB device).
    fn init_checks(
        &self,
        req: &proto::usbsas::RequestInitTransfer,
        userid: Option<String>,
        devices: &Devices,
    ) -> Result<Option<FsType>> {
        if let (Some(src), Some(dst)) = (devices.get(&req.source), devices.get(&req.destination)) {
            if userid.is_none() {
                bail!("Unidentified");
            }
            if req.source == req.destination {
                bail!("Source and destination are the same device");
            }
            if !src.is_src() {
                bail!("Selected source device error");
            }
            if !dst.is_dst() {
                bail!("Selected destination device error")
            }
            if matches!(src, Device::Network(_)) && req.pin.is_none() {
                bail!("Transfer from network requested without pin");
            }
            if matches!(src, Device::Network(_)) && matches!(dst, Device::Network(_)) {
                bail!("Network to network transfer not supported")
            }
            let outfstype = if matches!(dst, Device::Usb(_)) {
                match req.fstype {
                    Some(fstype) => Some(FsType::try_from(fstype)?),
                    None => {
                        bail!("USB dest requested but no fstype specified");
                    }
                }
            } else {
                None
            };
            Ok(outfstype)
        } else {
            bail!("No matching device(s) for transfer");
        }
    }

    /// Start a transfer: unlock fs2dev with the destination device (or `0` if
    /// it isn't a USB device), decide whether files must be analyzed and
    /// transition to the state opening the source.
    fn init_transfer(
        self,
        comm: &mut impl ProtoRespUsbsas,
        children: &mut Children,
        req: proto::usbsas::RequestInitTransfer,
        userid: Option<String>,
        outfstype: Option<FsType>,
        devices: &mut Devices,
    ) -> Result<State> {
        if let (Some(src), Some(mut dst)) = (
            devices.remove(&req.source),
            devices.remove(&req.destination),
        ) {
            info!(
                "user '{}' starts a transfer from {src} to {dst}",
                userid.as_deref().unwrap_or_default()
            );
            debug!("transfer source: {src:?}, destination: {dst:?}");

            // Get max size of destination
            let max_dst_size = if let Device::Usb(ref mut usbdev) = dst {
                children
                    .fs2dev
                    .unlock_with((u64::from(usbdev.devnum) << 32) | u64::from(usbdev.busnum))?;
                let dev_size = children
                    .fs2dev
                    .comm
                    .devsize(proto::fs2dev::RequestDevSize {})?
                    .size;
                usbdev.dev_size = Some(dev_size);
                // XXX be more precise, arbitrary 95% to keep space for filesystem
                Some(dev_size - dev_size / 20)
            } else {
                // won't be needed, unlock with 0 (exit)
                children.fs2dev.unlock_with(0)?;
                None
            };

            let analyze = if let Some(ref conf) = self.config.analyzer {
                if matches!(src, Device::Usb(_)) {
                    match dst {
                        Device::Usb(_) => conf.analyze_usb,
                        Device::Network(_) => conf.analyze_net,
                        Device::Command(_) => conf.analyze_cmd,
                        _ => false,
                    }
                } else {
                    false
                }
            } else {
                false
            };

            info!(
                "transfer options: analyze: {analyze}, destination fs: {}",
                outfstype.map_or("none", |fstype| fstype.as_str_name())
            );

            let transfer = Transfer {
                src,
                dst,
                userid: userid.ok_or(anyhow!("Unidentified"))?,
                outfstype,
                max_dst_size,
                selected_size: None,
                analyze,
                files: TransferFiles::new(),
                analyze_report: None,
            };

            let state = match transfer.src {
                Device::Network(_) => State::DownloadSrc(DownloadSrcState {
                    config: self.config,
                    transfer,
                    pin: req.pin.unwrap(),
                }),
                Device::Usb(_) => State::OpenSrcUsb(OpenSrcUsbState {
                    config: self.config,
                    transfer,
                }),
                Device::LocalDir(ref dir) => {
                    children
                        .local2files
                        .comm
                        .openlocaldir(proto::files::RequestOpenLocalDir {
                            path: dir.path.clone(),
                        })?;
                    State::BrowseSrc(BrowseSrcState {
                        config: self.config,
                        transfer,
                    })
                }
                _ => {
                    bail!("Source device unsupported");
                }
            };

            comm.inittransfer(proto::usbsas::ResponseInitTransfer {})?;
            Ok(state)
        } else {
            bail!("no matching device(s) for transfer");
        }
    }
}

/// Opens the source USB device, lists its partitions and opens the one chosen
/// by the client.
pub struct OpenSrcUsbState {
    config: Config,
    transfer: Transfer,
}

impl RunState for OpenSrcUsbState {
    fn run(mut self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        let src_usb = match self.transfer.src {
            Device::Usb(ref mut usb) => usb,
            _ => bail!("Source is not a USB device"),
        };
        let device = children
            .scsi2files
            .comm
            .opendevice(proto::files::RequestOpenDevice {
                busnum: src_usb.busnum,
                devnum: src_usb.devnum,
            })?;
        src_usb.dev_size = Some(device.dev_size);
        src_usb.block_size = Some(device.block_size);
        info!(
            "source device opened (size: {}B, block size: {}B)",
            device.dev_size, device.block_size
        );
        // List partitions
        loop {
            match comm.recv_req()? {
                Msg::Partitions(_) => {
                    debug!("handle req partitions");
                    comm.partitions(proto::usbsas::ResponsePartitions {
                        partitions: children
                            .scsi2files
                            .comm
                            .partitions(proto::files::RequestPartitions {})?
                            .partitions,
                    })?;
                }
                Msg::OpenPartition(req) => {
                    info!("user opens partition {} of the source device", req.index);
                    children
                        .scsi2files
                        .comm
                        .openpartition(proto::files::RequestOpenPartition { index: req.index })?;
                    comm.openpartition(proto::usbsas::ResponseOpenPartition {})?;
                    break;
                }
                Msg::End(_) => {
                    info!("session ended by client before file selection");
                    children.end_wait_all(comm)?;
                    return Ok(State::Exit);
                }
                unxp => {
                    comm.error(format!("Unexpected request: {unxp:?}"))?;
                    continue;
                }
            };
        }
        Ok(State::BrowseSrc(BrowseSrcState {
            config: self.config,
            transfer: self.transfer,
        }))
    }
}

/// Lets the client browse the source (`ReadDir`, `GetAttr`) until it selects
/// files to transfer (`SelectFiles`).
pub struct BrowseSrcState {
    config: Config,
    transfer: Transfer,
}

impl RunState for BrowseSrcState {
    fn run(self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        let src_reader: &mut UsbsasChild<ComRqFiles> = match self.transfer.src {
            Device::Usb(_) => &mut children.scsi2files,
            Device::LocalDir(_) => &mut children.local2files,
            _ => unimplemented!(),
        };
        // The selection is received in pages
        let mut selection = SelectedPages::default();
        let selected = loop {
            match comm.recv_req()? {
                Msg::ReadDir(req) => {
                    if path_depth(&req.path) >= self.config.max_depth {
                        warn!(
                            "user tried to open '{}' beyond the maximum depth ({})",
                            req.path, self.config.max_depth
                        );
                        comm.readdir(proto::usbsas::ResponseReadDir {
                            filesinfo: Vec::new(),
                            max_depth_reached: true,
                            total: 0,
                        })?;
                        continue;
                    }
                    match src_reader.comm.readdir(proto::files::RequestReadDir {
                        path: req.path,
                        index: req.index,
                    }) {
                        // Pages are forwarded as is, the client requests them
                        Ok(res) => comm.readdir(proto::usbsas::ResponseReadDir {
                            filesinfo: res.filesinfo,
                            max_depth_reached: false,
                            total: res.total,
                        })?,
                        Err(err) => comm.error(err)?,
                    }
                    continue;
                }
                Msg::GetAttr(req) => {
                    if path_depth(&req.path) > self.config.max_depth {
                        warn!(
                            "user tried to get attributes of '{}' beyond the maximum depth ({})",
                            req.path, self.config.max_depth
                        );
                        comm.error("Maximum depth exceeded")?;
                        continue;
                    }
                    match src_reader
                        .comm
                        .getattr(proto::files::RequestGetAttr { path: req.path })
                    {
                        Ok(attrs) => comm.getattr(proto::usbsas::ResponseGetAttr {
                            ftype: attrs.ftype,
                            size: attrs.size,
                            timestamp: attrs.timestamp,
                        })?,
                        Err(err) => {
                            comm.error(err)?;
                        }
                    }
                    continue;
                }
                Msg::SelectFiles(req) => {
                    // Rejected before receiving it all, it would be anyway
                    if req.total > self.config.max_entries as u64 {
                        warn!("user selected {} item(s)", req.total);
                        let mut transfer = self.transfer;
                        return abort_too_many_entries(
                            comm,
                            &mut transfer,
                            self.config.max_entries,
                        );
                    }
                    match selection.add(req) {
                        Ok(true) => {
                            let selected = std::mem::take(&mut selection).into_selected();
                            info!("user selected {} item(s): {:?}", selected.len(), selected);
                            break selected;
                        }
                        Ok(false) => comm.selectfiles(proto::usbsas::ResponseSelectFiles {
                            selected_size: 0,
                            received: selection.received(),
                        })?,
                        Err(err) => {
                            error!("bad selection page: {err}");
                            selection = SelectedPages::default();
                            comm.error(err)?;
                        }
                    }
                    continue;
                }
                Msg::End(_) => {
                    info!("session ended by client before file selection");
                    children.end_wait_all(comm)?;
                    return Ok(State::Exit);
                }
                unxp => {
                    comm.error(format!("Unexpected request: {unxp:?}"))?;
                    continue;
                }
            }
        };
        Ok(State::FileSelection(FileSelectionState {
            config: self.config,
            transfer: self.transfer,
            selected: VecDeque::from(selected),
        }))
    }
}

/// Abort the transfer because the selection has more than `max_entries`
/// entries: the error is sent to the client and the report says why.
fn abort_too_many_entries(
    comm: &mut impl ProtoRespUsbsas,
    transfer: &mut Transfer,
    max_entries: usize,
) -> Result<State> {
    let msg = format!("Too many files selected (more than {max_entries}), aborting transfer");
    error!("transfer aborted: {msg}");
    comm.error(&msg)?;
    transfer.files = TransferFiles::new();
    let report = transfer.to_report(&msg);
    Ok(State::End(EndState {
        report: Some(report),
    }))
}

/// Downloads the archive of the user from the source network into the session
/// tar, all its files are selected.
pub struct DownloadSrcState {
    config: Config,
    transfer: Transfer,
    /// PIN given by the user, identifying the archive to download
    pin: String,
}

impl RunState for DownloadSrcState {
    fn run(self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        let Device::Network(network) = &self.transfer.src else {
            bail!("Source isn't a network");
        };
        let archive_size = children
            .downloader
            .comm
            .archiveinfos(proto::downloader::RequestArchiveInfos {
                url: network.url.clone(),
                id: self.transfer.userid.clone(),
                pin: self.pin.clone(),
            })?
            .size;

        if self
            .transfer
            .max_dst_size
            .is_some_and(|size| archive_size > size)
        {
            bail!(
                "Files to download ({archive_size}B) would be larger than destination size, aborting transfer"
            );
        }
        if self
            .config
            .available_space
            .is_some_and(|size| archive_size.saturating_mul(2) > size)
        {
            bail!(
                "Files to download ({archive_size}B) would be larger than available local space, aborting transfer"
            );
        }

        info!(
            "downloading archive of user '{}' ({archive_size}B) from {}",
            self.transfer.userid, self.transfer.src
        );
        children
            .downloader
            .comm
            .download(proto::downloader::RequestDownload {})?;
        self.forward_status(comm, &mut children.downloader.comm)?;
        info!("archive downloaded");
        let selected = VecDeque::from(vec![String::from("/")]);
        Ok(State::FileSelection(FileSelectionState {
            config: self.config,
            transfer: self.transfer,
            selected,
        }))
    }
}

/// Expands and filters the selection, checks sizes, copies files from the source
/// to the session tar, then unlocks `cmdexec` and `uploader` with the tar they
/// will use (`2`: clean tar if files are analyzed, `1`: tar otherwise).
pub struct FileSelectionState {
    config: Config,
    transfer: Transfer,
    /// Paths left to process
    selected: VecDeque<String>,
}

impl RunState for FileSelectionState {
    fn run(mut self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        let max_file_size = if matches!(self.transfer.outfstype, Some(FsType::Fat)) {
            Some(0xFFFF_FFFF)
        } else {
            None
        };
        let Some(selected_size) = self.selected_to_filtered_files(children, max_file_size)? else {
            return abort_too_many_entries(comm, &mut self.transfer, self.config.max_entries);
        };
        let (files_count, dirs_count) =
            self.transfer
                .files
                .iter()
                .fold((0, 0), |(files, dirs), (_, fi)| match fi.ftype {
                    FileType::Regular => (files + 1, dirs),
                    FileType::Directory => (files, dirs + 1),
                    _ => (files, dirs),
                });
        info!(
            "selection: {files_count} file(s) and {dirs_count} dir(s) ({selected_size}B), {} filtered, {} in error, {} beyond max depth",
            self.transfer.files.filtered.len(),
            self.transfer.files.errors.len(),
            self.transfer.files.depth_exceeded.len()
        );
        if let Some(max_size) = self.transfer.max_dst_size
            && selected_size > max_size
        {
            bail!(
                "Selected files size ({selected_size}B) is larger than destination size ({max_size}B), aborting transfer"
            );
        }

        if let Some(space) = self.config.available_space
            && (((self.transfer.analyze || matches!(self.transfer.dst, Device::Usb(_)))
                && selected_size.saturating_mul(2) > space)
                || selected_size > space)
        {
            bail!("Not enough space ({space}B available for {selected_size}B selected)");
        };

        self.transfer.selected_size = Some(selected_size);

        if !matches!(self.transfer.src, Device::Network(_)) {
            comm.selectfiles(proto::usbsas::ResponseSelectFiles {
                selected_size,
                received: 0,
            })?;
            self.tar_src_files(comm, children, selected_size)?;
        }

        if self.transfer.files.files.is_empty() {
            warn!("transfer aborted: no files to copy");
            comm.error("No files to copy")?;
            let report = self.transfer.to_report("Aborted, nothing to copy");
            return Ok(State::End(EndState {
                report: Some(report),
            }));
        }

        if self.transfer.analyze {
            children.cmdexec.unlock_with(2)?;
            children.uploader.unlock_with(2)?;
            Ok(State::Analyze(AnalyzeState {
                config: self.config,
                transfer: self.transfer,
            }))
        } else {
            children.cmdexec.unlock_with(1)?;
            children.uploader.unlock_with(1)?;
            if matches!(self.transfer.dst, Device::Network(_) | Device::Command(_)) {
                Ok(State::TransferDst(TransferDstState {
                    config: self.config,
                    transfer: self.transfer,
                }))
            } else {
                Ok(State::WriteDstFile(WriteDstFileState {
                    config: self.config,
                    transfer: self.transfer,
                }))
            }
        }
    }
}

impl FileSelectionState {
    /// Expand tree of selected files and directories and compute total file size
    /// Also apply filter rules from configuration file
    ///
    /// Files larger than `max_file_size` (FAT destination) are set in error.
    /// Parent directories of selected files are added if missing.
    ///
    /// Returns the total size of the selected files, or `None` if the
    /// selection has more than `max_entries` entries.
    fn selected_to_filtered_files(
        &mut self,
        children: &mut Children,
        max_file_size: Option<u64>,
    ) -> Result<Option<u64>> {
        let src_reader = match self.transfer.src {
            Device::Usb(_) => &mut children.scsi2files,
            Device::Network(_) => {
                children.tar2files.unlock_with(1)?;
                &mut children.tar2files
            }
            Device::LocalDir(_) => &mut children.local2files,
            _ => unimplemented!(),
        };
        let mut files_size: u64 = 0;
        let rules = Rules::from(self.config.filters.take().unwrap_or_default()).into_lowercase();
        // Processed and queued entries are kept under `max_entries`, so a
        // source with a huge (or looping) tree can't fill memory.
        let mut processed = 0;

        while let Some(entry) = self.selected.pop_front() {
            if (matches!(self.transfer.src, Device::Network(_)) && entry == "/config.json")
                || self.transfer.files.contains(&entry)
            {
                continue;
            }
            processed += 1;

            let depth = path_depth(&entry);
            if depth > self.config.max_depth {
                warn!(
                    "'{entry}' skipped, beyond the maximum depth ({})",
                    self.config.max_depth
                );
                self.transfer.files.depth_exceeded.push(entry.clone());
                continue;
            }

            if rules.match_path(&entry) {
                info!("'{entry}' excluded by filter rules");
                self.transfer.files.filtered.push(entry.clone());
                continue;
            }

            let rep = match src_reader.comm.getattr(proto::files::RequestGetAttr {
                path: entry.clone(),
            }) {
                Ok(rep) => rep,
                Err(err) => {
                    error!("get attr '{entry}' err '{err}'");
                    self.transfer.files.errors.push(entry.clone());
                    continue;
                }
            };
            match FileType::try_from(rep.ftype) {
                Ok(FileType::Regular) => {
                    if max_file_size.is_some_and(|size| rep.size > size) {
                        error!("{} too large ({}B)", entry, rep.size);
                        self.transfer.files.errors.push(entry.clone());
                    } else {
                        self.transfer.files.add(&entry, FileInfo::from(&rep));
                        files_size = files_size.saturating_add(rep.size);
                    }
                }
                Ok(FileType::Directory) => {
                    self.transfer.files.add(&entry, FileInfo::from(&rep));
                    // The listing is received in pages, each one is queued
                    // before requesting the next.
                    let mut pages = ReadDirPages::default();
                    loop {
                        let start = pages.entries().len();
                        let done = src_reader
                            .comm
                            .readdir(proto::files::RequestReadDir {
                                path: entry.clone(),
                                index: pages.index(),
                            })
                            .and_then(|rep| pages.add(rep));
                        let done = match done {
                            Ok(done) => done,
                            Err(err) => {
                                error!("read dir '{entry}' err '{err}'");
                                self.transfer.files.errors.push(entry.clone());
                                break;
                            }
                        };
                        if depth >= self.config.max_depth {
                            // The directory is kept but not its content
                            if pages.total() != Some(0) {
                                warn!(
                                    "content of '{entry}' skipped, maximum depth ({}) reached",
                                    self.config.max_depth
                                );
                                self.transfer.files.depth_exceeded.push(entry.clone());
                            }
                            break;
                        }
                        for file in &pages.entries()[start..] {
                            if processed + self.selected.len() >= self.config.max_entries {
                                warn!(
                                    "maximum number of entries ({}) reached while expanding '{entry}'",
                                    self.config.max_entries
                                );
                                self.selected.clear();
                                return Ok(None);
                            }
                            self.selected
                                .push_back(format!("/{}", file.path.trim_start_matches('/')));
                        }
                        if done {
                            break;
                        }
                    }
                }
                _ => {
                    warn!(
                        "'{entry}' skipped, unsupported file type: {}",
                        ftype_name(rep.ftype)
                    );
                    self.transfer.files.errors.push(entry.clone());
                }
            }
        }

        // Add parent(s) of a file if not selected
        let mut dirs_todo = Vec::new();
        self.transfer.files.iter().for_each(|(path, _)| {
            let mut parts = path.trim_start_matches('/').split('/');
            // Remove last (file basename)
            let _ = parts.next_back();
            let mut parent = String::from("");
            for dir in parts {
                parent.push('/');
                parent.push_str(dir);
                if !self.transfer.files.contains(&parent) {
                    dirs_todo.push(parent.clone());
                }
            }
        });
        dirs_todo.iter().for_each(|dir| {
            match src_reader
                .comm
                .getattr(proto::files::RequestGetAttr { path: dir.clone() })
            {
                Ok(rep) => self.transfer.files.add(dir, FileInfo::from(&rep)),
                Err(err) => {
                    error!("get attr '{dir}' err '{err}'");
                    self.transfer.files.errors.push(dir.clone());
                }
            }
        });
        Ok(Some(files_size))
    }

    /// Copy directories then files from the source to the session tar, along
    /// with a report (`config.json`).
    fn tar_src_files(
        &mut self,
        comm: &mut impl ProtoRespUsbsas,
        children: &mut Children,
        total_size: u64,
    ) -> Result<()> {
        info!("reading {total_size}B from {}", self.transfer.src);
        comm.status(0, total_size, false, Status::ReadSrc)?;
        let mut current: u64 = 0;

        // Directory tree first
        let dirs: Vec<String> = self
            .transfer
            .files
            .files
            .iter()
            .filter_map(|(path, fi)| {
                if fi.ftype == FileType::Directory {
                    Some(path.clone())
                } else {
                    None
                }
            })
            .collect();
        for dir in dirs {
            if let Err(err) = self.file_to_tar(comm, children, &dir, &mut current, total_size) {
                if err.is::<BadReadSize>() || err.is::<BadAbort>() {
                    return Err(err);
                }
                error!("Couldn't tar file '{dir}': {err}");
                self.transfer.files.set_error(&dir);
            };
        }

        // Then files
        let files: Vec<String> = self
            .transfer
            .files
            .files
            .iter()
            .filter_map(|(path, fi)| {
                if fi.ftype == FileType::Regular {
                    Some(path.clone())
                } else {
                    None
                }
            })
            .collect();
        for file in files {
            if let Err(err) = self.file_to_tar(comm, children, &file, &mut current, total_size) {
                if err.is::<BadReadSize>() || err.is::<BadAbort>() {
                    return Err(err);
                }
                error!("Couldn't tar file '{file}': {err}");
                self.transfer.files.set_error(&file);
            };
        }

        let report = self.transfer.to_report("success");
        self.write_report(
            &mut children.files2tar,
            &report,
            String::from("config.json"),
        )?;
        children
            .files2tar
            .comm
            .close(proto::writedst::RequestClose {})?;
        comm.done(Status::ReadSrc)?;
        Ok(())
    }

    /// Copy a file from the source to the session tar, computing its SHA-256.
    fn file_to_tar(
        &mut self,
        comm: &mut impl ProtoRespUsbsas,
        children: &mut Children,
        path: &str,
        current: &mut u64,
        total_size: u64,
    ) -> Result<()> {
        let src_reader: &mut UsbsasChild<ComRqFiles> = match self.transfer.src {
            Device::Usb(_) => &mut children.scsi2files,
            Device::LocalDir(_) => &mut children.local2files,
            _ => unimplemented!(),
        };
        // Some FS (like ext4) have a directory size != 0, set it to 0 for
        // consistency with other FS (metadata is already taken into account)
        let fileinfo = self.transfer.files.files.get_mut(path).unwrap();
        let mut size = if matches!(fileinfo.ftype, FileType::Directory) {
            fileinfo.size = 0;
            0
        } else {
            fileinfo.size
        };
        children
            .files2tar
            .comm
            .newfile(proto::writedst::RequestNewFile {
                path: path.into(),
                size: fileinfo.size,
                ftype: fileinfo.ftype.into(),
                timestamp: fileinfo.timestamp,
            })?;

        if matches!(fileinfo.ftype, FileType::Directory) {
            children
                .files2tar
                .comm
                .endfile(proto::writedst::RequestEndFile { path: path.into() })?;
            info!(
                "read '{path}' from source (type: {})",
                ftype_name(fileinfo.ftype.into())
            );
            return Ok(());
        }

        let mut hasher = Sha256::new();
        let mut offset: u64 = 0;
        while size > 0 {
            let size_todo = if size < READ_FILE_MAX_SIZE {
                size
            } else {
                READ_FILE_MAX_SIZE
            };
            let rep = match src_reader.comm.readfile(proto::files::RequestReadFile {
                path: path.into(),
                offset,
                size: size_todo,
            }) {
                Ok(rep) => rep,
                Err(err) => {
                    // Drop the partial file, the next ones can be written
                    abort_file(&mut children.files2tar, path)?;
                    return Err(err.into());
                }
            };
            check_read_size(path, &rep.data, size_todo)?;
            hasher.update(&rep.data);
            children
                .files2tar
                .comm
                .writefile(proto::writedst::RequestWriteFile {
                    path: path.into(),
                    offset,
                    data: rep.data,
                })?;
            offset += size_todo;
            size -= size_todo;
            *current += size_todo;
            comm.status(*current, total_size, false, Status::ReadSrc)?;
        }
        children
            .files2tar
            .comm
            .endfile(proto::writedst::RequestEndFile { path: path.into() })?;
        let cksum = format!("{:x}", HexDisplay(&hasher.finalize()));
        info!(
            "read '{path}' from source (type: {}, {}B, sha256: {cksum})",
            ftype_name(fileinfo.ftype.into()),
            fileinfo.size
        );
        fileinfo.cksum = Some(cksum);
        Ok(())
    }
}

/// Sends the session tar to the analyzer and marks files as clean or dirty
/// according to its report.
pub struct AnalyzeState {
    config: Config,
    transfer: Transfer,
}

impl RunState for AnalyzeState {
    fn run(mut self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        info!("uploading bundle for analysis");
        children
            .analyzer
            .comm
            .analyze(proto::analyzer::RequestAnalyze {
                id: self.transfer.userid.clone(),
            })?;
        self.forward_status(comm, &mut children.analyzer.comm)?;
        info!("bundle uploaded, analyzing files");
        comm.status(0, 0, false, Status::Analyze)?;
        let report = children
            .analyzer
            .comm
            .report(proto::analyzer::RequestReport {})?
            .report;

        if let Some(ref report) = report {
            match report.version {
                Some(2) => {
                    let rejected_size = apply_analyzer_report(&mut self.transfer.files, report);
                    if let Some(size) = self.transfer.selected_size.as_mut() {
                        *size = size.saturating_sub(rejected_size);
                    }
                }
                _ => {
                    error!("transfer aborted: unsupported remote analyzer version");
                    comm.error("Unsupported remote analyzer version")?;
                    let report = self
                        .transfer
                        .to_report("Unsupported remote analyzer version");
                    return Ok(State::End(EndState {
                        report: Some(report),
                    }));
                }
            }
        } else {
            error!("transfer aborted: error analyzing files");
            comm.error("Error analyzing files")?;
            let report = self.transfer.to_report("Error analyzing files");
            return Ok(State::End(EndState {
                report: Some(report),
            }));
        };

        self.transfer.analyze_report = report;
        let (mut clean, mut dirty) = (0, 0);
        self.transfer
            .files
            .iter()
            .for_each(|(path, fi)| match fi.status {
                FileStatus::Clean => clean += 1,
                FileStatus::Dirty => {
                    dirty += 1;
                    warn!("'{path}' rejected by the analyzer");
                }
                _ => (),
            });
        info!("analysis done: {clean} clean, {dirty} dirty");
        if !self
            .transfer
            .files
            .iter()
            .any(|(_, fi)| fi.status == FileStatus::Clean)
        {
            warn!("transfer aborted: nothing to copy after analysis");
            comm.error("Nothing to copy after analyzer, aborting")?;
            let report = self
                .transfer
                .to_report("Aborted, nothing to copy after analysis");
            return Ok(State::End(EndState {
                report: Some(report),
            }));
        }
        comm.done(Status::Analyze)?;
        Ok(State::WriteDstFile(WriteDstFileState {
            config: self.config,
            transfer: self.transfer,
        }))
    }
}

/// Set the status of the regular files of the transfer from the analyzer's
/// `report` and return the size of the rejected ones. Only files reported
/// `CLEAN` are transferred: the others, even without a verdict, are rejected.
/// Files already in error are left as is.
fn apply_analyzer_report(files: &mut TransferFiles, report: &AnalyzeReport) -> u64 {
    let mut rejected_size = 0u64;
    for (path, fi) in files.files.iter_mut() {
        if fi.ftype != FileType::Regular || fi.status != FileStatus::Unknown {
            continue;
        }
        match report
            .files
            .get(path.trim_start_matches('/'))
            .map(|file| file.status.as_str())
        {
            Some("CLEAN") => fi.status = FileStatus::Clean,
            verdict => {
                if verdict != Some("DIRTY") {
                    warn!("no verdict from the analyzer for '{path}' ({verdict:?})");
                }
                fi.status = FileStatus::Dirty;
                rejected_size = rejected_size.saturating_add(fi.size);
            }
        }
    }
    rejected_size
}

/// Reads files back from the session tar and writes them into a new file system
/// (USB destination) or into the clean tar (network / command destination).
/// Dirty files are skipped.
pub struct WriteDstFileState {
    config: Config,
    transfer: Transfer,
}

impl RunState for WriteDstFileState {
    fn run(mut self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        let status = match &self.transfer.dst {
            Device::Network(_) | Device::Command(_) => Status::MkArchive,
            Device::Usb(_) => Status::MkFs,
            Device::LocalDir(_) => unimplemented!(),
        };
        comm.status(
            0,
            self.transfer.selected_size.unwrap_or_default(),
            false,
            status,
        )?;
        if let Device::Usb(ref usbdev) = self.transfer.dst {
            if let (Some(dev_size), Some(fstype)) = (usbdev.dev_size, self.transfer.outfstype) {
                children.files2fs.comm.init(proto::writedst::RequestInit {
                    dev_size,
                    fstype: fstype.into(),
                })?;
            } else {
                unreachable!();
            }
        }

        if children.tar2files.locked {
            children.tar2files.unlock_with(1)?;
        }

        info!("writing files for {}", self.transfer.dst);

        let mut current_size = 0;

        let dirs: Vec<String> = self
            .transfer
            .files
            .files
            .iter()
            .filter_map(|(path, fi)| {
                if fi.ftype == FileType::Directory && !(path.is_empty() || *path == "/") {
                    Some(path.clone())
                } else {
                    None
                }
            })
            .collect();
        for dir in dirs {
            if let Err(err) = self.file_to_dst(comm, children, &dir, &mut current_size) {
                if err.is::<BadReadSize>() || err.is::<BadAbort>() {
                    return Err(err);
                }
                error!("couldn't copy file '{dir}': {err}");
                self.transfer.files.set_error(&dir);
            };
        }

        let files: Vec<String> = self
            .transfer
            .files
            .files
            .iter()
            .filter_map(|(path, fi)| {
                if fi.ftype == FileType::Regular
                    && !(self.transfer.analyze && fi.status != FileStatus::Clean)
                {
                    Some(path.clone())
                } else {
                    None
                }
            })
            .collect();
        for file in files {
            if let Err(err) = self.file_to_dst(comm, children, &file, &mut current_size) {
                if err.is::<BadReadSize>() || err.is::<BadAbort>() {
                    return Err(err);
                }
                error!("couldn't copy file '{file}': {err}");
                self.transfer.files.set_error(&file);
            };
        }

        if let Some(ref confreport) = self.config.report
            && confreport.write_dest
        {
            let report = self.transfer.to_report("success");
            let (dst_writer, report_path) = match &self.transfer.dst {
                Device::Network(_) | Device::Command(_) => {
                    (&mut children.files2cleantar, String::from("config.json"))
                }
                Device::Usb(_) => (
                    &mut children.files2fs,
                    format!("/usbsas-report-{}.json", report.timestamp),
                ),
                Device::LocalDir(_) => unimplemented!(),
            };
            self.write_report(dst_writer, &report, report_path)?;
        }
        match &self.transfer.dst {
            Device::Network(_) | Device::Command(_) => children
                .files2cleantar
                .comm
                .close(proto::writedst::RequestClose {})?,
            Device::Usb(_) => children
                .files2fs
                .comm
                .close(proto::writedst::RequestClose {})?,
            Device::LocalDir(_) => unimplemented!(),
        };
        comm.done(status)?;
        Ok(State::TransferDst(TransferDstState {
            config: self.config,
            transfer: self.transfer,
        }))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("read of '{path}' returned {len}B instead of {asked}B")]
struct BadReadSize {
    path: String,
    len: usize,
    asked: u64,
}

/// Check that a read of `asked` bytes of `path` returned `data`.
fn check_read_size(path: &str, data: &[u8], asked: u64) -> Result<()> {
    if data.len() as u64 != asked {
        return Err(BadReadSize {
            path: path.into(),
            len: data.len(),
            asked,
        }
        .into());
    }
    Ok(())
}

/// Make `writer` drop the file it's writing, after a read error. An error here
/// means the writer can't go on: it's returned, which aborts the transfer.
fn abort_file(writer: &mut UsbsasChild<ComRqWriteDst>, path: &str) -> Result<()> {
    writer
        .comm
        .abortfile(proto::writedst::RequestAbortFile { path: path.into() })
        .map_err(|err| BadAbort(path.into(), err))?;
    Ok(())
}

/// A writer couldn't drop a partial file, the transfer is aborted.
#[derive(Debug, thiserror::Error)]
#[error("couldn't drop partial file '{0}': {1}, aborting transfer")]
struct BadAbort(String, std::io::Error);

impl WriteDstFileState {
    /// Copy a file from the session tar to the destination writer.
    fn file_to_dst(
        &self,
        comm: &mut impl ProtoRespUsbsas,
        children: &mut Children,
        path: &str,
        current_size: &mut u64,
    ) -> Result<()> {
        let (dst_writer, status) = match &self.transfer.dst {
            Device::Network(_) | Device::Command(_) => {
                (&mut children.files2cleantar, Status::MkArchive)
            }
            Device::Usb(_) => (&mut children.files2fs, Status::MkFs),
            Device::LocalDir(_) => unimplemented!(),
        };

        let fileinfo = self.transfer.files.files.get(path).unwrap();
        dst_writer.comm.newfile(proto::writedst::RequestNewFile {
            path: path.into(),
            size: fileinfo.size,
            ftype: fileinfo.ftype.into(),
            timestamp: fileinfo.timestamp,
        })?;

        let mut size = fileinfo.size;
        let mut offset: u64 = 0;
        while size > 0 {
            let size_todo = if size < READ_FILE_MAX_SIZE {
                size
            } else {
                READ_FILE_MAX_SIZE
            };
            let rep = match children
                .tar2files
                .comm
                .readfile(proto::files::RequestReadFile {
                    path: path.to_string(),
                    offset,
                    size: size_todo,
                }) {
                Ok(rep) => rep,
                Err(err) => {
                    // Drop the partial file, the next ones can be written
                    abort_file(dst_writer, path)?;
                    return Err(err.into());
                }
            };
            check_read_size(path, &rep.data, size_todo)?;
            dst_writer
                .comm
                .writefile(proto::writedst::RequestWriteFile {
                    path: path.into(),
                    offset,
                    data: rep.data,
                })?;
            offset += size_todo;
            size -= size_todo;
            *current_size += size_todo;
            comm.status(
                *current_size,
                self.transfer.selected_size.unwrap_or(*current_size),
                false,
                status,
            )?;
        }
        dst_writer.comm.endfile(proto::writedst::RequestEndFile {
            path: path.to_string(),
        })?;
        Ok(())
    }
}

/// Sends the result to its destination: writes the file system on the USB
/// device, uploads the tar or executes the command. Then runs the post copy
/// command if configured.
pub struct TransferDstState {
    config: Config,
    transfer: Transfer,
}

impl RunState for TransferDstState {
    fn run(self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        info!("transferring to {}", self.transfer.dst);
        match self.transfer.dst {
            Device::Usb(_) => self.write_fs(comm, children)?,
            Device::Network(_) => self.upload(comm, children)?,
            Device::Command(_) => self.exec_cmd(comm, children)?,
            Device::LocalDir(_) => unimplemented!(),
        }

        if self.config.post_copy.is_some() {
            let ftype = if matches!(self.transfer.dst, Device::Usb(_)) {
                OutFileType::Fs
            } else {
                OutFileType::Tar
            };
            info!("executing post copy command");
            children
                .cmdexec
                .comm
                .postcopyexec(proto::cmdexec::RequestPostCopyExec {
                    outfiletype: ftype.into(),
                })?;
        }

        let report = self.transfer.to_report("success");
        comm.done(Status::AllDone)?;
        info!(
            "transfer of user '{}' from {} to {} done: {} file(s) copied, {} filtered, {} rejected, {} in error, {} beyond max depth",
            self.transfer.userid,
            self.transfer.src,
            self.transfer.dst,
            report.file_names.len(),
            report.filtered.len(),
            report.rejected.len(),
            report.errors.len(),
            report.depth_exceeded.len()
        );
        Ok(State::End(EndState {
            report: Some(report),
        }))
    }
}

impl TransferDstState {
    fn write_fs(&self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<()> {
        self.forward_bitvec(children)?;
        children
            .fs2dev
            .comm
            .writefs(proto::fs2dev::RequestWriteFs {})?;
        self.forward_status(comm, &mut children.fs2dev.comm)?;
        Ok(())
    }

    fn upload(&self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<()> {
        if let Device::Network(network) = &self.transfer.dst {
            children
                .uploader
                .comm
                .upload(proto::uploader::RequestUpload {
                    id: self.transfer.userid.clone(),
                    network: Some(network.clone()),
                })?;
            self.forward_status(comm, &mut children.uploader.comm)?;
        } else {
            bail!("Destination isn't a network")
        }
        Ok(())
    }

    fn exec_cmd(&self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<()> {
        debug!("exec cmd");
        comm.status(0, 0, false, Status::ExecCmd)?;
        children.cmdexec.comm.exec(proto::cmdexec::RequestExec {})?;
        comm.done(Status::ExecCmd)?;
        Ok(())
    }
}

/// Copies every sector of a USB device to `usbsas_imgdisk_<id>.img` in
/// `out_directory`.
pub struct ImgDiskState {
    device: UsbDevice,
    config: Config,
}

impl RunState for ImgDiskState {
    fn run(mut self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        info!("disk image of USB device '{}'", self.device);
        comm.imgdisk(proto::usbsas::ResponseImgDisk {})?;
        let rep = children
            .scsi2files
            .comm
            .opendevice(proto::files::RequestOpenDevice {
                busnum: self.device.busnum,
                devnum: self.device.devnum,
            })?;
        let (block_size, dev_size) = (rep.block_size, rep.dev_size);
        check_disk_geometry(dev_size, block_size)?;
        self.device.block_size = Some(block_size);
        self.device.dev_size = Some(dev_size);

        if let Some(space) = self.config.available_space
            && dev_size > space
        {
            bail!("Not enough space ({space}B available for a {dev_size}B disk image)");
        }

        children
            .files2fs
            .comm
            .writeraw(proto::writedst::RequestWriteRaw {})?;

        let mut todo = dev_size;
        let mut sector_count = READ_FILE_MAX_SIZE / block_size;
        let mut offset = 0;
        loop {
            if todo < READ_FILE_MAX_SIZE {
                sector_count = todo / block_size;
            }
            let rep = children
                .scsi2files
                .comm
                .readsectors(proto::files::RequestReadSectors {
                    offset,
                    count: sector_count,
                })?;
            check_read_size(
                &format!("sectors {offset}+{sector_count}"),
                &rep.data,
                sector_count * block_size,
            )?;
            children
                .files2fs
                .comm
                .writedata(proto::writedst::RequestWriteData { data: rep.data })?;
            offset += sector_count;
            todo -= sector_count * block_size;
            let current = offset * block_size;
            let done = current == dev_size;
            comm.status(current, dev_size, done, Status::DiskImg)?;
            if done {
                break;
            }
        }
        let report = crate::report_diskimg(self.device);

        let session_id = self.config.session_id.unwrap();
        let img_path = format!(
            "{}/usbsas_imgdisk_{}.img",
            self.config.out_directory, session_id
        );
        std::fs::rename(
            format!("{}/usbsas_{}.img", self.config.out_directory, session_id),
            &img_path,
        )?;

        info!("disk image done ({dev_size}B): {img_path}");
        comm.done(Status::AllDone)?;
        Ok(State::End(EndState {
            report: Some(report),
        }))
    }
}

/// Check that `out_directory` doesn't already hold `max_disk_images` disk
/// images.
fn check_disk_images(config: &Config) -> Result<()> {
    let count = config.disk_images.unwrap_or(0);
    if count >= config.max_disk_images {
        bail!(
            "Too many disk images ({count}, max {}), remove some first",
            config.max_disk_images
        );
    }
    Ok(())
}

/// Check the geometry of a device to image, as reported by scsi2files.
fn check_disk_geometry(dev_size: u64, block_size: u64) -> Result<()> {
    if block_size == 0 || block_size > READ_FILE_MAX_SIZE || !dev_size.is_multiple_of(block_size) {
        bail!("Bad device geometry (size: {dev_size}B, block size: {block_size}B)");
    }
    Ok(())
}

/// Wipes a USB device (fills it with zeros unless `quick`) and writes a new
/// empty file system on it.
pub struct WipeState {
    device: UsbDevice,
    quick: bool,
    outfstype: FsType,
}

impl RunState for WipeState {
    fn run(self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        info!(
            "wipe of USB device '{}' (fs: {}, secure: {})",
            self.device,
            self.outfstype.as_str_name(),
            !self.quick
        );
        debug!("wipe device: {:#?}", self.device);

        comm.wipe(proto::usbsas::ResponseWipe {})?;

        // unlock fs2dev
        children
            .fs2dev
            .unlock_with((u64::from(self.device.devnum) << 32) | u64::from(self.device.busnum))?;
        if !self.quick {
            children.fs2dev.comm.wipe(proto::fs2dev::RequestWipe {})?;
            self.forward_status(comm, &mut children.fs2dev.comm)?;
        } else {
            comm.done(Status::MkFs)?;
        }

        let dev_size = children
            .fs2dev
            .comm
            .devsize(proto::fs2dev::RequestDevSize {})?
            .size;
        children.files2fs.comm.init(proto::writedst::RequestInit {
            dev_size,
            fstype: self.outfstype.into(),
        })?;
        children
            .files2fs
            .comm
            .close(proto::writedst::RequestClose {})?;
        self.forward_bitvec(children)?;
        children
            .fs2dev
            .comm
            .writefs(proto::fs2dev::RequestWriteFs {})?;
        self.forward_status(comm, &mut children.fs2dev.comm)?;
        let report = crate::report_wipe(self.device);
        info!("wipe done");
        comm.done(Status::AllDone)?;
        Ok(State::End(EndState {
            report: Some(report),
        }))
    }
}

/// Last state: the operation is over (or failed), the client can still get
/// the report and list devices until it sends `End`.
pub struct EndState {
    pub report: Option<TransferReport>,
}

impl RunState for EndState {
    fn run(mut self, comm: &mut impl ProtoRespUsbsas, children: &mut Children) -> Result<State> {
        let mut devices = HashMap::new();
        // Encoded once, sent in chunks requested by offset
        let report = proto::usbsas::ResponseReport::encode_report(self.report.as_ref());
        loop {
            match comm.recv_req()? {
                Msg::Devices(req) => self
                    .devices(comm, children, req.include_alt, &mut devices)
                    .context("listing devices")?,
                Msg::Report(req) => {
                    debug!("handle req report (offset {})", req.offset);
                    match proto::usbsas::ResponseReport::chunk(
                        &report,
                        req.offset,
                        REPORT_CHUNK_MAX_SIZE,
                    ) {
                        Some(chunk) => comm.report(chunk)?,
                        None => comm.error(format!(
                            "report offset {} past its size {}",
                            req.offset,
                            report.len()
                        ))?,
                    }
                }
                Msg::End(_) => {
                    info!("session ended by client");
                    children.end_wait_all(comm)?;
                    break;
                }
                unxp => {
                    comm.error(format!("Unexpected request: {unxp:?}"))?;
                    continue;
                }
            };
        }
        Ok(State::Exit)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BadReadSize, InitState, apply_analyzer_report, check_disk_geometry, check_disk_images,
        check_read_size,
    };
    use crate::{Devices, FileInfo, FileStatus, TransferFiles};
    use usbsas_proto::{
        common::{
            AnalyzeReport, Command, FileStatus as AnalyzerVerdict, FileType, FsType, LocalDir,
            Network, UsbDevice, device::Device,
        },
        usbsas::RequestInitTransfer,
    };
    use usbsas_utils::READ_FILE_MAX_SIZE;

    fn file(ftype: FileType, size: u64, status: FileStatus) -> FileInfo {
        FileInfo {
            size,
            ftype,
            timestamp: 0,
            status,
            cksum: None,
        }
    }

    #[test]
    fn analyzer_report() {
        let mut files = TransferFiles::new();
        for (path, ftype, size, status) in [
            ("/clean", FileType::Regular, 1, FileStatus::Unknown),
            ("/dir", FileType::Directory, 0, FileStatus::Unknown),
            ("/dir/dirty", FileType::Regular, 10, FileStatus::Unknown),
            ("/dir/missing", FileType::Regular, 100, FileStatus::Unknown),
            ("/unknown", FileType::Regular, 1000, FileStatus::Unknown),
            ("/failed", FileType::Regular, 10000, FileStatus::Error),
        ] {
            files.add(path, file(ftype, size, status));
        }
        let mut report = AnalyzeReport {
            version: Some(2),
            ..Default::default()
        };
        for (path, verdict) in [
            ("clean", "CLEAN"),
            // the directory itself isn't changed
            ("dir", "DIRTY"),
            ("dir/dirty", "DIRTY"),
            ("unknown", "ERROR"),
            // the file wasn't read, it stays in error
            ("failed", "CLEAN"),
            ("not/selected", "CLEAN"),
        ] {
            report.files.insert(
                path.into(),
                AnalyzerVerdict {
                    status: verdict.into(),
                    ..Default::default()
                },
            );
        }

        // dirty, without verdict or with an unknown one
        assert_eq!(apply_analyzer_report(&mut files, &report), 1110);
        let status = |path: &str| files.files[path].status.clone();
        assert_eq!(status("/clean"), FileStatus::Clean);
        assert_eq!(status("/dir"), FileStatus::Unknown);
        assert_eq!(status("/dir/dirty"), FileStatus::Dirty);
        assert_eq!(status("/dir/missing"), FileStatus::Dirty);
        assert_eq!(status("/unknown"), FileStatus::Dirty);
        assert_eq!(status("/failed"), FileStatus::Error);
        assert!(!files.contains("/not/selected"));

        // the report lists the clean file only, rejects the others
        let report = crate::report("t", "success", None, None, None, Some(&files), None);
        assert_eq!(report.file_names, ["/clean"]);
        assert_eq!(report.rejected, ["dir/dirty", "dir/missing", "unknown"]);
        assert_eq!(report.errors, ["/failed"]);
    }

    #[test]
    fn disk_geometry() {
        for (dev_size, block_size) in [
            (0, 512),
            (512 * 1000, 512),
            (4096 * 3, 4096),
            (READ_FILE_MAX_SIZE * 2, READ_FILE_MAX_SIZE),
        ] {
            assert!(
                check_disk_geometry(dev_size, block_size).is_ok(),
                "{dev_size} {block_size}"
            );
        }
        for (dev_size, block_size) in [
            (0, 0),
            (512, 0),
            (512 * 1000 + 1, 512),
            (READ_FILE_MAX_SIZE * 2, READ_FILE_MAX_SIZE * 2),
        ] {
            assert!(
                check_disk_geometry(dev_size, block_size).is_err(),
                "{dev_size} {block_size}"
            );
        }
    }

    #[test]
    fn disk_images_limit() {
        let mut config = usbsas_config::conf_parse("").unwrap();
        // not counted: allowed
        assert!(check_disk_images(&config).is_ok());
        for (count, ok) in [(0, true), (2, true), (3, false), (4, false)] {
            config.disk_images = Some(count);
            assert_eq!(check_disk_images(&config).is_ok(), ok, "{count}");
        }
        config.max_disk_images = 0;
        config.disk_images = Some(0);
        assert!(check_disk_images(&config).is_err());
    }

    fn usb(devnum: u32, is_src: bool, is_dst: bool) -> Device {
        Device::Usb(UsbDevice {
            busnum: 1,
            devnum,
            is_src,
            is_dst,
            ..Default::default()
        })
    }

    #[test]
    fn init_checks() {
        let state = InitState {
            config: usbsas_config::conf_parse("").unwrap(),
            plugged_devices: Vec::new(),
        };
        let devices: Devices = [
            usb(1, true, true),
            usb(2, true, true),
            usb(3, false, true),
            usb(4, true, false),
            Device::Network(Network {
                url: "http://src".into(),
                is_src: true,
                ..Default::default()
            }),
            Device::Network(Network {
                url: "http://dst".into(),
                is_dst: true,
                ..Default::default()
            }),
            Device::LocalDir(LocalDir {
                path: "/dir".into(),
                is_src: true,
                ..Default::default()
            }),
            Device::Command(Command {
                bin: "cmd".into(),
                is_dst: true,
                ..Default::default()
            }),
        ]
        .into_iter()
        .map(|device| (device.id(), device))
        .collect();
        let id = |device: &Device| device.id();
        let (usb1, usb2, usb_dst, usb_src) = (
            id(&usb(1, true, true)),
            id(&usb(2, true, true)),
            id(&usb(3, false, true)),
            id(&usb(4, true, false)),
        );
        let find = |pred: fn(&Device) -> bool| *devices.iter().find(|(_, d)| pred(d)).unwrap().0;
        let net_src = find(|d| matches!(d, Device::Network(n) if n.is_src));
        let net_dst = find(|d| matches!(d, Device::Network(n) if n.is_dst));
        let dir = find(|d| matches!(d, Device::LocalDir(_)));
        let cmd = find(|d| matches!(d, Device::Command(_)));
        let user = Some(String::from("user"));
        let fat = Some(FsType::Fat as i32);
        let req = |source, destination, fstype, pin: Option<&str>| RequestInitTransfer {
            source,
            destination,
            fstype,
            pin: pin.map(String::from),
        };

        // accepted, the file system is given for USB destinations only
        for (request, expected) in [
            (req(usb1, usb2, fat, None), Some(FsType::Fat)),
            (
                req(usb1, usb_dst, Some(FsType::Ntfs as i32), None),
                Some(FsType::Ntfs),
            ),
            (req(usb_src, usb1, fat, None), Some(FsType::Fat)),
            (req(usb1, net_dst, None, None), None),
            (req(usb1, cmd, None, None), None),
            (req(dir, usb1, fat, None), Some(FsType::Fat)),
            (req(net_src, usb1, fat, Some("1234")), Some(FsType::Fat)),
            (req(net_src, cmd, None, Some("1234")), None),
        ] {
            assert_eq!(
                state.init_checks(&request, user.clone(), &devices).unwrap(),
                expected,
                "{request:?}"
            );
        }

        // refused
        for (request, user, msg) in [
            (req(usb1, usb2, fat, None), None, "Unidentified"),
            (
                req(usb1, 42, fat, None),
                user.clone(),
                "No matching device(s) for transfer",
            ),
            (
                req(42, usb1, fat, None),
                user.clone(),
                "No matching device(s) for transfer",
            ),
            (
                req(usb1, usb1, fat, None),
                user.clone(),
                "Source and destination are the same device",
            ),
            (
                req(usb_dst, usb1, fat, None),
                user.clone(),
                "Selected source device error",
            ),
            (
                req(cmd, usb1, fat, None),
                user.clone(),
                "Selected source device error",
            ),
            (
                req(usb1, usb_src, fat, None),
                user.clone(),
                "Selected destination device error",
            ),
            (
                req(usb1, dir, None, None),
                user.clone(),
                "Selected destination device error",
            ),
            (
                req(net_src, usb1, fat, None),
                user.clone(),
                "Transfer from network requested without pin",
            ),
            (
                req(net_src, net_dst, None, Some("1234")),
                user.clone(),
                "Network to network transfer not supported",
            ),
            (
                req(usb1, usb2, None, None),
                user.clone(),
                "USB dest requested but no fstype specified",
            ),
        ] {
            let err = state.init_checks(&request, user, &devices).unwrap_err();
            assert_eq!(err.to_string(), msg, "{request:?}");
        }
        // unknown file system
        assert!(
            state
                .init_checks(&req(usb1, usb2, Some(42), None), user, &devices)
                .is_err()
        );
    }

    #[test]
    fn read_size() {
        assert!(check_read_size("/a", &[0; 10], 10).is_ok());
        assert!(check_read_size("/a", &[], 0).is_ok());
        for (len, asked) in [(9, 10), (11, 10), (0, 10)] {
            let err = check_read_size("/a", &vec![0; len], asked).unwrap_err();
            // Recognized by the copy loops, which abort the transfer
            assert!(err.is::<BadReadSize>());
            assert_eq!(
                err.to_string(),
                format!("read of '/a' returned {len}B instead of {asked}B")
            );
        }
    }
}
