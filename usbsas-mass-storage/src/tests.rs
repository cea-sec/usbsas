//! Unit tests: [`MassStorage`] runs against a simulated Bulk-Only device, and
//! [`MassStorageComm`] against a fake dev2scsi thread serving an in-memory
//! image over pipes.

use super::*;
use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{Mutex, MutexGuard},
    thread,
};
use usbsas_comm::{ComRpScsi, Comm, ProtoRespCommon, ProtoRespScsi};
use usbsas_proto::scsi::request::Msg;

const EP_IN: u8 = 0x81;
const EP_OUT: u8 = 0x02;

// Simulated USB mass storage device

/// Content of sector `lba` before it is written.
fn pattern(lba: u64, block_size: usize) -> Vec<u8> {
    (0..block_size)
        .map(|i| (lba as u8).wrapping_mul(31) ^ i as u8)
        .collect()
}

#[derive(Default)]
struct DevState {
    block_size: u32,
    blocks: u64,
    /// Written sectors, the others hold `pattern()`
    written: HashMap<u64, Vec<u8>>,
    /// TEST UNIT READY fails (medium not present) until a USB reset
    not_ready_until_reset: bool,
    /// The first byte of every written sector is flipped
    corrupt_writes: bool,
    bulk_in: std::collections::VecDeque<Vec<u8>>,
    /// Pending WRITE: tag, lba, expected length, received data
    pending_out: Option<(u32, u64, usize, Vec<u8>)>,
    sense: (u8, u8),
    usb_resets: u32,
    /// (opcode, lba, blocks) of the READ and WRITE commands
    io: Vec<(u8, u64, u64)>,
}

impl DevState {
    fn csw(&mut self, tag: u32, residue: usize, status: u8) {
        let mut csw = b"USBS".to_vec();
        csw.extend(tag.to_le_bytes());
        csw.extend((residue as u32).to_le_bytes());
        csw.push(status);
        self.bulk_in.push_back(csw);
    }

    fn data_in(&mut self, tag: u32, len: usize, mut data: Vec<u8>) {
        data.truncate(len);
        let residue = len - data.len();
        self.bulk_in.push_back(data);
        self.csw(tag, residue, 0);
    }

    fn read(&self, lba: u64) -> Vec<u8> {
        self.written
            .get(&lba)
            .cloned()
            .unwrap_or_else(|| pattern(lba, self.block_size as usize))
    }

    fn command(&mut self, cbw: &[u8]) {
        assert_eq!(&cbw[0..4], b"USBC");
        let tag = u32::from_le_bytes(cbw[4..8].try_into().unwrap());
        let len = u32::from_le_bytes(cbw[8..12].try_into().unwrap()) as usize;
        let cdb = &cbw[15..15 + cbw[14] as usize];
        let bs = self.block_size as usize;
        match cdb[0] {
            // INQUIRY: direct access device
            0x12 => self.data_in(tag, len, vec![0; 36]),
            // TEST UNIT READY
            0x00 => {
                if self.not_ready_until_reset {
                    self.sense = (0x2, 0x3a);
                    self.csw(tag, 0, 1);
                } else {
                    self.csw(tag, 0, 0);
                }
            }
            // REQUEST SENSE
            0x03 => {
                let mut data = vec![0; 18];
                data[0] = 0x70;
                data[2] = self.sense.0;
                data[7] = 10;
                data[12] = self.sense.1;
                self.data_in(tag, len, data);
            }
            // READ CAPACITY(10)
            0x25 => {
                let max_lba = (self.blocks - 1).min(u64::from(u32::MAX)) as u32;
                let mut data = max_lba.to_be_bytes().to_vec();
                data.extend(self.block_size.to_be_bytes());
                self.data_in(tag, len, data);
            }
            // READ CAPACITY(16)
            0x9e => {
                let mut data = (self.blocks - 1).to_be_bytes().to_vec();
                data.extend(self.block_size.to_be_bytes());
                data.resize(32, 0);
                self.data_in(tag, len, data);
            }
            // READ / WRITE (10 / 16)
            op @ (0x28 | 0x2a | 0x88 | 0x8a) => {
                let (lba, blocks) = if cdb.len() == 16 {
                    (
                        u64::from_be_bytes(cdb[2..10].try_into().unwrap()),
                        u64::from(u32::from_be_bytes(cdb[10..14].try_into().unwrap())),
                    )
                } else {
                    (
                        u64::from(u32::from_be_bytes(cdb[2..6].try_into().unwrap())),
                        u64::from(u16::from_be_bytes(cdb[7..9].try_into().unwrap())),
                    )
                };
                self.io.push((op, lba, blocks));
                // The host must transfer exactly the blocks of the command
                assert_eq!(blocks as usize * bs, len, "transfer length");
                assert!(
                    lba.checked_add(blocks)
                        .is_some_and(|end| end <= self.blocks),
                    "out of the device"
                );
                if matches!(op, 0x2a | 0x8a) {
                    self.pending_out = Some((tag, lba, len, Vec::new()));
                } else {
                    let data = (lba..lba + blocks).flat_map(|lba| self.read(lba)).collect();
                    self.data_in(tag, len, data);
                }
            }
            op => panic!("unexpected opcode {op:#04x}"),
        }
    }
}

/// The device, its state is shared with the test.
struct SimDevice(Arc<Mutex<DevState>>);

impl SimDevice {
    fn state(&self) -> MutexGuard<'_, DevState> {
        self.0.lock().unwrap()
    }
}

impl UsbTransport for SimDevice {
    fn read_bulk(&self, endpoint: u8, buf: &mut [u8], _: Duration) -> rusb::Result<usize> {
        assert_eq!(endpoint, EP_IN);
        let mut state = self.state();
        let mut data = state.bulk_in.pop_front().expect("nothing to read");
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        if n < data.len() {
            state.bulk_in.push_front(data.split_off(n));
        }
        Ok(n)
    }

    fn write_bulk(&self, endpoint: u8, buf: &[u8], _: Duration) -> rusb::Result<usize> {
        assert_eq!(endpoint, EP_OUT);
        let mut state = self.state();
        let Some((tag, lba, expected, mut received)) = state.pending_out.take() else {
            state.command(buf);
            return Ok(buf.len());
        };
        received.extend_from_slice(buf);
        if received.len() < expected {
            state.pending_out = Some((tag, lba, expected, received));
            return Ok(buf.len());
        }
        let bs = state.block_size as usize;
        for (i, sector) in received.chunks(bs).enumerate() {
            let mut sector = sector.to_vec();
            if state.corrupt_writes {
                sector[0] ^= 0xff;
            }
            state.written.insert(lba + i as u64, sector);
        }
        state.csw(tag, 0, 0);
        Ok(buf.len())
    }

    fn read_control(
        &self,
        _: u8,
        request: u8,
        _: u16,
        _: u16,
        buf: &mut [u8],
        _: Duration,
    ) -> rusb::Result<usize> {
        // GET MAX LUN: one LUN
        assert_eq!(request, 0xfe);
        buf[0] = 0;
        Ok(1)
    }

    fn write_control(
        &self,
        _: u8,
        _: u8,
        _: u16,
        _: u16,
        _: &[u8],
        _: Duration,
    ) -> rusb::Result<usize> {
        Ok(0)
    }

    fn clear_halt(&self, _: u8) -> rusb::Result<()> {
        Ok(())
    }

    fn set_alternate_setting(&self, _: u8, _: u8) -> rusb::Result<()> {
        Ok(())
    }

    fn reset(&self) -> rusb::Result<()> {
        let mut state = self.state();
        state.usb_resets += 1;
        state.not_ready_until_reset = false;
        Ok(())
    }

    fn max_packet_size(&self, _: u8) -> Option<u16> {
        Some(512)
    }
}

/// Device of `blocks` sectors of `block_size` bytes, and its state.
fn sim(block_size: u32, blocks: u64) -> (ScsiUsb<SimDevice>, Dev) {
    let state = Arc::new(Mutex::new(DevState {
        block_size,
        blocks,
        ..Default::default()
    }));
    let scsi = ScsiUsb::new(
        SimDevice(state.clone()),
        0,
        0,
        EP_IN,
        EP_OUT,
        Duration::from_secs(1),
    );
    (scsi, Dev(state))
}

/// State of the simulated device, as seen by the test.
struct Dev(Arc<Mutex<DevState>>);

impl Dev {
    fn state(&self) -> MutexGuard<'_, DevState> {
        self.0.lock().unwrap()
    }

    fn sectors(&self, lba: u64, count: u64) -> Vec<u8> {
        let state = self.state();
        (lba..lba + count).flat_map(|lba| state.read(lba)).collect()
    }

    /// READ and WRITE commands received since the last call.
    fn io(&self) -> Vec<(u8, u64, u64)> {
        std::mem::take(&mut self.state().io)
    }
}

fn mass_storage(block_size: u32, blocks: u64) -> (MassStorage<SimDevice>, Dev) {
    let (scsi, dev) = sim(block_size, blocks);
    (MassStorage::new(scsi, None).unwrap(), dev)
}

// MassStorage: initialization

#[test]
fn new_capacity() {
    for block_size in [512, 1024, 2048, 4096] {
        let (ms, _) = mass_storage(block_size, 1000);
        assert_eq!(ms.block_size, block_size);
        assert_eq!(ms.max_lba, 999);
        assert_eq!(ms.dev_size, 1000 * u64::from(block_size));
        assert_eq!(ms.pos, 0);
    }
}

#[test]
fn new_large_device() {
    // too large for READ CAPACITY(10), READ(16) is used
    let blocks = (1 << 33) + 5;
    let (mut ms, dev) = mass_storage(512, blocks);
    assert_eq!(ms.max_lba, blocks - 1);
    assert_eq!(ms.dev_size, blocks * 512);
    assert_eq!(
        ms.read_sectors(blocks - 1, 1, 512).unwrap(),
        pattern(blocks - 1, 512)
    );
    assert_eq!(dev.io(), [(0x88, blocks - 1, 1)]);
}

#[test]
fn new_unsupported_block_size() {
    for block_size in [256, 520, 513, 8192] {
        let err = MassStorage::new(sim(block_size, 100).0, None)
            .err()
            .unwrap();
        assert_eq!(err.to_string(), "Unsupported block size", "{block_size}");
    }
}

#[test]
fn new_resets_and_retries() {
    let (scsi, dev) = sim(512, 100);
    dev.state().not_ready_until_reset = true;
    let ms = MassStorage::new(scsi, None).unwrap();
    assert_eq!(dev.state().usb_resets, 1);
    assert_eq!(ms.dev_size, 100 * 512);
}

// MassStorage: reads

#[test]
fn read_sectors() {
    let (mut ms, dev) = mass_storage(512, 100);
    assert_eq!(ms.read_sectors(3, 4, 512).unwrap(), dev.sectors(3, 4));
    assert!(ms.read_sectors(3, 0, 512).unwrap().is_empty());
}

#[test]
fn read_and_seek() {
    for block_size in [512u32, 4096] {
        let bs = block_size as usize;
        let (mut ms, dev) = mass_storage(block_size, 100);
        let mut buf = vec![0; 2 * bs];
        ms.read_exact(&mut buf).unwrap();
        assert_eq!(buf, dev.sectors(0, 2));
        ms.read_exact(&mut buf[..bs]).unwrap();
        assert_eq!(buf[..bs], dev.sectors(2, 1));
        assert_eq!(ms.pos, 3 * block_size as u64);

        assert_eq!(
            ms.seek(SeekFrom::Start(10 * bs as u64)).unwrap(),
            10 * bs as u64
        );
        assert_eq!(ms.read(&mut buf).unwrap(), 2 * bs);
        assert_eq!(buf, dev.sectors(10, 2));
    }
}

#[test]
fn read_unaligned() {
    let (mut ms, dev) = mass_storage(4096, 100);
    let mut buf = vec![0; 4096];
    assert_eq!(
        ms.read(&mut buf[..512]).unwrap_err().to_string(),
        "Read on non sector size"
    );
    ms.seek(SeekFrom::Start(512)).unwrap();
    assert_eq!(
        ms.read(&mut buf).unwrap_err().to_string(),
        "Read on non sector aligned"
    );
    // nothing was read, the position didn't move
    assert_eq!(ms.pos, 512);
    assert!(dev.io().is_empty());
}

#[test]
fn seek_unsupported() {
    let (mut ms, _) = mass_storage(512, 100);
    assert!(ms.seek(SeekFrom::Current(512)).is_err());
    assert!(ms.seek(SeekFrom::End(-512)).is_err());
}

#[test]
fn read_beyond_u64() {
    let (mut ms, dev) = mass_storage(512, 100);
    ms.seek(SeekFrom::Start(u64::MAX - 511)).unwrap();
    let mut buf = vec![0; 512];
    assert!(ms.read(&mut buf).is_err());
    assert!(dev.io().is_empty());
}

#[test]
fn read_at() {
    let (ms, dev) = mass_storage(2048, 100);
    let mut buf = vec![0; 3 * 2048];
    assert_eq!(ms.read_at(5 * 2048, &mut buf).unwrap(), 3 * 2048);
    assert_eq!(buf, dev.sectors(5, 3));
    ms.read_exact_at(7 * 2048, &mut buf[..2048]).unwrap();
    assert_eq!(buf[..2048], dev.sectors(7, 1));
    // doesn't move the position
    assert_eq!(ms.pos, 0);
    assert!(ms.read_exact_at(100, &mut buf).is_err());
    assert!(ms.read_exact_at(0, &mut buf[..100]).is_err());
}

// MassStorage: writes

#[test]
fn scsi_write() {
    for block_size in [512u32, 4096] {
        let bs = block_size as usize;
        let (mut ms, dev) = mass_storage(block_size, 100);
        let data: Vec<u8> = (0..3 * bs).map(|i| (i % 251) as u8).collect();
        ms.scsi_write(&data, 10, 3).unwrap();
        assert_eq!(dev.sectors(10, 3), data);
        // the neighbours are untouched
        assert_eq!(dev.sectors(9, 1), pattern(9, bs));
        assert_eq!(dev.sectors(13, 1), pattern(13, bs));
        // written, then the last sector read back
        assert_eq!(dev.io(), [(0x2a, 10, 3), (0x28, 12, 1)]);
    }
}

#[test]
fn scsi_write_last_sector() {
    let (mut ms, dev) = mass_storage(512, 100);
    ms.scsi_write(&[0x42; 512], 99, 1).unwrap();
    assert_eq!(dev.sectors(99, 1), [0x42; 512]);
}

#[test]
fn scsi_write_check_failed() {
    let (mut ms, dev) = mass_storage(512, 100);
    dev.state().corrupt_writes = true;
    let err = ms.scsi_write(&[0x42; 1024], 0, 2).unwrap_err();
    assert_eq!(err.to_string(), "write check failed");
}

#[test]
fn scsi_write_bad_length() {
    let (mut ms, dev) = mass_storage(4096, 100);
    // nothing to write
    assert!(ms.scsi_write(&[], 0, 0).is_err());
    assert!(ms.scsi_write(&[0; 4096], 0, 0).is_err());
    // 512 bytes sectors (as fs2dev counts them) on a 4K device
    assert!(ms.scsi_write(&[0; 8 * 512], 0, 8).is_err());
    assert!(ms.scsi_write(&[0; 512], 0, 1).is_err());
    // shorter or longer than `count` sectors
    assert!(ms.scsi_write(&[0; 4096], 0, 2).is_err());
    assert!(ms.scsi_write(&[0; 3 * 4096], 0, 2).is_err());
    assert!(ms.scsi_write(&[0; 4096], 0, u64::MAX).is_err());
    // last sector beyond u64
    assert!(ms.scsi_write(&[0; 2 * 4096], u64::MAX, 2).is_err());
    // nothing was sent
    assert!(dev.io().is_empty());
}

// MassStorageComm: fake dev2scsi

/// How the fake dev2scsi answers.
#[derive(Clone, Copy, PartialEq)]
enum Answer {
    Ok,
    /// One byte less than asked
    Short,
    /// One byte more than asked
    Long,
    Error,
}

/// dev2scsi serving an image in a thread, which exits when the pipe is closed.
struct FakeDev2Scsi {
    requests: Arc<Mutex<Vec<(u64, u64)>>>,
    answer: Arc<Mutex<Answer>>,
}

fn pipe_files() -> (File, File) {
    let (r, w) = io::pipe().unwrap();
    (File::from(OwnedFd::from(r)), File::from(OwnedFd::from(w)))
}

/// `MassStorageComm` reading `image` with `block_size` sectors, and its
/// dev2scsi.
fn comm(image: Vec<u8>, block_size: u32) -> (MassStorageComm, FakeDev2Scsi) {
    let (rq_in, rp_out) = pipe_files();
    let (rp_in, rq_out) = pipe_files();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let answer = Arc::new(Mutex::new(Answer::Ok));
    let (reqs, ans) = (requests.clone(), answer.clone());
    thread::spawn(move || {
        let mut rp: ComRpScsi = Comm::new(rp_in, rp_out);
        let bs = block_size as usize;
        // until the pipe is closed
        while let Ok(Msg::ReadSectors(req)) = rp.recv_req() {
            reqs.lock().unwrap().push((req.offset, req.count));
            let start = req.offset as usize * bs;
            let end = start + req.count as usize * bs;
            let mut data = image.get(start..end).unwrap_or_default().to_vec();
            match *ans.lock().unwrap() {
                Answer::Ok => (),
                Answer::Short => {
                    data.pop();
                }
                Answer::Long => data.push(0),
                Answer::Error => {
                    rp.error("dev2scsi error").unwrap();
                    continue;
                }
            }
            rp.readsectors(proto::scsi::ResponseReadSectors { data })
                .unwrap();
        }
    });
    let mut ms = MassStorageComm::new(Comm::new(rq_in, rq_out));
    ms.block_size = block_size;
    ms.dev_size = image_len(block_size);
    (ms, FakeDev2Scsi { requests, answer })
}

const IMAGE_SECTORS: u64 = 64;

fn image_len(block_size: u32) -> u64 {
    IMAGE_SECTORS * u64::from(block_size)
}

fn image(block_size: u32) -> Vec<u8> {
    (0..image_len(block_size))
        .map(|i| (i % 253) as u8 ^ (i / 4096) as u8)
        .collect()
}

impl FakeDev2Scsi {
    fn requests(&self) -> Vec<(u64, u64)> {
        std::mem::take(&mut self.requests.lock().unwrap())
    }

    fn answer(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }
}

/// Partition of `sectors` sectors at `start`.
fn partition(ms: &mut MassStorageComm, start: u64, sectors: u64) {
    ms.open_partition(start, sectors * u64::from(ms.block_size))
        .unwrap();
}

// MassStorageComm: reads

#[test]
fn comm_read_unaligned() {
    for block_size in [512u32, 4096] {
        let img = image(block_size);
        let bs = block_size as usize;
        let (mut ms, dev2scsi) = comm(img.clone(), block_size);
        partition(&mut ms, 4, 32);
        let part = &img[4 * bs..];

        let mut buf = vec![0; 100];
        ms.read_exact(&mut buf).unwrap();
        assert_eq!(buf, part[..100]);
        // across two sectors
        ms.seek(SeekFrom::Start(bs as u64 - 10)).unwrap();
        ms.read_exact(&mut buf[..20]).unwrap();
        assert_eq!(buf[..20], part[bs - 10..bs + 10]);
        assert_eq!(ms.seek, bs as u64 + 10);
        // several sectors
        let mut big = vec![0; 3 * bs + 7];
        ms.read_exact(&mut big).unwrap();
        assert_eq!(big, part[bs + 10..4 * bs + 17]);
        assert_eq!(dev2scsi.requests(), [(4, 1), (4, 2), (5, 4)]);
    }
}

#[test]
fn comm_read_at() {
    let img = image(512);
    let (mut ms, dev2scsi) = comm(img.clone(), 512);
    partition(&mut ms, 2, 60);
    let mut buf = vec![0; 1000];
    assert_eq!(ms.read_at(777, &mut buf).unwrap(), 1000);
    assert_eq!(buf, img[1024 + 777..1024 + 1777]);
    ms.read_exact_at(0, &mut buf[..1]).unwrap();
    assert_eq!(buf[0], img[1024]);
    // doesn't move the position
    assert_eq!(ms.seek, 0);
    assert_eq!(dev2scsi.requests(), [(3, 3), (2, 1)]);
}

#[test]
fn comm_read_empty() {
    let (mut ms, _dev2scsi) = comm(image(512), 512);
    partition(&mut ms, 0, 1);
    assert_eq!(ms.read(&mut []).unwrap(), 0);
    ms.seek(SeekFrom::Start(100)).unwrap();
    assert_eq!(ms.read(&mut []).unwrap(), 0);
    assert_eq!(ms.seek, 100);
}

#[test]
fn comm_seek() {
    let (mut ms, _dev2scsi) = comm(image(512), 512);
    partition(&mut ms, 0, 10);
    assert_eq!(ms.seek(SeekFrom::Start(1000)).unwrap(), 1000);
    assert_eq!(ms.seek(SeekFrom::Current(24)).unwrap(), 1024);
    assert_eq!(ms.seek(SeekFrom::Current(-1000)).unwrap(), 24);
    assert_eq!(ms.seek(SeekFrom::Current(-24)).unwrap(), 0);
    assert_eq!(ms.seek(SeekFrom::End(0)).unwrap(), 5120);
    assert_eq!(ms.seek(SeekFrom::End(-120)).unwrap(), 5000);
    assert_eq!(ms.stream_position().unwrap(), 5000);
    // before the start: refused, the position doesn't move
    assert!(ms.seek(SeekFrom::Current(-5001)).is_err());
    assert!(ms.seek(SeekFrom::End(-5121)).is_err());
    assert_eq!(ms.seek, 5000);
    ms.seek(SeekFrom::Start(u64::MAX)).unwrap();
    assert!(ms.seek(SeekFrom::Current(1)).is_err());
}

#[test]
fn comm_read_beyond_u64() {
    let (mut ms, dev2scsi) = comm(image(512), 512);
    partition(&mut ms, 0, 10);
    ms.seek(SeekFrom::Start(u64::MAX - 10)).unwrap();
    let mut buf = [0; 20];
    // past the end of the partition
    assert_eq!(ms.read(&mut buf).unwrap(), 0);
    assert!(ms.read_exact_at(u64::MAX - 10, &mut buf).is_err());
    assert_eq!(ms.read_at(u64::MAX, &mut buf).unwrap(), 0);
    // partition start from an untrusted partition table
    assert!(ms.open_partition(u64::MAX - 1, 10).is_err());
    assert!(ms.open_partition(u64::MAX / 512, 1024).is_err());
    assert!(dev2scsi.requests().is_empty());
}

#[test]
fn comm_unknown_block_size() {
    let (mut ms, dev2scsi) = comm(image(512), 512);
    partition(&mut ms, 0, 10);
    ms.block_size = 0;
    assert!(ms.open_partition(0, 512).is_err());
    let mut buf = [0; 10];
    assert!(ms.read(&mut buf).is_err());
    assert!(ms.read_exact_at(0, &mut buf).is_err());
    assert!(dev2scsi.requests().is_empty());
}

#[test]
fn comm_bad_answers() {
    let img = image(512);
    let (mut ms, dev2scsi) = comm(img.clone(), 512);
    partition(&mut ms, 0, IMAGE_SECTORS);
    let mut buf = vec![0; 600];
    for answer in [Answer::Short, Answer::Long] {
        dev2scsi.answer(answer);
        let err = ms.read_exact_at(0, &mut buf).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        // a single sector read, cached when valid
        assert!(ms.read_exact_at(0, &mut buf[..10]).is_err());
    }
    dev2scsi.answer(Answer::Error);
    let err = ms.read_exact_at(0, &mut buf).unwrap_err();
    assert_eq!(err.to_string(), "dev2scsi error");
    // the bad answers weren't cached
    dev2scsi.answer(Answer::Ok);
    ms.read_exact_at(0, &mut buf).unwrap();
    assert_eq!(buf, img[..600]);
    assert_eq!(ms.seek, 0);
}

// MassStorageComm: partition

#[test]
fn comm_no_partition() {
    let (mut ms, dev2scsi) = comm(image(512), 512);
    let mut buf = [0; 10];
    assert!(ms.read(&mut buf).is_err());
    assert!(ms.read_at(0, &mut buf).is_err());
    assert!(ms.read_exact_at(0, &mut buf).is_err());
    assert!(ms.seek(SeekFrom::End(0)).is_err());
    assert!(dev2scsi.requests().is_empty());
}

#[test]
fn comm_partition_outside_device() {
    for block_size in [512u32, 4096] {
        let (mut ms, dev2scsi) = comm(image(block_size), block_size);
        let bs = u64::from(block_size);
        for (start, size) in [
            (IMAGE_SECTORS, 1),
            (IMAGE_SECTORS - 1, bs + 1),
            (0, IMAGE_SECTORS * bs + 1),
            (u64::MAX / bs + 1, 0),
            (1, u64::MAX),
        ] {
            assert!(ms.open_partition(start, size).is_err(), "{start} {size}");
        }
        // up to the end of the device
        ms.open_partition(0, IMAGE_SECTORS * bs).unwrap();
        ms.open_partition(IMAGE_SECTORS - 1, bs).unwrap();
        ms.open_partition(IMAGE_SECTORS, 0).unwrap();
        assert!(dev2scsi.requests().is_empty());
    }
}

#[test]
fn comm_read_inside_partition() {
    let img = image(512);
    let (mut ms, dev2scsi) = comm(img.clone(), 512);
    partition(&mut ms, 4, 8);
    let part = &img[4 * 512..12 * 512];
    let end = 8 * 512;
    let mut buf = [0; 20];

    // read_exact_at past the end: refused before reading
    let err = ms.read_exact_at(end - 10, &mut buf).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
    assert!(ms.read_exact_at(end, &mut buf[..1]).is_err());
    assert!(dev2scsi.requests().is_empty());

    // read_at and read stop at the end
    assert_eq!(ms.read_at(end - 10, &mut buf).unwrap(), 10);
    assert_eq!(buf[..10], part[end as usize - 10..]);
    assert_eq!(ms.read_at(end, &mut buf).unwrap(), 0);
    assert_eq!(ms.read_at(end + 100, &mut buf).unwrap(), 0);
    ms.seek(SeekFrom::End(-15)).unwrap();
    assert_eq!(ms.read(&mut buf).unwrap(), 15);
    assert_eq!(buf[..15], part[end as usize - 15..]);
    assert_eq!(ms.read(&mut buf).unwrap(), 0);
    assert_eq!(ms.seek, end);
    let mut rest = vec![];
    ms.seek(SeekFrom::Start(end - 600)).unwrap();
    ms.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, part[end as usize - 600..]);
    // a read_exact past the end fails
    ms.seek(SeekFrom::End(-5)).unwrap();
    assert_eq!(
        ms.read_exact(&mut buf).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );

    // only the sectors of the partition were read
    let requests = dev2scsi.requests();
    assert!(!requests.is_empty());
    for (offset, count) in requests {
        assert!(offset >= 4 && offset + count <= 12, "{offset} {count}");
    }
}

#[test]
fn comm_open_partition_resets_position() {
    let img = image(512);
    let (mut ms, _dev2scsi) = comm(img.clone(), 512);
    partition(&mut ms, 0, 10);
    ms.seek(SeekFrom::Start(1000)).unwrap();
    partition(&mut ms, 20, 10);
    assert_eq!(ms.seek, 0);
    let mut buf = [0; 10];
    ms.read_exact(&mut buf).unwrap();
    assert_eq!(buf, img[20 * 512..20 * 512 + 10]);
}

// MassStorageComm: cache

#[test]
fn comm_cache() {
    let img = image(512);
    let (mut ms, dev2scsi) = comm(img.clone(), 512);
    partition(&mut ms, 1, 60);
    let mut buf = vec![0; 8 * 512];
    for _ in 0..3 {
        ms.read_exact_at(10, &mut buf[..100]).unwrap();
        assert_eq!(buf[..100], img[522..622]);
        ms.read_exact_at(0, &mut buf).unwrap();
        assert_eq!(buf, img[512..9 * 512]);
    }
    // more than MAX_SECTORS_COUNT_CACHE sectors: not cached
    let mut big = vec![0; 9 * 512];
    ms.read_exact_at(0, &mut big).unwrap();
    ms.read_exact_at(0, &mut big).unwrap();
    assert_eq!(big, img[512..10 * 512]);
    assert_eq!(dev2scsi.requests(), [(1, 1), (1, 8), (1, 9), (1, 9)]);
}

#[test]
fn read_cache_bounded() {
    let mut cache = ReadCache::new(4096);
    for i in 0..4 {
        cache.put((i, 2), vec![i as u8; 1024]);
    }
    assert_eq!(cache.bytes, 4096);
    assert_eq!(cache.get(&(0, 2)), Some(vec![0; 1024]));
    // evicts the least recently used: 1 (0 was just used)
    cache.put((4, 2), vec![4; 1024]);
    assert_eq!(cache.bytes, 4096);
    assert_eq!(cache.get(&(1, 2)), None);
    assert!(cache.get(&(0, 2)).is_some());
    // a large entry evicts as many as needed
    cache.put((5, 6), vec![5; 3072]);
    assert_eq!(cache.bytes, 4096);
    assert_eq!(cache.lru.len(), 2);
    assert!(cache.get(&(5, 6)).is_some());
    assert!(cache.get(&(0, 2)).is_some());
    // replacing an entry
    cache.put((0, 2), vec![9; 512]);
    assert_eq!(cache.bytes, 3584);
    assert_eq!(cache.get(&(0, 2)), Some(vec![9; 512]));
    // larger than the cache: not cached, nothing evicted
    cache.put((6, 8), vec![6; 4097]);
    assert_eq!(cache.get(&(6, 8)), None);
    assert_eq!(cache.bytes, 3584);
}
