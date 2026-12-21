//! Bulk-Only mass storage device driven by a script (the fuzzer input).
//!
//! It knows the protocol: by default commands are answered correctly, and bytes
//! of the script make it misbehave. Purely random answers would almost all be
//! rejected at the first CSW. A `0` means "behave", and so does the end of the
//! script.
//!
//! Everything transferred is logged, to be compared with what the host returns.

use std::{cell::RefCell, collections::VecDeque, rc::Rc, time::Duration};
use usbsas_scsi::UsbTransport;

pub const EP_IN: u8 = 0x81;
pub const EP_OUT: u8 = 0x02;

const CBW_LEN: usize = 31;

pub const REQUEST_SENSE: u8 = 0x03;
pub const INQUIRY: u8 = 0x12;
pub const READ_CAPACITY_10: u8 = 0x25;
pub const READ_10: u8 = 0x28;
pub const WRITE_10: u8 = 0x2a;
pub const READ_16: u8 = 0x88;
pub const WRITE_16: u8 = 0x8a;
pub const READ_CAPACITY_16: u8 = 0x9e;

/// Fuzzer input, followed by an infinity of zeros.
pub struct Script(VecDeque<u8>);

impl Script {
    pub fn new(data: &[u8]) -> Self {
        Script(data.iter().copied().collect())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn u8(&mut self) -> u8 {
        self.0.pop_front().unwrap_or(0)
    }

    pub fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }

    pub fn u64(&mut self) -> u64 {
        u64::from_le_bytes(std::array::from_fn(|_| self.u8()))
    }

    fn error(&mut self) -> rusb::Error {
        match self.u8() % 6 {
            0 => rusb::Error::Timeout,
            1 => rusb::Error::Pipe,
            2 => rusb::Error::Io,
            3 => rusb::Error::NoDevice,
            4 => rusb::Error::Overflow,
            _ => rusb::Error::Other,
        }
    }
}

/// A command received, and the transfers that followed.
#[derive(Default)]
pub struct Command {
    pub tag: u32,
    /// Data transfer length of the CBW
    pub length: usize,
    pub cdb: Vec<u8>,
    /// Successful bulk-in transfers, the status included
    pub reads: Vec<Vec<u8>>,
    /// Data accepted from the host
    pub written: Vec<u8>,
}

impl Command {
    pub fn opcode(&self) -> u8 {
        self.cdb[0]
    }

    /// First block and number of blocks of a READ or WRITE.
    pub fn blocks(&self) -> (u64, u64) {
        let be = |bytes: &[u8]| bytes.iter().fold(0, |n, &b| n << 8 | u64::from(b));
        match self.cdb.len() {
            10 => (be(&self.cdb[2..6]), be(&self.cdb[7..9])),
            16 => (be(&self.cdb[2..10]), be(&self.cdb[10..14])),
            len => panic!("not a READ or WRITE: {len} bytes long"),
        }
    }

    /// Data sent to the host, if the command succeeded: its last transfer is a
    /// valid CSW with a "passed" status.
    pub fn data_if_passed(&self) -> Option<Vec<u8>> {
        let (csw, data) = self.reads.split_last()?;
        let passed = csw.len() == 13
            && csw[0..4] == *b"USBS"
            && csw[4..8] == self.tag.to_le_bytes()
            && csw[12] == 0;
        passed.then(|| data.concat())
    }
}

pub struct State {
    pub script: Script,
    pub commands: Vec<Command>,
    block_size: u32,
    blocks: u64,
    max_packet_size: Option<u16>,
    /// Next bulk-in transfers
    bulk_in: VecDeque<rusb::Result<Vec<u8>>>,
    /// Bytes expected from the host by the current WRITE
    pending_out: usize,
    /// Sense key and additional sense code
    sense: (u8, u8),
}

impl State {
    pub fn new(mut script: Script) -> Self {
        let geometry = script.u8();
        let block_size = [512, 1024, 2048, 4096][usize::from(geometry & 0b11)];
        // From 2^10 to 2^63 blocks, more or less a few
        let blocks = (1 << (10 + (geometry >> 2).min(53))) + u64::from(script.u8());
        let max_packet_size = match script.u8() {
            0 => Some(512),
            1 => None,
            2 => Some(script.u16()),
            n => Some(1 << (n % 11)),
        };
        State {
            script,
            commands: vec![],
            block_size,
            blocks,
            max_packet_size,
            bulk_in: VecDeque::new(),
            pending_out: 0,
            sense: (0, 0),
        }
    }

    fn command(&mut self, cbw: &[u8]) -> rusb::Result<usize> {
        // What the host sends must always be valid
        assert_eq!(cbw.len(), CBW_LEN);
        assert_eq!(cbw[0..4], *b"USBC");
        assert!(cbw[12] == 0 || cbw[12] == 0x80, "flags");
        assert!(cbw[13] < 16, "lun");
        let cdb_len = usize::from(cbw[14]);
        assert!((1..=16).contains(&cdb_len), "cdb length");
        let command = Command {
            tag: u32::from_le_bytes(cbw[4..8].try_into().unwrap()),
            length: u32::from_le_bytes(cbw[8..12].try_into().unwrap()) as usize,
            cdb: cbw[15..15 + cdb_len].to_vec(),
            ..Default::default()
        };

        // Bits 0-2: data stage, 3-5: status, 6-7: command
        let action = self.script.u8();
        if action >> 6 == 3 {
            return match self.script.u8() {
                n if usize::from(n) < CBW_LEN => Ok(n.into()),
                _ => Err(self.script.error()),
            };
        }

        if matches!(command.opcode(), WRITE_10 | WRITE_16) {
            self.pending_out = command.length;
        } else if command.length != 0 {
            let data = self.data(&command);
            self.data_stage(data, action & 0b111);
        }
        self.status_stage(command.tag, action >> 3 & 0b111);
        self.commands.push(command);
        Ok(CBW_LEN)
    }

    /// Block asked by `command`, if it's the last one of the WRITE just before:
    /// the host reads it back to check it.
    fn last_block_written(&self, command: &Command) -> Option<Vec<u8>> {
        let write = self
            .commands
            .last()
            .filter(|last| matches!(last.opcode(), WRITE_10 | WRITE_16))?;
        let (first, count) = write.blocks();
        let start = write.written.len().checked_sub(command.length)?;
        (command.blocks() == (first.checked_add(count)?.checked_sub(1)?, 1))
            .then(|| write.written[start..].to_vec())
    }

    /// Data a well-behaved device sends.
    fn data(&self, command: &Command) -> Vec<u8> {
        let mut data = match command.opcode() {
            REQUEST_SENSE => {
                let mut data = vec![0; 18];
                data[0] = 0x70;
                data[2] = self.sense.0;
                data[12] = self.sense.1;
                data
            }
            READ_CAPACITY_10 => {
                let max_lba = u32::try_from(self.blocks - 1).unwrap_or(u32::MAX);
                [max_lba.to_be_bytes(), self.block_size.to_be_bytes()].concat()
            }
            READ_CAPACITY_16 => {
                let mut data = (self.blocks - 1).to_be_bytes().to_vec();
                data.extend(self.block_size.to_be_bytes());
                data.resize(32, 0);
                data
            }
            READ_10 | READ_16 => self.last_block_written(command).unwrap_or_else(|| {
                // Different in each command, and in each block
                (0..command.length)
                    .map(|i| (command.tag as usize + i + i / 512) as u8)
                    .collect()
            }),
            // INQUIRY: a direct access device
            _ => vec![0; command.length],
        };
        data.truncate(command.length);
        data
    }

    fn data_stage(&mut self, mut data: Vec<u8>, action: u8) {
        match action {
            0 | 1 => {}
            // Bytes changed
            2 => {
                for _ in 0..self.script.u8() % 33 {
                    let pos = usize::from(self.script.u8()) % data.len();
                    data[pos] = self.script.u8();
                }
            }
            // Too short
            3 => data.truncate(usize::from(self.script.u16()) % data.len()),
            // Too long
            4 => {
                let extra = 1 + usize::from(self.script.u8());
                data.extend((0..extra).map(|_| self.script.u8()));
            }
            // In several transfers
            5 => {
                let packet = usize::from(self.max_packet_size.unwrap_or(512)).max(1);
                for _ in 0..self.script.u8() % 8 {
                    let len = match self.script.u8() {
                        n if n < 128 => packet * usize::from(n),
                        n => usize::from(n - 128),
                    };
                    let rest = data.split_off(len.min(data.len()));
                    self.bulk_in
                        .push_back(Ok(std::mem::replace(&mut data, rest)));
                }
            }
            // An error, after some data
            _ => {
                data.truncate(usize::from(self.script.u16()) % data.len());
                if !data.is_empty() {
                    self.bulk_in.push_back(Ok(data));
                }
                let err = match action {
                    6 => rusb::Error::Pipe,
                    _ => self.script.error(),
                };
                self.bulk_in.push_back(Err(err));
                return;
            }
        }
        self.bulk_in.push_back(Ok(data));
    }

    fn status_stage(&mut self, tag: u32, action: u8) {
        let mut csw = b"USBS".to_vec();
        csw.extend(tag.to_le_bytes());
        csw.extend([0; 5]);
        match action {
            0 | 1 => {}
            2 | 3 => {
                csw[12] = 1;
                self.sense = (self.script.u8(), self.script.u8());
            }
            // Phase error
            4 => csw[12] = 2,
            // Errors first
            5 => {
                for _ in 0..1 + self.script.u8() % 3 {
                    let err = self.script.error();
                    self.bulk_in.push_back(Err(err));
                }
            }
            // Bytes changed
            6 => {
                let pos = usize::from(self.script.u8()) % csw.len();
                csw[pos] = self.script.u8();
            }
            // Wrong length
            _ => csw.resize(usize::from(self.script.u8()) % 32, 0),
        }
        self.bulk_in.push_back(Ok(csw));
    }

    fn data_out(&mut self, buf: &[u8]) -> rusb::Result<usize> {
        assert!(buf.len() <= self.pending_out, "more data than announced");
        let len = match self.script.u8() {
            n if n < 192 => buf.len(),
            n if n < 224 => usize::from(self.script.u16()).min(buf.len()),
            _ => {
                self.pending_out = 0;
                return Err(self.script.error());
            }
        };
        // The host stops there if nothing is accepted
        self.pending_out = if len == 0 { 0 } else { self.pending_out - len };
        if let Some(command) = self.commands.last_mut() {
            command.written.extend_from_slice(&buf[..len]);
        }
        Ok(len)
    }
}

/// The USB handle, its state is shared with the target.
pub struct Device(pub Rc<RefCell<State>>);

impl UsbTransport for Device {
    fn read_bulk(&self, endpoint: u8, buf: &mut [u8], _: Duration) -> rusb::Result<usize> {
        assert_eq!(endpoint, EP_IN);
        let mut state = self.0.borrow_mut();
        let mut data = state
            .bulk_in
            .pop_front()
            .unwrap_or(Err(rusb::Error::Timeout))?;
        let len = data.len().min(buf.len());
        buf[..len].copy_from_slice(&data[..len]);
        if len < data.len() {
            let rest = data.split_off(len);
            state.bulk_in.push_front(Ok(rest));
        }
        if let Some(command) = state.commands.last_mut() {
            command.reads.push(data);
        }
        Ok(len)
    }

    fn write_bulk(&self, endpoint: u8, buf: &[u8], _: Duration) -> rusb::Result<usize> {
        assert_eq!(endpoint, EP_OUT);
        let mut state = self.0.borrow_mut();
        if state.pending_out != 0 {
            state.data_out(buf)
        } else {
            state.command(buf)
        }
    }

    /// GET MAX LUN
    fn read_control(
        &self,
        _: u8,
        _: u8,
        _: u16,
        _: u16,
        buf: &mut [u8],
        _: Duration,
    ) -> rusb::Result<usize> {
        let script = &mut self.0.borrow_mut().script;
        match script.u8() {
            n if n < 128 => {
                buf[0] = n;
                Ok(1)
            }
            n if n < 192 => Ok(0),
            _ => Err(script.error()),
        }
    }

    /// Bulk-Only reset
    fn write_control(
        &self,
        _: u8,
        _: u8,
        _: u16,
        _: u16,
        _: &[u8],
        _: Duration,
    ) -> rusb::Result<usize> {
        let mut state = self.0.borrow_mut();
        if state.script.u8() >= 192 {
            return Err(state.script.error());
        }
        state.bulk_in.clear();
        state.pending_out = 0;
        Ok(0)
    }

    fn clear_halt(&self, _: u8) -> rusb::Result<()> {
        Ok(())
    }

    fn set_alternate_setting(&self, _: u8, _: u8) -> rusb::Result<()> {
        Ok(())
    }

    fn reset(&self) -> rusb::Result<()> {
        let mut state = self.0.borrow_mut();
        if state.script.u8() >= 192 {
            return Err(state.script.error());
        }
        state.bulk_in.clear();
        state.pending_out = 0;
        Ok(())
    }

    fn max_packet_size(&self, _: u8) -> Option<u16> {
        self.0.borrow().max_packet_size
    }
}
