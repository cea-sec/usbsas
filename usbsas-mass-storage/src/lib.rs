//! Mass storage structs used by usbsas processes.
//!
//! - [`MassStorage`] accesses a USB device with SCSI commands (dev2scsi,
//!   fs2dev).
//! - [`MassStorageComm`] reads sectors from dev2scsi (scsi2files).

// `forbid` isn't possible: rusb's `open_device_with_fd` is `unsafe`. That call
// is the only one allowed.
#![deny(unsafe_code)]

use positioned_io2::ReadAt;
use rusb::{DeviceHandle, Direction, GlobalContext, TransferType, UsbContext};
use std::{
    fs::File,
    io::{self, ErrorKind, Read, Seek, SeekFrom},
    os::unix::io::AsRawFd,
    sync::{Arc, RwLock},
    time::Duration,
};
use thiserror::Error;
use usbsas_comm::{ComRqScsi, ProtoReqScsi};
use usbsas_proto as proto;
use usbsas_scsi::{ScsiUsb, UsbTransport};

/// Errors of this crate.
#[derive(Error, Debug)]
pub enum Error {
    #[error("io error: {0}")]
    IO(#[from] std::io::Error),
    #[error("rusb error: {0}")]
    Rusb(#[from] rusb::Error),
    #[error("scsi error: {0}")]
    Scsi(#[from] usbsas_scsi::Error),
    #[error("{0}")]
    Error(String),
}
/// Result type of this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Reads of at most this number of sectors are cached by [`MassStorageComm`].
pub const MAX_SECTORS_COUNT_CACHE: u64 = 8;
/// Maximum size of the data cached by [`MassStorageComm`].
pub const CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
const MSC_SUBCLASS_RBC: u8 = 0x1; // Reduced Block Commands
const MSC_SUBCLASS_MMC5: u8 = 0x2; // Multi-Media Commands (CD/DVD)
const MSC_SUBCLASS_SCSI_TR: u8 = 0x6; // SCSI transparent command set
const MSC_PROTOCOL_CLASS_BULK_ONLY: u8 = 0x50;

/// Mass storage struct used by dev2scsi
///
/// USB mass storage device accessed with SCSI commands over bulk transfers.
/// Reads (`Read`, `ReadAt`) must be sector aligned.
pub struct MassStorage<H: UsbTransport = DeviceHandle<GlobalContext>> {
    scsiusb: RwLock<ScsiUsb<H>>,
    /// Last logical block address
    pub max_lba: u64,
    /// Sector size in bytes
    pub block_size: u32,
    /// Device size in bytes
    pub dev_size: u64,
    /// Current position for `Read`
    pub pos: u64,
    /// Opened device file, kept open as long as libusb uses it
    _inner: Option<File>,
}

impl<H: UsbTransport> MassStorage<H> {
    /// Initialize the device (reset and retry once on failure) and read its
    /// capacity. Each attempt is limited in time (30 seconds by default).
    /// `file` is kept open as long as the device is used.
    pub fn new(mut scsiusb: ScsiUsb<H>, file: Option<File>) -> Result<Self> {
        let capacity = match scsiusb.init_mass_storage() {
            Ok(capacity) => capacity,
            Err(err) => {
                log::warn!("Error mass storage init: {err}, resetting device and retrying");
                scsiusb.reset_device()?;
                scsiusb.init_mass_storage()?
            }
        };
        if !([0x200, 0x400, 0x800, 0x1000].contains(&capacity.block_size)) {
            return Err(Error::Error("Unsupported block size".into()));
        }
        Ok(MassStorage {
            scsiusb: RwLock::new(scsiusb),
            max_lba: capacity.max_lba,
            block_size: capacity.block_size,
            dev_size: capacity.device_size(),
            pos: 0,
            _inner: file,
        })
    }

    /// Lock the device.
    fn scsiusb(&self) -> io::Result<std::sync::RwLockWriteGuard<'_, ScsiUsb<H>>> {
        self.scsiusb
            .write()
            .map_err(|err| io::Error::other(format!("lock error: {err}")))
    }

    /// Read `count` sectors starting at sector `offset`.
    pub fn read_sectors(&mut self, offset: u64, count: u64, block_size: usize) -> Result<Vec<u8>> {
        Ok(self.scsiusb()?.read_sectors(offset, count, block_size)?)
    }

    /// Write `count` sectors starting at sector `offset` then read back the
    /// last one to check it. `buffer` must be exactly `count` sectors long.
    pub fn scsi_write(&mut self, buffer: &[u8], offset: u64, count: u64) -> Result<()> {
        let block_size = self.block_size as usize;
        if count == 0
            || usize::try_from(count)
                .ok()
                .and_then(|count| count.checked_mul(block_size))
                != Some(buffer.len())
        {
            return Err(Error::Error(format!(
                "write of {} bytes isn't {count} sectors of {block_size} bytes",
                buffer.len()
            )));
        }
        let last = offset
            .checked_add(count - 1)
            .ok_or_else(|| Error::Error("write beyond the last sector".into()))?;
        self.scsiusb()?.write_blocks(buffer, offset, count)?;
        // Read last sector of what we've just written and verify it's ok.
        // Apparently, some devices requires reads between writes to avoid
        // overwriting cache of previous write call. Read call will wait for the
        // cache to be written before returning.
        let mut buf_check = vec![0; block_size];
        self.scsiusb()?.read_blocks(&mut buf_check, last, 1)?;
        if buf_check != buffer[(buffer.len() - block_size)..] {
            return Err(Error::Error("write check failed".into()));
        }
        Ok(())
    }

    /// Read whole sectors at byte position `pos` into `buf`.
    fn read_aligned(&self, pos: u64, buf: &mut [u8]) -> io::Result<()> {
        let block_size = u64::from(self.block_size);
        if !pos.is_multiple_of(block_size) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Read on non sector aligned",
            ));
        }
        if !(buf.len() as u64).is_multiple_of(block_size) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Read on non sector size",
            ));
        }
        let data = self.scsiusb()?.read_sectors(
            pos / block_size,
            buf.len() as u64 / block_size,
            self.block_size as usize,
        )?;
        if data.len() != buf.len() {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                format!("read {} bytes instead of {}", data.len(), buf.len()),
            ));
        }
        buf.copy_from_slice(&data);
        Ok(())
    }
}

impl MassStorage {
    /// Use an opened `/dev/bus/usb/BBB/DDD` file: find a bulk only mass storage
    /// interface (SCSI transparent, RBC or MMC-5), detach the kernel driver,
    /// claim the interface and initialize the device.
    pub fn from_opened_file(file: File) -> Result<Self> {
        rusb::disable_device_discovery()?;
        if !rusb::supports_detach_kernel_driver() {
            return Err(Error::Error(
                "libusb doesn't support detaching the kernel driver".into(),
            ));
        }

        let context = rusb::GlobalContext::default();
        // SAFETY: `file` is an open usbdevfs file. It is moved into the
        // returned `MassStorage` (`_inner`), which drops the handle before it,
        // and on errors `handle` (a later local) is dropped before `file`.
        #[allow(unsafe_code)]
        let handle = unsafe { context.open_device_with_fd(file.as_raw_fd())? };
        for interface in handle.device().active_config_descriptor()?.interfaces() {
            for desc in interface.descriptors() {
                let mut endpoints: [Option<u8>; 2] = [None; 2];
                if desc.class_code() == rusb::constants::LIBUSB_CLASS_MASS_STORAGE
                    && (desc.sub_class_code() == MSC_SUBCLASS_RBC
                        || desc.sub_class_code() == MSC_SUBCLASS_MMC5
                        || desc.sub_class_code() == MSC_SUBCLASS_SCSI_TR)
                    && desc.protocol_code() == MSC_PROTOCOL_CLASS_BULK_ONLY
                {
                    for endp in desc.endpoint_descriptors() {
                        if endp.transfer_type() == TransferType::Bulk {
                            if endp.direction() == Direction::In {
                                endpoints[0] = Some(endp.address());
                            }
                            if endp.direction() == Direction::Out {
                                endpoints[1] = Some(endp.address());
                            }
                        }
                    }

                    if let [Some(ep0), Some(ep1)] = endpoints {
                        handle.set_auto_detach_kernel_driver(true)?;
                        handle.claim_interface(interface.number())?;
                        let scsiusb = ScsiUsb::new(
                            handle,
                            interface.number(),
                            desc.setting_number(),
                            ep0,
                            ep1,
                            Duration::from_secs(30),
                        );
                        return MassStorage::new(scsiusb, Some(file));
                    }
                }
            }
        }
        Err(Error::Error("Couldn't init libusb with opened file".into()))
    }
}

impl<H: UsbTransport> Read for MassStorage<H> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let end = self
            .pos
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "read beyond u64"))?;
        self.read_aligned(self.pos, buf)?;
        self.pos = end;
        Ok(buf.len())
    }
}

impl<H: UsbTransport> Seek for MassStorage<H> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match pos {
            SeekFrom::Start(pos) => {
                self.pos = pos;
            }
            _ => {
                return Err(io::Error::new(ErrorKind::InvalidInput, "Unsupported seek"));
            }
        }
        Ok(self.pos)
    }
}

impl<H: UsbTransport> ReadAt for MassStorage<H> {
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.read_exact_at(pos, buf)?;
        Ok(buf.len())
    }

    fn read_exact_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read_aligned(pos, buf)
    }
}

/// mass storage struct used by scsi2files
///
/// Reads sectors from dev2scsi. Positions are relative to the start of the
/// opened partition and don't need to be sector aligned.
pub struct MassStorageComm {
    /// Sector size in bytes
    pub block_size: u32,
    /// Current position in the partition, in bytes
    pub seek: u64,
    /// Device size in bytes
    pub dev_size: u64,
    /// Opened partition, `Read` and `ReadAt` are limited to it
    partition: Option<Partition>,
    /// Channel to dev2scsi
    // RwLock because we need to impl ReadAt which takes a non mut ref
    pub comm: Arc<RwLock<ComRqScsi>>,
    /// Small cache to avoid reading the same sectors multiple time
    cache: RwLock<ReadCache>,
}

/// Partition opened by [`MassStorageComm::open_partition`].
#[derive(Debug, Clone, Copy)]
struct Partition {
    /// First sector
    sector_start: u64,
    /// Size in bytes
    size: u64,
}

/// LRU cache of small reads, keyed by `(offset, count)` and bounded by the
/// size of the cached data (the number of entries depends on the sector size).
struct ReadCache {
    lru: lru::LruCache<(u64, u64), Vec<u8>>,
    bytes: usize,
    max_bytes: usize,
}

impl ReadCache {
    fn new(max_bytes: usize) -> Self {
        ReadCache {
            lru: lru::LruCache::unbounded(),
            bytes: 0,
            max_bytes,
        }
    }

    fn get(&mut self, key: &(u64, u64)) -> Option<Vec<u8>> {
        self.lru.get(key).cloned()
    }

    fn put(&mut self, key: (u64, u64), data: Vec<u8>) {
        if data.len() > self.max_bytes {
            return;
        }
        self.bytes += data.len();
        if let Some(old) = self.lru.put(key, data) {
            self.bytes -= old.len();
        }
        while self.bytes > self.max_bytes
            && let Some((_, old)) = self.lru.pop_lru()
        {
            self.bytes -= old.len();
        }
    }
}

impl MassStorageComm {
    /// New reader using `comm` to talk to dev2scsi. Sizes must be set once
    /// known, then a partition opened to use `Read` and `ReadAt`.
    pub fn new(comm: ComRqScsi) -> Self {
        MassStorageComm {
            block_size: 0,
            seek: 0,
            dev_size: 0,
            partition: None,
            comm: Arc::new(RwLock::new(comm)),
            cache: RwLock::new(ReadCache::new(CACHE_MAX_BYTES)),
        }
    }

    /// Lock the channel to dev2scsi.
    pub fn comm(&self) -> Result<std::sync::RwLockWriteGuard<'_, ComRqScsi>> {
        self.comm
            .write()
            .map_err(|err| Error::Error(format!("comm lock error: {err}")))
    }

    /// Read `count` sectors starting at sector `offset` of the device (not of
    /// the partition).
    pub fn read_sectors(&self, offset: u64, count: u64) -> io::Result<Vec<u8>> {
        let cache = || {
            self.cache
                .write()
                .map_err(|err| io::Error::other(format!("cache lock error: {err}")))
        };
        // Don't cache data if we're reading a lot of sectors,
        // it's probably a file (only read once) and not FS stuff
        if count <= MAX_SECTORS_COUNT_CACHE
            && let Some(data) = cache()?.get(&(offset, count))
        {
            return Ok(data);
        }
        let rep = self
            .comm
            .write()
            .map_err(|err| io::Error::other(format!("comm lock error: {err}")))?
            .readsectors(proto::scsi::RequestReadSectors { offset, count })?;
        let expected = count.checked_mul(u64::from(self.block_size));
        if expected != Some(rep.data.len() as u64) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "dev2scsi sent {} bytes for {count} sectors of {} bytes",
                    rep.data.len(),
                    self.block_size
                ),
            ));
        }
        if count <= MAX_SECTORS_COUNT_CACHE {
            cache()?.put((offset, count), rep.data.clone());
        }
        Ok(rep.data)
    }

    /// Open the partition of `size` bytes starting at sector `sector_start`
    /// `Read`, `Seek` and `ReadAt` are relative to it and can't read outside of
    /// it.
    pub fn open_partition(&mut self, sector_start: u64, size: u64) -> io::Result<()> {
        let block_size = u64::from(self.block_size);
        if block_size == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "unknown sector size",
            ));
        }
        let end = sector_start
            .checked_mul(block_size)
            .and_then(|start| start.checked_add(size));
        if end.is_none_or(|end| end > self.dev_size) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "partition of {size}B at sector {sector_start} is beyond the end of the device"
                ),
            ));
        }
        self.partition = Some(Partition { sector_start, size });
        self.seek = 0;
        Ok(())
    }

    /// The opened partition.
    fn partition(&self) -> io::Result<Partition> {
        self.partition
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "no partition opened"))
    }

    /// Number of bytes that can be read at `pos` of the partition, at most
    /// `len`.
    fn readable(&self, pos: u64, len: usize) -> io::Result<usize> {
        let left = self.partition()?.size.saturating_sub(pos);
        Ok(usize::try_from(left).map_or(len, |left| left.min(len)))
    }

    /// Read `buf.len()` bytes at byte position `pos` of the partition.
    fn read_partition(&self, pos: u64, buf: &mut [u8]) -> io::Result<()> {
        let invalid = |msg: &str| io::Error::new(ErrorKind::InvalidInput, msg.to_string());
        let partition = self.partition()?;
        if pos
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > partition.size)
        {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "read beyond the end of the partition",
            ));
        }
        let block_size = u64::from(self.block_size);
        if block_size == 0 {
            return Err(invalid("unknown sector size"));
        }
        let read_offset = pos % block_size;
        let sectors_to_read = (read_offset + buf.len() as u64).div_ceil(block_size);
        let offset = (pos / block_size)
            .checked_add(partition.sector_start)
            .ok_or_else(|| invalid("read beyond u64"))?;
        let data = self.read_sectors(offset, sectors_to_read)?;
        let read_offset = read_offset as usize;
        buf.copy_from_slice(&data[read_offset..read_offset + buf.len()]);
        Ok(())
    }
}

impl Read for MassStorageComm {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.readable(self.seek, buf.len())?;
        if len == 0 {
            return Ok(0);
        }
        self.read_partition(self.seek, &mut buf[..len])?;
        self.seek += len as u64;
        Ok(len)
    }
}

impl Seek for MassStorageComm {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match pos {
            SeekFrom::Start(pos) => {
                self.seek = pos;
            }
            SeekFrom::Current(pos) => match self.seek.checked_add_signed(pos) {
                Some(result) => {
                    self.seek = result;
                }
                _ => {
                    return Err(io::Error::new(ErrorKind::InvalidInput, "Unsupported seek"));
                }
            },
            SeekFrom::End(pos) => match self.partition()?.size.checked_add_signed(pos) {
                Some(result) => {
                    self.seek = result;
                }
                None => {
                    return Err(io::Error::new(ErrorKind::InvalidInput, "Unsupported seek"));
                }
            },
        }
        Ok(self.seek)
    }
}

// Needed for ext4-rs
impl ReadAt for MassStorageComm {
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.readable(pos, buf.len())?;
        if len == 0 {
            return Ok(0);
        }
        self.read_partition(pos, &mut buf[..len])?;
        Ok(len)
    }

    fn read_exact_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read_partition(pos, buf)
    }
}

#[cfg(test)]
mod tests;
