//! Unit tests: the process runs in a thread (from `ChildStarted`, the `Init`
//! state would spawn dev2scsi and sandbox the test) and is driven over pipes
//! as usbsas does. dev2scsi is faked by a thread serving `mock_in_dev.img` of
//! the integration tests (MBR with NTFS, FAT12 and ext4 partitions), or a
//! sparse file, possibly far into a larger device, and can misbehave.

use super::*;
use flate2::bufread::GzDecoder;
use std::{
    fs::File,
    io::{self, BufReader, Read, Write},
    os::{fd::OwnedFd, unix::fs::FileExt},
    sync::{Mutex, OnceLock, mpsc},
    thread::{self, JoinHandle},
    time::Duration,
};
use usbsas_comm::{ComRpScsi, ComRqFiles, Comm, ProtoReqFiles, ProtoRespScsi};
use usbsas_proto::{
    common::{FileInfo, FileType},
    files::{
        ReadDirPages, RequestGetAttr, RequestOpenDevice, RequestOpenPartition, RequestPartitions,
        RequestReadFile, RequestReadSectors, ResponseGetAttr, ResponseOpenDevice,
    },
    scsi::request::Msg as ScsiMsg,
};

const SECTOR: u64 = 512;
const MIB: u64 = 1 << 20;

/// `mock_in_dev.img`, decompressed once.
fn mock_in_dev() -> &'static [u8] {
    static IMG: OnceLock<Vec<u8>> = OnceLock::new();
    IMG.get_or_init(|| {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../usbsas/tests/resources/mock_in_dev.img.gz"
        );
        let mut img = Vec::new();
        GzDecoder::new(BufReader::new(File::open(path).unwrap()))
            .read_to_end(&mut img)
            .unwrap();
        img
    })
}

/// Partitions of `mock_in_dev.img`, as listed by dev2scsi.
fn mock_partitions() -> Vec<PartitionInfo> {
    let part = |ptype, start, name: &str, fs: &str| PartitionInfo {
        ptype,
        start,
        size: 8 * MIB,
        name_str: name.into(),
        type_str: fs.into(),
    };
    vec![
        part(0x7, 2048, "Unknown", "NTFS"),
        part(0xb, 18432, "TSET", "FAT"),
        part(0x83, 34816, "tset", "Linux/Ext"),
    ]
}

// Fake dev2scsi

/// Content of the fake device.
#[derive(Clone)]
enum Image {
    Mem(&'static [u8]),
    File(Arc<File>),
}

impl Image {
    fn len(&self) -> u64 {
        match self {
            Image::Mem(data) => data.len() as u64,
            Image::File(file) => file.metadata().unwrap().len(),
        }
    }

    /// Bytes at `pos`, zeroes past the end.
    fn read_at(&self, pos: u64, buf: &mut [u8]) {
        let start = pos.min(self.len());
        let len = (self.len() - start).min(buf.len() as u64) as usize;
        match self {
            Image::Mem(data) => {
                buf[..len].copy_from_slice(&data[start as usize..start as usize + len]);
            }
            Image::File(file) => file.read_exact_at(&mut buf[..len], start).unwrap(),
        }
    }
}

/// How the fake dev2scsi behaves.
#[derive(Clone)]
struct Dev {
    image: Image,
    /// Byte position of `image` on the device, which is zeroes elsewhere
    image_at: u64,
    block_size: u64,
    dev_size: u64,
    /// Error answered when unlocked
    open_error: Option<&'static str>,
    partitions: std::result::Result<Vec<PartitionInfo>, &'static str>,
    /// Bytes added to (or removed from) read answers
    read_delta: isize,
}

impl Default for Dev {
    fn default() -> Self {
        let image = mock_in_dev();
        Dev {
            image: Image::Mem(image),
            image_at: 0,
            block_size: SECTOR,
            dev_size: image.len() as u64,
            open_error: None,
            partitions: Ok(mock_partitions()),
            read_delta: 0,
        }
    }
}

type Log = Arc<Mutex<Vec<String>>>;

/// Serve requests like dev2scsi: locked until its unlock value, partitions
/// listed once, out of device reads refused. Requests are logged.
fn fake_dev2scsi(mut rp: ComRpScsi, dev: Dev, log: Log) {
    let log = |entry: String| log.lock().unwrap().push(entry);
    let mut buf = [0u8; 8];
    if rp.read_exact(&mut buf).is_err() {
        log("gone".into());
        return;
    }
    let busnum = u32::from_le_bytes(buf[..4].try_into().unwrap());
    let devnum = u32::from_le_bytes(buf[4..].try_into().unwrap());
    log(format!("unlock {busnum}-{devnum}"));
    let opened = if busnum == 0 && devnum == 0 {
        false
    } else if let Some(err) = dev.open_error {
        rp.error(err).unwrap();
        false
    } else {
        rp.opendevice(proto::scsi::ResponseOpenDevice {
            block_size: dev.block_size,
            dev_size: dev.dev_size,
        })
        .unwrap();
        true
    };

    let mut listed = false;
    loop {
        let Ok(req) = rp.recv_req() else {
            log("gone".into());
            return;
        };
        match req {
            ScsiMsg::End(_) => {
                log("end".into());
                rp.end().unwrap();
                return;
            }
            _ if !opened => rp.error("unexpected request").unwrap(),
            ScsiMsg::Partitions(_) if !listed => {
                log("partitions".into());
                match &dev.partitions {
                    Ok(partitions) => {
                        listed = true;
                        rp.partitions(proto::scsi::ResponsePartitions {
                            partitions: partitions.clone(),
                        })
                        .unwrap();
                    }
                    Err(err) => rp.error(*err).unwrap(),
                }
            }
            ScsiMsg::ReadSectors(req) => {
                log(format!("read {} {}", req.offset, req.count));
                let range = req
                    .offset
                    .checked_mul(dev.block_size)
                    .zip(req.count.checked_mul(dev.block_size))
                    .and_then(|(start, len)| Some((start, start.checked_add(len)?)))
                    .filter(|(_, end)| *end <= dev.dev_size);
                match range {
                    Some((start, end)) => {
                        let mut data = vec![0; (end - start) as usize];
                        if let Some(pos) = start.checked_sub(dev.image_at) {
                            dev.image.read_at(pos, &mut data);
                        } else if let Some(skip) = dev.image_at.checked_sub(start)
                            && skip < data.len() as u64
                        {
                            dev.image.read_at(0, &mut data[skip as usize..]);
                        }
                        data.resize(data.len().saturating_add_signed(dev.read_delta), 0);
                        rp.readsectors(proto::scsi::ResponseReadSectors { data })
                            .unwrap();
                    }
                    None => rp.error("read out of device").unwrap(),
                }
            }
            _ => rp.error("unexpected request").unwrap(),
        }
    }
}

// Running the process

fn pipe_files() -> (File, File) {
    let (r, w) = io::pipe().unwrap();
    (File::from(OwnedFd::from(r)), File::from(OwnedFd::from(w)))
}

/// The process and its fake dev2scsi running in threads, and the parent's end
/// of the channel.
struct Running {
    rq: Option<ComRqFiles>,
    handle: Option<JoinHandle<Result<()>>>,
    dev2scsi: Option<JoinHandle<()>>,
    log: Log,
}

impl Running {
    /// Process with dev2scsi started, waiting for `OpenDevice`.
    fn spawn(dev: Dev) -> Self {
        let (rq_in, rp_out) = pipe_files();
        let (rp_in, rq_out) = pipe_files();
        let (scsi_rq_in, scsi_rp_out) = pipe_files();
        let (scsi_rp_in, scsi_rq_out) = pipe_files();

        let log = Log::default();
        let dev_log = log.clone();
        let dev2scsi =
            thread::spawn(move || fake_dev2scsi(Comm::new(scsi_rp_in, scsi_rp_out), dev, dev_log));

        let handle = thread::spawn(move || {
            Scsi2Files {
                comm: Comm::new(rp_in, rp_out),
                state: State::ChildStarted(ChildStartedState {
                    usb_mass: MassStorageComm::new(Comm::new(scsi_rq_in, scsi_rq_out)),
                }),
            }
            .main_loop()
        });
        Running {
            rq: Some(Comm::new(rq_in, rq_out)),
            handle: Some(handle),
            dev2scsi: Some(dev2scsi),
            log,
        }
    }

    /// Process with the device opened.
    fn opened(dev: Dev) -> Self {
        let mut running = Self::spawn(dev);
        running.opendevice(1, 2).unwrap();
        running
    }

    /// Process with partition `index` of `mock_in_dev.img` opened.
    fn partition(index: u32) -> Self {
        let mut running = Self::opened(Dev::default());
        running.partitions().unwrap();
        running.openpartition(index).unwrap();
        running
    }

    fn rq(&mut self) -> &mut ComRqFiles {
        self.rq.as_mut().unwrap()
    }

    fn opendevice(&mut self, busnum: u32, devnum: u32) -> io::Result<ResponseOpenDevice> {
        self.rq().opendevice(RequestOpenDevice { busnum, devnum })
    }

    fn partitions(&mut self) -> io::Result<Vec<PartitionInfo>> {
        Ok(self.rq().partitions(RequestPartitions {})?.partitions)
    }

    fn openpartition(&mut self, index: u32) -> io::Result<()> {
        self.rq().openpartition(RequestOpenPartition { index })?;
        Ok(())
    }

    fn readsectors(&mut self, offset: u64, count: u64) -> io::Result<Vec<u8>> {
        Ok(self
            .rq()
            .readsectors(RequestReadSectors { offset, count })?
            .data)
    }

    fn getattr(&mut self, path: &str) -> io::Result<ResponseGetAttr> {
        self.rq().getattr(RequestGetAttr { path: path.into() })
    }

    /// Whole listing of `path`, requested page by page.
    fn readdir(&mut self, path: &str) -> io::Result<Vec<FileInfo>> {
        let mut pages = ReadDirPages::default();
        while !pages.add(self.rq().readdir(RequestReadDir {
            path: path.into(),
            index: pages.index(),
        })?)? {}
        Ok(pages.into_entries())
    }

    fn readfile(&mut self, path: &str, offset: u64, size: u64) -> io::Result<Vec<u8>> {
        Ok(self
            .rq()
            .readfile(RequestReadFile {
                path: path.into(),
                offset,
                size,
            })?
            .data)
    }

    /// Send `End`, wait for both threads, and return the requests received
    /// by dev2scsi.
    fn end(mut self) -> Vec<String> {
        self.rq().end().unwrap();
        self.join().unwrap();
        self.log()
    }

    /// Close the channel, wait for the process and for dev2scsi.
    fn join(&mut self) -> Result<()> {
        drop(self.rq.take());
        let res = self.handle.take().unwrap().join().unwrap();
        self.dev2scsi.take().unwrap().join().unwrap();
        res
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

/// Run `f` in a thread and fail if it doesn't return in time (instead of
/// blocking the test suite forever).
fn timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("no response from scsi2files")
}

fn assert_err<T: std::fmt::Debug>(res: io::Result<T>, msg: &str) {
    let err = res.unwrap_err().to_string();
    assert!(err.contains(msg), "'{err}' doesn't contain '{msg}'");
}

fn names(entries: &[FileInfo]) -> Vec<&str> {
    let mut names: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    names.sort();
    names
}

// Opening the device

#[test]
fn open_device() {
    let mut running = Running::spawn(Dev::default());
    let rep = running.opendevice(1, 2).unwrap();
    assert_eq!(rep.block_size, SECTOR);
    assert_eq!(rep.dev_size, mock_in_dev().len() as u64);
    assert_eq!(running.end(), ["unlock 1-2", "end"]);
}

#[test]
fn end_before_open() {
    // dev2scsi is unlocked to be ended
    let running = Running::spawn(Dev::default());
    assert_eq!(running.end(), ["unlock 0-0", "end"]);
}

#[test]
fn open_device_error() {
    let mut running = Running::spawn(Dev {
        open_error: Some("no such device"),
        ..Dev::default()
    });
    assert_err(running.opendevice(1, 2), "no such device");
    // waiting for End
    assert_err(running.partitions(), "bad request");
    assert_eq!(running.end(), ["unlock 1-2", "end"]);
}

#[test]
fn open_device_invalid_numbers() {
    // 0-0 would make dev2scsi wait for End without answering
    for (busnum, devnum) in [(0, 0), (0, 1), (1, 0)] {
        let mut running = Running::spawn(Dev::default());
        let mut running = timeout(move || {
            assert_err(running.opendevice(busnum, devnum), "invalid device numbers");
            running
        });
        assert_err(running.partitions(), "bad request");
        assert_eq!(running.end(), ["unlock 0-0", "end"]);
    }
}

#[test]
fn open_device_invalid_geometry() {
    let image = mock_in_dev();
    for (block_size, dev_size) in [
        (0, image.len() as u64),
        (100, 100 * 512),
        (8192, 8192 * 100),
        (u64::from(u32::MAX) + 1 + 512, 512 * 100),
        (512, 512 * 100 + 1),
    ] {
        let mut running = Running::spawn(Dev {
            block_size,
            dev_size,
            ..Dev::default()
        });
        assert!(running.opendevice(1, 2).is_err(), "{block_size} {dev_size}");
        // dev2scsi is ended anyway
        assert_eq!(running.end(), ["unlock 1-2", "end"]);
    }
}

#[test]
fn bad_request_before_open() {
    let mut running = Running::spawn(Dev::default());
    assert_err(running.getattr("/"), "Bad Request");
    assert_err(running.partitions(), "Bad Request");
    // still waiting for OpenDevice
    running.opendevice(1, 2).unwrap();
    assert_eq!(running.end(), ["unlock 1-2", "end"]);
}

#[test]
fn parent_gone() {
    let mut running = Running::opened(Dev::default());
    assert!(running.join().is_err());
    assert_eq!(running.log(), ["unlock 1-2", "gone"]);
}

// Device opened

#[test]
fn read_sectors() {
    let img = mock_in_dev();
    let s = SECTOR as usize;
    let mut running = Running::opened(Dev::default());
    assert_eq!(running.readsectors(0, 1).unwrap(), img[..s]);
    assert_eq!(
        running.readsectors(18432, 3).unwrap(),
        img[18432 * s..18435 * s]
    );
    assert!(running.readsectors(0, 0).unwrap().is_empty());
    // errors don't end the session
    let sectors = img.len() as u64 / SECTOR;
    assert_err(running.readsectors(sectors, 1), "read out of device");
    assert_err(running.readsectors(u64::MAX, 2), "read out of device");
    assert_eq!(running.readsectors(1, 1).unwrap(), img[s..2 * s]);
    running.end();
}

#[test]
fn read_sectors_wrong_size_from_dev2scsi() {
    for read_delta in [-1, 1] {
        let mut running = Running::opened(Dev {
            read_delta,
            ..Dev::default()
        });
        assert_err(running.readsectors(0, 1), "dev2scsi sent");
        assert_err(running.readsectors(0, 100), "dev2scsi sent");
        running.end();
    }
}

#[test]
fn partitions() {
    let mut running = Running::opened(Dev::default());
    assert_eq!(running.partitions().unwrap(), mock_partitions());
    // listed again without asking dev2scsi, which lists them once
    assert_eq!(running.partitions().unwrap(), mock_partitions());
    assert_eq!(running.end(), ["unlock 1-2", "partitions", "end"]);
}

#[test]
fn partitions_error_can_be_retried() {
    let mut running = Running::opened(Dev {
        partitions: Err("No supported filesystem found"),
        ..Dev::default()
    });
    assert_err(running.partitions(), "No supported filesystem found");
    // still usable
    assert_eq!(running.readsectors(0, 1).unwrap(), mock_in_dev()[..512]);
    assert_err(running.partitions(), "No supported filesystem found");
    assert_eq!(
        running.end(),
        ["unlock 1-2", "partitions", "read 0 1", "partitions", "end"]
    );
}

#[test]
fn bad_requests_keep_state() {
    let mut running = Running::opened(Dev::default());
    assert_err(running.getattr("/"), "Bad Request");
    assert_err(running.openpartition(0), "Bad Request");
    running.partitions().unwrap();
    assert_err(running.readsectors(0, 1), "Bad Request");
    assert_err(running.getattr("/"), "Bad Request");
    running.openpartition(1).unwrap();
    assert_eq!(
        running.getattr("/").unwrap().ftype,
        FileType::Directory as i32
    );
    running.end();
}

// Opening a partition

#[test]
fn open_partition_errors_keep_device() {
    let mut partitions = mock_partitions();
    partitions.push(PartitionInfo {
        type_str: "Unknown".into(),
        ..partitions[0].clone()
    });
    let mut running = Running::opened(Dev {
        partitions: Ok(partitions),
        ..Dev::default()
    });
    running.partitions().unwrap();
    assert_err(running.openpartition(4), "Partition not found");
    assert_err(running.openpartition(u32::MAX), "Partition not found");
    assert_err(running.openpartition(3), "Unsupported filesystem");
    running.openpartition(1).unwrap();
    running.end();
}

#[test]
fn mount_error_waits_end() {
    // FAT announced on zeroes
    let mut running = Running::opened(Dev {
        partitions: Ok(vec![PartitionInfo {
            type_str: "FAT".into(),
            ..mock_partitions()[0].clone()
        }]),
        ..Dev::default()
    });
    running.partitions().unwrap();
    assert!(running.openpartition(0).is_err());
    assert_err(running.getattr("/"), "bad request");
    assert_eq!(running.end().last().unwrap(), "end");
}

#[test]
fn open_partition_outside_device() {
    let dev_sectors = mock_in_dev().len() as u64 / SECTOR;
    let fat = mock_partitions()[1].clone();
    let mut partitions = vec![
        PartitionInfo {
            start: 1 << 40,
            ..fat.clone()
        },
        PartitionInfo {
            start: dev_sectors - 10,
            ..fat.clone()
        },
        PartitionInfo {
            start: u64::MAX / SECTOR + 1,
            size: 0,
            ..fat.clone()
        },
    ];
    partitions.push(fat);
    let mut running = Running::opened(Dev {
        partitions: Ok(partitions),
        ..Dev::default()
    });
    running.partitions().unwrap();
    // refused before reading, the device stays usable
    for index in 0..3 {
        assert_err(running.openpartition(index), "beyond the end of the device");
    }
    assert_eq!(running.log(), ["unlock 1-2", "partitions"]);
    running.openpartition(3).unwrap();
    running.end();
}

/// `(offset, count)` of the reads in a log of the fake dev2scsi.
fn reads(log: &[String]) -> Vec<(u64, u64)> {
    log.iter()
        .filter_map(|entry| {
            let mut words = entry.strip_prefix("read ")?.split(' ');
            Some((words.next()?.parse().ok()?, words.next()?.parse().ok()?))
        })
        .collect()
}

#[test]
fn file_system_larger_than_partition() {
    // The 8MiB FAT file system in a 1MiB partition: nothing is read past the
    // end of the partition
    let fat = mock_partitions()[1].clone();
    let (start, sectors) = (fat.start, MIB / SECTOR);
    let mut running = Running::opened(Dev {
        partitions: Ok(vec![PartitionInfo { size: MIB, ..fat }]),
        ..Dev::default()
    });
    running.partitions().unwrap();
    if running.openpartition(0).is_ok() {
        let _ = running.readdir("/");
        for file in FILES {
            if let Ok(attr) = running.getattr(file) {
                let _ = running.readfile(file, 0, attr.size);
            }
        }
    }
    let reads = reads(&running.end());
    assert!(!reads.is_empty());
    for (offset, count) in reads {
        assert!(
            offset >= start && offset + count <= start + sectors,
            "read of {count} sectors at {offset}"
        );
    }
}

// Partition opened

/// Files of the partitions of `mock_in_dev.img`
const FILES: [&str; 5] = [
    "/chicken.pdf",
    "/quiche/lorem ipsum.txt",
    "/quiche/plop/random.bin",
    "/tree 🌲.txt",
    "/usbsas-logo.svg",
];

#[test]
fn browse_partitions() {
    for index in 0..3 {
        let mut running = Running::partition(index);
        let root = running.readdir("/").unwrap();
        for file in [
            "/chicken.pdf",
            "/quiche",
            "/tree 🌲.txt",
            "/usbsas-logo.svg",
        ] {
            assert!(names(&root).contains(&file), "{index}: {file} in {root:?}");
        }
        let quiche = running.readdir("/quiche").unwrap();
        assert!(names(&quiche).contains(&"/quiche/plop"), "{index}");

        let attr = running.getattr("/quiche").unwrap();
        assert_eq!(attr.ftype, FileType::Directory as i32);
        for file in FILES {
            let attr = running.getattr(file).unwrap();
            assert_eq!(attr.ftype, FileType::Regular as i32, "{index}: {file}");
            assert!(attr.size > 0);
            assert_eq!(
                running.readfile(file, 0, attr.size).unwrap().len() as u64,
                attr.size
            );
        }
        assert_eq!(running.end().last().unwrap(), "end");
    }
}

#[test]
fn same_files_on_all_partitions() {
    let mut contents = vec![];
    for index in 0..3 {
        let mut running = Running::partition(index);
        let mut files = vec![];
        for file in FILES {
            let size = running.getattr(file).unwrap().size;
            files.push(running.readfile(file, 0, size).unwrap());
        }
        contents.push(files);
        running.end();
    }
    assert_eq!(contents[0], contents[1]);
    assert_eq!(contents[0], contents[2]);
}

#[test]
fn partitions_beyond_32_bit_lba() {
    // mock_in_dev.img 2.5 TiB into a 3 TiB device: its partitions start past
    // sector 2^32
    let image_at: u64 = 5 << 39;
    let shift = image_at / SECTOR;
    let partitions = mock_partitions()
        .into_iter()
        .map(|part| PartitionInfo {
            start: part.start + shift,
            ..part
        })
        .collect();
    let dev = Dev {
        image_at,
        dev_size: 3 << 40,
        partitions: Ok(partitions),
        ..Dev::default()
    };
    for index in 0..3 {
        let mut near = Running::partition(index);
        let mut far = Running::opened(dev.clone());
        far.partitions().unwrap();
        far.openpartition(index).unwrap();
        assert_eq!(
            names(&far.readdir("/").unwrap()),
            names(&near.readdir("/").unwrap()),
            "{index}"
        );
        for file in FILES {
            let size = near.getattr(file).unwrap().size;
            assert_eq!(far.getattr(file).unwrap().size, size, "{index}: {file}");
            assert!(
                far.readfile(file, 0, size).unwrap() == near.readfile(file, 0, size).unwrap(),
                "{index}: {file}"
            );
        }
        near.end();
        let reads = reads(&far.end());
        assert!(!reads.is_empty());
        for (offset, count) in reads {
            assert!(
                offset >= shift,
                "{index}: read of {count} sectors at {offset}"
            );
        }
    }
}

#[test]
fn exfat_beyond_32_bit_lba() {
    // exFAT partition of more than 2^32 sectors (2 TiB), in a sparse file
    use usbsas_fsrw::{FSWrite, ff::ExFatFsWriter};
    let sectors: u64 = (1 << 32) + (1 << 21);
    let file = tempfile::tempfile().unwrap();
    file.set_len(sectors * SECTOR).unwrap();
    let mut fs = ExFatFsWriter::mkfs(
        file,
        SECTOR,
        sectors,
        Some(usbsas_proto::common::FsType::Exfat),
    )
    .unwrap();
    fs.newdir("/dir", 0).unwrap();
    fs.newfile("/dir/far.txt", 0)
        .unwrap()
        .write_all(b"far away")
        .unwrap();
    let file = Box::new(fs).unmount_fs().unwrap();

    let start = 2048;
    let mut running = Running::opened(Dev {
        image: Image::File(Arc::new(file)),
        image_at: start * SECTOR,
        dev_size: (start + sectors) * SECTOR,
        partitions: Ok(vec![PartitionInfo {
            ptype: 0x7,
            start,
            size: sectors * SECTOR,
            name_str: "Unknown".into(),
            type_str: "EXFAT".into(),
        }]),
        ..Dev::default()
    });
    running.partitions().unwrap();
    running.openpartition(0).unwrap();
    assert_eq!(names(&running.readdir("/").unwrap()), ["/dir"]);
    assert_eq!(running.getattr("/dir/far.txt").unwrap().size, 8);
    assert_eq!(running.readfile("/dir/far.txt", 0, 8).unwrap(), b"far away");
    running.end();
}

#[test]
fn readfile_chunks() {
    let mut running = Running::partition(1);
    let path = "/quiche/plop/random.bin";
    let size = running.getattr(path).unwrap().size;
    let whole = running.readfile(path, 0, size).unwrap();
    let mut chunks = vec![];
    let mut offset = 0;
    while offset < size {
        let len = 1000.min(size - offset);
        chunks.extend(running.readfile(path, offset, len).unwrap());
        offset += len;
    }
    assert_eq!(chunks, whole);
    running.end();
}

#[test]
fn readfile_errors_keep_partition() {
    let mut running = Running::partition(1);
    let path = "/tree 🌲.txt";
    let size = running.getattr(path).unwrap().size;
    // past the end of the file: a short read, not zeroes
    assert_err(running.readfile(path, 0, size + 1), "short read");
    assert!(running.readfile(path, size + 10, 1).is_err());
    assert_err(
        running.readfile(path, 0, usbsas_utils::READ_FILE_MAX_SIZE + 1),
        "max read size exceeded",
    );
    assert!(running.readfile("/nope", 0, 1).is_err());
    assert!(running.readfile("/quiche", 0, 1).is_err());
    assert!(running.getattr("/nope").is_err());
    assert!(running.readdir("/nope").is_err());
    assert!(running.readdir(path).is_err());
    // still usable
    assert_eq!(running.readfile(path, 0, size).unwrap().len() as u64, size);
    running.end();
}

#[test]
fn readdir_pages() {
    let mut running = Running::partition(2);
    // the listing is requested page by page from the cached listing
    let root = running.readdir("/").unwrap();
    let again = running.readdir("/").unwrap();
    assert_eq!(names(&root), names(&again));
    running.end();
}
