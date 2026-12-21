//! Fuzz target of the SCSI over USB code: `usbsas_mass_storage::MassStorage`
//! and `usbsas_scsi::ScsiUsb`, against an untrusted device (see `device.rs`).
//!
//! Besides panics, it checks that a successful read returns exactly what the
//! device sent, and that a successful write sent exactly what was asked.

pub mod descriptors;
pub mod device;
pub mod usbfs;

use device::{Command, Device, EP_IN, EP_OUT, READ_10, READ_16, Script, State, WRITE_10, WRITE_16};
use positioned_io2::ReadAt;
use std::{
    cell::RefCell,
    io::{Read, Seek, SeekFrom},
    rc::Rc,
    time::Duration,
};
use usbsas_mass_storage::MassStorage;
use usbsas_scsi::{MAX_SECTORS_PER_TRANSFER, ScsiUsb};

/// Most operations on an initialized device.
const MAX_OPS: usize = 64;

/// What succeeded, to check that the target does something.
#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub initialized: bool,
    pub reads: usize,
    pub writes: usize,
}

/// Run a script: initialize the device then read and write sectors, like
/// dev2scsi and fs2dev do.
pub fn run(data: &[u8]) -> Summary {
    let mut summary = Summary::default();
    let mut script = Script::new(data);
    let detect_16 = script.u8() == 1;
    let state = Rc::new(RefCell::new(State::new(script)));
    let mut scsi = ScsiUsb::new(
        Device(state.clone()),
        0,
        0,
        EP_IN,
        EP_OUT,
        Duration::from_secs(30),
    );

    if detect_16 {
        if scsi.init_mass_storage().is_ok() {
            summary.initialized = true;
            let _ = scsi.detect_16_byte_support();
        }
        return summary;
    }

    let mut ms = match MassStorage::new(scsi, None) {
        Ok(ms) => ms,
        Err(err) => {
            let _ = err.to_string();
            return summary;
        }
    };
    summary.initialized = true;
    assert!([512, 1024, 2048, 4096].contains(&ms.block_size));
    let block_size = ms.block_size as usize;
    let blocks = ms.dev_size / u64::from(ms.block_size);
    assert_ne!(blocks, 0);

    for _ in 0..MAX_OPS {
        state.borrow_mut().commands.clear();
        let (op, offset, count) = {
            let script = &mut state.borrow_mut().script;
            if script.is_empty() {
                break;
            }
            let op = script.u8();
            // More than a command can transfer, sometimes
            let count = match script.u8() {
                n if n < 250 => u64::from(n % 32),
                n => u64::from(MAX_SECTORS_PER_TRANSFER) + u64::from(n - 250),
            };
            (op, script.u64(), count)
        };
        let len = count as usize * block_size;

        match op % 4 {
            // Callers check the bounds, see dev2scsi
            0 => {
                let count = count.min(blocks);
                let offset = offset % (blocks - count + 1);
                match ms.read_sectors(offset, count, block_size) {
                    Ok(data) => {
                        assert_eq!(data.len(), count as usize * block_size);
                        check_read(&state.borrow().commands, offset, block_size, &data);
                        summary.reads += 1;
                    }
                    Err(err) => drop(err.to_string()),
                }
            }
            // Positions come from the partition table
            1 => {
                // Not always aligned
                let pos = match op {
                    128.. => offset,
                    _ => offset / block_size as u64 * block_size as u64,
                };
                let mut buf = vec![0; len];
                if ms.read_exact_at(pos, &mut buf).is_ok() {
                    let first = pos / block_size as u64;
                    check_read(&state.borrow().commands, first, block_size, &buf);
                    summary.reads += 1;
                }
            }
            2 => {
                let first = offset % blocks;
                let Some(pos) = first.checked_mul(block_size as u64) else {
                    continue;
                };
                let mut buf = vec![0; len];
                ms.seek(SeekFrom::Start(pos)).unwrap();
                if ms.read_exact(&mut buf).is_ok() {
                    check_read(&state.borrow().commands, first, block_size, &buf);
                    assert_eq!(ms.pos, pos + len as u64);
                    summary.reads += 1;
                }
            }
            _ => {
                let buf: Vec<u8> = (0..len).map(|i| (i + i / 512) as u8).collect();
                match ms.scsi_write(&buf, offset, count) {
                    Ok(()) => {
                        check_write(&state.borrow().commands, offset, block_size, &buf);
                        summary.writes += 1;
                    }
                    Err(err) => drop(err.to_string()),
                }
            }
        }
    }
    summary
}

/// Check that `data`, read at block `first`, is what the device sent.
fn check_read(commands: &[Command], first: u64, block_size: usize, data: &[u8]) {
    let mut next = first;
    let mut sent = vec![];
    for command in commands {
        assert!(matches!(command.opcode(), READ_10 | READ_16));
        let (lba, count) = command.blocks();
        assert_eq!(lba, next, "wrong block");
        assert_eq!(count as usize * block_size, command.length);
        sent.extend(command.data_if_passed().expect("failed read ignored"));
        next += count;
    }
    // Not `assert_eq`: they may be large
    assert!(sent == data, "not the data sent by the device");
}

/// Check that `data` was written at block `first`, and its last block read back.
fn check_write(commands: &[Command], first: u64, block_size: usize, data: &[u8]) {
    let [write, read] = commands else {
        panic!("{} commands instead of a write and a read", commands.len());
    };
    assert!(matches!(write.opcode(), WRITE_10 | WRITE_16));
    let count = (data.len() / block_size) as u64;
    assert_eq!(write.blocks(), (first, count));
    assert_eq!(write.length, data.len());
    assert!(write.data_if_passed().is_some(), "failed write ignored");
    assert!(write.written == data, "not the data to write");
    let last = &data[data.len() - block_size..];
    check_read(
        std::slice::from_ref(read),
        first + count - 1,
        block_size,
        last,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Header: MassStorage, 512 bytes blocks, 1024 blocks, 512 bytes packets.
    const HEADER: [u8; 4] = [0, 0, 0, 0];
    /// GET MAX LUN, INQUIRY (twice), TEST UNIT READY, READ CAPACITY(10)
    const INIT: [u8; 5] = [0; 5];

    fn script(geometry: u8, init: &[u8], ops: &[u8]) -> Vec<u8> {
        let mut data = HEADER.to_vec();
        data[1] = geometry;
        data.extend(init);
        data.extend(ops);
        data
    }

    /// Operation of `count` blocks at block 3.
    fn op(op: u8, count: u8, answers: &[u8]) -> Vec<u8> {
        let mut data = vec![op, count, 3, 0, 0, 0, 0, 0, 0, 0];
        data.extend(answers);
        data
    }

    fn summary(reads: usize, writes: usize) -> Summary {
        Summary {
            initialized: true,
            reads,
            writes,
        }
    }

    #[test]
    fn empty_script_is_a_working_device() {
        assert_eq!(run(&[]), summary(0, 0));
        assert_eq!(run(&[1]), summary(0, 0));
    }

    #[test]
    fn reads_and_writes() {
        // 4096 blocks. The last read needs two commands
        let ops = [op(0, 4, &[0]), op(2, 4, &[0]), op(0, 252, &[0, 0])].concat();
        assert_eq!(run(&script(2 << 2, &INIT, &ops)), summary(3, 0));

        // WRITE, its data, READ of the last block
        let ops = op(3, 4, &[0, 0, 0]);
        assert_eq!(run(&script(0, &INIT, &ops)), summary(0, 1));
        // Same with a byte changed in the block read back
        let ops = op(3, 4, &[0, 0, 2, 1, 0, 0xaa]);
        assert_eq!(run(&script(0, &INIT, &ops)), summary(0, 0));
    }

    #[test]
    fn large_device_uses_16_byte_commands() {
        // 2^40 blocks, one more command (READ CAPACITY(16)) in the init
        let ops = op(0, 4, &[0]);
        assert_eq!(run(&script(30 << 2, &[0; 6], &ops)), summary(1, 0));
    }

    #[test]
    fn faults_are_errors() {
        for answers in [
            // Data too short, too long, stalled
            &[3, 10, 0][..],
            &[4, 0, 0],
            &[6, 10, 0],
            // Failed, phase error, wrong tag, short CSW
            &[2 << 3, 5, 0x20],
            &[4 << 3],
            &[6 << 3, 4, 0xff],
            &[7 << 3, 12],
            // Short CBW
            &[3 << 6, 30],
        ] {
            let ops = op(0, 1, answers);
            assert_eq!(run(&script(0, &INIT, &ops)).reads, 0, "{answers:?}");
        }
    }
}
