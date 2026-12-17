//! Unit tests: the process runs in a thread on a `MockMassStorage` backed by a
//! temporary file and is driven over pipes as usbsas does.

use super::*;
use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    os::fd::OwnedFd,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};
use tempfile::NamedTempFile;
use usbsas_comm::{ComRqFs2Dev, Comm, ProtoReqCommon, ProtoReqFs2Dev, SendRecv};
use usbsas_proto::{
    common::ResponseStatus,
    fs2dev::{
        Request, RequestDevSize, RequestEnd, RequestLoadBitVec, RequestWipe, RequestWriteFs,
        Response, response,
    },
};

const SECTOR: usize = SECTOR_SIZE as usize;

// Helpers

/// Bit vector of `sectors` sectors with the `(start, end)` ranges of `ranges`
/// set.
fn bitvec(sectors: usize, ranges: &[(usize, usize)]) -> BitVec<u8, Lsb0> {
    let mut bv = BitVec::repeat(false, sectors);
    for (start, end) in ranges {
        bv[*start..*end].fill(true);
    }
    bv
}

fn ranges(bv: BitVec<u8, Lsb0>) -> Vec<(u64, u64)> {
    BitVecIterOnes::new(bv).collect()
}

/// File system image whose sector `i` is filled with `i + 1` (so that no
/// sector is zero).
fn fs_image(sectors: usize) -> Vec<u8> {
    (0..sectors)
        .flat_map(|i| std::iter::repeat_n((i % 255) as u8 + 1, SECTOR))
        .collect()
}

/// Temporary file holding `data`.
fn tmpfile(data: &[u8]) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(data).unwrap();
    file
}

/// Device filled with `fill`.
fn device(size: usize, fill: u8) -> NamedTempFile {
    tmpfile(&vec![fill; size])
}

fn contents(file: &NamedTempFile) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut file = file.reopen().unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.read_to_end(&mut buf).unwrap();
    buf
}

/// Run `f` in a thread and fail if it doesn't return in time (instead of
/// blocking the test suite forever).
fn timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("no response from fs2dev")
}

// Running the process

fn pipe_files() -> (File, File) {
    let (r, w) = io::pipe().unwrap();
    (File::from(OwnedFd::from(r)), File::from(OwnedFd::from(w)))
}

/// The process running in a thread, and its parent's end of the channel.
struct Running {
    rq: ComRqFs2Dev,
    handle: JoinHandle<Result<()>>,
}

impl Running {
    fn spawn(state: State) -> Self {
        let (rq_in, rp_out) = pipe_files();
        let (rp_in, rq_out) = pipe_files();
        let fs2dev = Fs2Dev {
            comm: Comm::new(rp_in, rp_out),
            state,
        };
        Running {
            rq: Comm::new(rq_in, rq_out),
            handle: thread::spawn(move || fs2dev.main_loop()),
        }
    }

    /// Process with `fs` and `dev` already opened.
    fn opened(fs: &NamedTempFile, dev: &NamedTempFile) -> Self {
        let mass_storage = MassStorage::from_opened_file(dev.reopen().unwrap()).unwrap();
        Self::spawn(State::DevOpened(DevOpenedState {
            fs: fs.reopen().unwrap(),
            mass_storage,
        }))
    }

    /// Process waiting for its unlock value, with the image at `fs_fname`.
    fn locked(fs_fname: &str) -> Self {
        Self::spawn(State::Init(InitState {
            fs_fname: fs_fname.into(),
        }))
    }

    fn unlock(&mut self, busnum: u32, devnum: u32) {
        let val = (u64::from(devnum) << 32) | u64::from(busnum);
        self.rq.write_all(&val.to_le_bytes()).unwrap();
    }

    fn send(&mut self, msg: Msg) {
        self.rq.send(Request { msg: Some(msg) }).unwrap();
    }

    fn recv(&mut self) -> response::Msg {
        let rep: Response = self.rq.recv().unwrap();
        rep.msg.unwrap()
    }

    fn recv_err(&mut self) -> String {
        match self.recv() {
            response::Msg::Error(err) => err.err,
            rep => panic!("expected an error, got {rep:?}"),
        }
    }

    fn devsize(&mut self) -> io::Result<u64> {
        Ok(self.rq.devsize(RequestDevSize {})?.size)
    }

    /// Load `bv` in chunks of `chunk_size` bytes.
    fn load_bitvec(&mut self, bv: &BitVec<u8, Lsb0>, chunk_size: usize) {
        let bytes = bv.as_raw_slice();
        let chunks: Vec<&[u8]> = bytes.chunks(chunk_size).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            self.rq
                .loadbitvec(RequestLoadBitVec {
                    chunk: chunk.to_vec(),
                    last: i == chunks.len() - 1,
                })
                .unwrap();
        }
    }

    /// Statuses received until the final one (included).
    fn statuses(&mut self) -> io::Result<Vec<ResponseStatus>> {
        let mut statuses = Vec::new();
        loop {
            let status = self.rq.recv_status()?;
            let done = status.done;
            statuses.push(status);
            if done {
                return Ok(statuses);
            }
        }
    }

    /// Write the file system and wait for the end of the copy.
    fn writefs(&mut self) -> io::Result<Vec<ResponseStatus>> {
        self.rq.writefs(RequestWriteFs {})?;
        self.statuses()
    }

    fn wipe(&mut self) -> io::Result<Vec<ResponseStatus>> {
        self.rq.wipe(RequestWipe {})?;
        self.statuses()
    }

    /// Send `End`, wait for the response and for the process to exit.
    fn end(mut self) {
        self.rq.end().unwrap();
        self.join().unwrap();
    }

    fn join(self) -> Result<()> {
        drop(self.rq);
        self.handle.join().unwrap()
    }
}

// BitVecIterOnes

#[test]
fn iter_empty() {
    assert!(ranges(BitVec::new()).is_empty());
    assert!(ranges(bitvec(64, &[])).is_empty());
}

#[test]
fn iter_contiguous_groups() {
    assert_eq!(ranges(bitvec(8, &[(0, 8)])), [(0, 8)]);
    assert_eq!(ranges(bitvec(8, &[(0, 1)])), [(0, 1)]);
    assert_eq!(ranges(bitvec(8, &[(7, 8)])), [(7, 8)]);
    assert_eq!(
        ranges(bitvec(64, &[(1, 3), (4, 5), (10, 20), (63, 64)])),
        [(1, 3), (4, 5), (10, 20), (63, 64)]
    );
}

#[test]
fn iter_splits_long_groups() {
    let max = MAX_WRITE_SECTORS;
    let m = max as u64;
    assert_eq!(ranges(bitvec(max, &[(0, max)])), [(0, m)]);
    assert_eq!(
        ranges(bitvec(max + 1, &[(0, max + 1)])),
        [(0, m), (m, m + 1)]
    );
    // a split group followed by another one
    assert_eq!(
        ranges(bitvec(
            4 * max,
            &[(5, 5 + 2 * max + 3), (3 * max, 3 * max + 1)]
        )),
        [
            (5, 5 + m),
            (5 + m, 5 + 2 * m),
            (5 + 2 * m, 5 + 2 * m + 3),
            (3 * m, 3 * m + 1)
        ]
    );
}

#[test]
fn iter_covers_all_ones() {
    // pseudo random pattern
    let mut bv = BitVec::<u8, Lsb0>::repeat(false, 5000);
    let mut x: u32 = 0x1234_5678;
    for i in 0..bv.len() {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        // long runs of ones and zeros
        if x % 7 < 5 {
            let prev = i > 0 && bv[i - 1];
            bv.set(i, i == 0 || prev);
        } else {
            bv.set(i, x.is_multiple_of(2));
        }
    }
    let count = bv.count_ones();
    let mut seen = BitVec::<u8, Lsb0>::repeat(false, bv.len());
    let mut prev_end = 0;
    for (start, end) in ranges(bv.clone()) {
        assert!(start >= prev_end && start < end);
        assert!(end - start <= MAX_WRITE_SECTORS as u64);
        seen[start as usize..end as usize].fill(true);
        prev_end = end;
    }
    assert_eq!(seen, bv);
    assert_eq!(seen.count_ones(), count);
}

// Init state

#[test]
fn unlock_zero_waits_end() {
    let mut fs2dev = Running::locked("/nonexistent");
    fs2dev.unlock(0, 0);
    fs2dev.end();
}

#[test]
fn wait_end_answers_requests_until_end() {
    let mut fs2dev = Running::locked("/nonexistent");
    fs2dev.unlock(0, 0);
    let err = fs2dev.devsize().unwrap_err();
    assert_eq!(err.to_string(), "bad request");
    let err = fs2dev.wipe().unwrap_err();
    assert_eq!(err.to_string(), "bad request");
    fs2dev.end();
}

#[test]
fn parent_gone_before_unlock() {
    let fs2dev = Running::locked("/nonexistent");
    // read fails, the error can't be sent either
    assert!(fs2dev.join().is_err());
}

#[test]
fn unlock_missing_fs_image() {
    let mut fs2dev = Running::locked("/nonexistent/fs.img");
    fs2dev.unlock(1, 2);
    let err = fs2dev.recv_err();
    assert!(err.starts_with("io error"), "{err}");
    fs2dev.end();
}

/// The only test using `USBSAS_MOCK_OUT_DEV`, as the environment is shared by
/// all tests.
#[test]
#[allow(unsafe_code)]
fn unlock_opens_device() {
    let fs = tmpfile(&fs_image(4));
    let dev = device(16 * SECTOR, 0xAA);
    let fs_fname = fs.path().to_str().unwrap();

    // SAFETY: no other test reads or writes the environment
    unsafe { std::env::remove_var("USBSAS_MOCK_OUT_DEV") };
    let mut fs2dev = Running::locked(fs_fname);
    fs2dev.unlock(1, 2);
    let err = fs2dev.recv_err();
    assert!(err.starts_with("var error"), "{err}");
    fs2dev.end();

    // SAFETY: see above
    unsafe { std::env::set_var("USBSAS_MOCK_OUT_DEV", dev.path()) };
    let mut fs2dev = Running::locked(fs_fname);
    fs2dev.unlock(1, 2);
    assert_eq!(fs2dev.devsize().unwrap(), 16 * SECTOR as u64);
    fs2dev.load_bitvec(&bitvec(4, &[(0, 4)]), 1);
    fs2dev.writefs().unwrap();
    fs2dev.end();
    assert_eq!(contents(&dev)[..4 * SECTOR], fs_image(4));
}

#[test]
fn sector_size() {
    let dev = device(16 * SECTOR, 0);
    let mut mass_storage = MassStorage::from_opened_file(dev.reopen().unwrap()).unwrap();
    check_sector_size(&mass_storage).unwrap();
    for block_size in [1024, 2048, 4096] {
        mass_storage.block_size = block_size;
        let err = check_sector_size(&mass_storage).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("unsupported sector size {block_size} (only 512 is supported)")
        );
    }
}

// DevOpened state

#[test]
fn devsize() {
    let fs = tmpfile(&fs_image(1));
    let dev = device(123 * SECTOR, 0);
    let mut fs2dev = Running::opened(&fs, &dev);
    assert_eq!(fs2dev.devsize().unwrap(), 123 * SECTOR as u64);
    // can be asked again
    assert_eq!(fs2dev.devsize().unwrap(), 123 * SECTOR as u64);
    fs2dev.end();
}

#[test]
fn devopened_bad_request() {
    let fs = tmpfile(&fs_image(1));
    let dev = device(SECTOR, 0);
    let mut fs2dev = Running::opened(&fs, &dev);
    // no bit vector loaded
    let err = fs2dev.rq.writefs(RequestWriteFs {}).unwrap_err();
    assert_eq!(err.to_string(), "Bad Request");
    fs2dev.end();
    assert_eq!(contents(&dev), [0; SECTOR]);
}

// Copy

/// Copy `fs` with `bv` loaded in chunks of `chunk_size` bytes on a device of
/// `dev_sectors` sectors filled with 0xEE, return the device contents.
fn copy(fs: &[u8], bv: &BitVec<u8, Lsb0>, chunk_size: usize, dev_sectors: usize) -> Vec<u8> {
    let fs = tmpfile(fs);
    let dev = device(dev_sectors * SECTOR, 0xEE);
    let mut fs2dev = Running::opened(&fs, &dev);
    fs2dev.load_bitvec(bv, chunk_size);
    let statuses = fs2dev.writefs().unwrap();
    let last = statuses.last().unwrap();
    assert!(last.done);
    assert_eq!(last.status, Status::WriteDst as i32);
    fs2dev.end();
    contents(&dev)
}

/// Expected device: sectors of `bv` from `fs`, the others untouched.
fn expected(fs: &[u8], bv: &BitVec<u8, Lsb0>, dev_sectors: usize) -> Vec<u8> {
    let mut dev = vec![0xEE; dev_sectors * SECTOR];
    for i in bv.iter_ones() {
        dev[i * SECTOR..(i + 1) * SECTOR].copy_from_slice(&fs[i * SECTOR..(i + 1) * SECTOR]);
    }
    dev
}

#[test]
fn copy_only_set_sectors() {
    let fs = fs_image(64);
    let bv = bitvec(64, &[(0, 2), (5, 6), (10, 40), (63, 64)]);
    assert_eq!(copy(&fs, &bv, 1024, 80), expected(&fs, &bv, 80));
}

#[test]
fn copy_bitvec_in_chunks() {
    let fs = fs_image(64);
    let bv = bitvec(64, &[(3, 9), (17, 18), (30, 50)]);
    let dev = expected(&fs, &bv, 64);
    // one byte (8 sectors) per chunk, and uneven chunks
    assert_eq!(copy(&fs, &bv, 1, 64), dev);
    assert_eq!(copy(&fs, &bv, 3, 64), dev);
}

#[test]
fn copy_larger_than_max_write() {
    let sectors = 3 * MAX_WRITE_SECTORS + 17;
    let fs = fs_image(sectors);
    let bv = bitvec(sectors, &[(1, sectors)]);
    assert_eq!(copy(&fs, &bv, 1024, sectors), expected(&fs, &bv, sectors));
}

#[test]
fn copy_pads_last_sector() {
    // the image ends in the middle of its last sector
    let mut fs = fs_image(3);
    fs.truncate(2 * SECTOR + 100);
    let bv = bitvec(3, &[(1, 3)]);
    let dev = copy(&fs, &bv, 1, 4);
    assert_eq!(dev[..SECTOR], [0xEE; SECTOR]);
    assert_eq!(dev[SECTOR..2 * SECTOR + 100], fs[SECTOR..]);
    assert_eq!(dev[2 * SECTOR + 100..3 * SECTOR], [0; SECTOR - 100]);
    assert_eq!(dev[3 * SECTOR..], [0xEE; SECTOR]);
}

#[test]
fn copy_sends_status() {
    // 25 writes: a status every 10 writes, then done
    let max = MAX_WRITE_SECTORS;
    let sectors = 25 * max;
    let fs = tmpfile(&fs_image(sectors));
    let dev = device(sectors * SECTOR, 0);
    let mut fs2dev = Running::opened(&fs, &dev);
    fs2dev.load_bitvec(&bitvec(sectors, &[(0, sectors)]), 4096);
    let statuses = timeout(move || {
        let statuses = fs2dev.writefs().unwrap();
        fs2dev.end();
        statuses
    });
    let total = (sectors * SECTOR) as u64;
    let write = (max * SECTOR) as u64;
    let progress: Vec<_> = statuses
        .iter()
        .map(|s| (s.current, s.total, s.done, s.status))
        .collect();
    let st = Status::WriteDst as i32;
    assert_eq!(
        progress,
        [
            (0, total, false, st),
            (10 * write, total, false, st),
            (20 * write, total, false, st),
            (0, 0, true, st)
        ]
    );
}

#[test]
fn copy_empty_bitvec() {
    let fs = tmpfile(&fs_image(8));
    let dev = device(8 * SECTOR, 0xEE);
    let mut fs2dev = Running::opened(&fs, &dev);
    fs2dev.load_bitvec(&bitvec(8, &[]), 1);
    let err = fs2dev.writefs().unwrap_err();
    assert_eq!(err.to_string(), "no sectors to write");
    fs2dev.end();
    assert_eq!(contents(&dev), [0xEE; 8 * SECTOR]);
}

#[test]
fn copy_bitvec_beyond_image() {
    // Sector 8 starts right after the 8 sectors image
    for beyond in [8, 9, 15] {
        let fs = tmpfile(&fs_image(8));
        let dev = device(16 * SECTOR, 0xEE);
        let mut fs2dev = Running::opened(&fs, &dev);
        fs2dev.load_bitvec(&bitvec(16, &[(0, 1), (beyond, beyond + 1)]), 1);
        let err = fs2dev.writefs().unwrap_err();
        assert_eq!(err.to_string(), "weird bitvec received", "{beyond}");
        fs2dev.end();
        // nothing written
        assert_eq!(contents(&dev), [0xEE; 16 * SECTOR], "{beyond}");
    }
}

#[test]
fn copy_then_wait_end() {
    let fs = tmpfile(&fs_image(8));
    let dev = device(8 * SECTOR, 0);
    let mut fs2dev = Running::opened(&fs, &dev);
    fs2dev.load_bitvec(&bitvec(8, &[(0, 8)]), 1);
    fs2dev.writefs().unwrap();
    // only End is accepted now, other requests get an error
    let err = fs2dev.wipe().unwrap_err();
    assert_eq!(err.to_string(), "bad request");
    let err = fs2dev.devsize().unwrap_err();
    assert_eq!(err.to_string(), "bad request");
    fs2dev.end();
    assert_eq!(contents(&dev), fs_image(8));
}

#[test]
fn bitvec_loaded_end() {
    let fs = tmpfile(&fs_image(8));
    let dev = device(8 * SECTOR, 0xEE);
    let mut fs2dev = Running::opened(&fs, &dev);
    fs2dev.load_bitvec(&bitvec(8, &[(0, 8)]), 1);
    fs2dev.end();
    assert_eq!(contents(&dev), [0xEE; 8 * SECTOR]);
}

#[test]
fn bitvec_loaded_bad_request() {
    let fs = tmpfile(&fs_image(8));
    let dev = device(8 * SECTOR, 0xEE);
    let mut fs2dev = Running::opened(&fs, &dev);
    fs2dev.load_bitvec(&bitvec(8, &[(0, 8)]), 1);
    let err = fs2dev.wipe().unwrap_err();
    assert_eq!(err.to_string(), "Bad Request");
    fs2dev.end();
    assert_eq!(contents(&dev), [0xEE; 8 * SECTOR]);
}

#[test]
fn load_bitvec_interrupted() {
    let fs = tmpfile(&fs_image(8));
    let dev = device(8 * SECTOR, 0xEE);
    let mut fs2dev = Running::opened(&fs, &dev);
    fs2dev
        .rq
        .loadbitvec(RequestLoadBitVec {
            chunk: vec![0xFF],
            last: false,
        })
        .unwrap();
    // anything but the next chunk is refused
    let err = fs2dev.rq.writefs(RequestWriteFs {}).unwrap_err();
    assert_eq!(err.to_string(), "Bad Request");
    fs2dev.end();
    assert_eq!(contents(&dev), [0xEE; 8 * SECTOR]);
}

// Wipe

#[test]
fn wipe() {
    let fs = tmpfile(&fs_image(1));
    // not a multiple of the write size
    let size = (2 * MAX_WRITE_SECTORS + 3) * SECTOR;
    let dev = device(size, 0xEE);
    let mut fs2dev = Running::opened(&fs, &dev);
    let statuses = fs2dev.wipe().unwrap();
    let last = statuses.last().unwrap();
    assert!(last.done);
    assert_eq!(last.status, Status::Wipe as i32);
    // back to DevOpened: the device can be written after
    fs2dev.load_bitvec(&bitvec(1, &[(0, 1)]), 1);
    fs2dev.writefs().unwrap();
    fs2dev.end();

    let dev = contents(&dev);
    assert_eq!(dev.len(), size);
    assert_eq!(dev[..SECTOR], fs_image(1));
    assert!(dev[SECTOR..].iter().all(|b| *b == 0));
}

#[test]
fn wipe_sends_status() {
    let max = MAX_WRITE_SECTORS;
    let size = 21 * max * SECTOR;
    let fs = tmpfile(&fs_image(1));
    let dev = device(size, 0xEE);
    let mut fs2dev = Running::opened(&fs, &dev);
    let statuses = timeout(move || {
        let statuses = fs2dev.wipe().unwrap();
        fs2dev.end();
        statuses
    });
    let write = (max * SECTOR) as u64;
    let total = size as u64;
    let progress: Vec<_> = statuses
        .iter()
        .map(|s| (s.current, s.total, s.done))
        .collect();
    assert_eq!(
        progress,
        [
            (0, total, false),
            (10 * write, total, false),
            (20 * write, total, false),
            (0, 0, true)
        ]
    );
    assert!(contents(&dev).iter().all(|b| *b == 0));
}

#[test]
fn end_from_devopened() {
    let fs = tmpfile(&fs_image(1));
    let dev = device(SECTOR, 0xEE);
    let mut fs2dev = Running::opened(&fs, &dev);
    fs2dev.send(Msg::End(RequestEnd {}));
    assert!(matches!(fs2dev.recv(), response::Msg::End(_)));
    fs2dev.join().unwrap();
}
