//! Simulated `/dev/bus/usb/BBB/DDD` file, for the real libusb.
//!
//! When it wraps an opened device, libusb reads the descriptors from the file
//! and uses a few ioctls: the file is a memfd, and [`ioctl`] replaces the one of
//! the C library.

use std::{
    cell::RefCell,
    ffi::{c_int, c_ulong, c_void},
    fs::File,
    io::Write,
    os::fd::FromRawFd,
};

// Numbers of the usbfs ioctls (type 'U'), see linux/usbdevice_fs.h
const CONTROL: c_ulong = 0;
const CONNECTINFO: c_ulong = 17;
const GET_CAPABILITIES: c_ulong = 26;
const DISCONNECT_CLAIM: c_ulong = 27;
const GET_SPEED: c_ulong = 31;

const CAP_DISCONNECT_CLAIM: u32 = 0x20;
const SPEED_HIGH: c_int = 3;

/// struct usbdevfs_ctrltransfer
#[repr(C)]
struct CtrlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut u8,
}

/// struct usbdevfs_connectinfo
#[repr(C)]
struct ConnectInfo {
    devnum: u32,
    slow: u8,
}

#[derive(Default)]
struct State {
    active_config: Option<u8>,
    claimed: Vec<u32>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

/// Open a device: its descriptors, and the active configuration it returns
/// (`None`: it doesn't answer).
pub fn open(descriptors: &[u8], active_config: Option<u8>) -> File {
    STATE.set(State {
        active_config,
        claimed: vec![],
    });
    // SAFETY: the name is a C string, and the new fd is only owned by the File
    let mut file = unsafe {
        let fd = libc::memfd_create(c"usbfs".as_ptr(), libc::MFD_CLOEXEC);
        assert!(fd >= 0, "memfd_create");
        File::from_raw_fd(fd)
    };
    file.write_all(descriptors).unwrap();
    file
}

/// Interfaces that were asked to be claimed.
pub fn claimed() -> Vec<u32> {
    STATE.with_borrow(|state| state.claimed.clone())
}

fn error(errno: c_int) -> c_int {
    // SAFETY: always valid
    unsafe { *libc::__errno_location() = errno };
    -1
}

/// Replaces the function of the C library in the whole program. Claiming an
/// interface always fails: the transfers are the subject of the `scsi` target.
///
/// # Safety
///
/// `arg` must be what `request` needs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ioctl(fd: c_int, request: c_ulong, arg: *mut c_void) -> c_int {
    if (request >> 8) as u8 != b'U' {
        // SAFETY: same arguments
        return unsafe { libc::syscall(libc::SYS_ioctl, fd, request, arg) as c_int };
    }
    // SAFETY: `arg` points to the type of each request
    unsafe {
        match request & 0xff {
            CONNECTINFO => {
                arg.cast::<ConnectInfo>()
                    .write(ConnectInfo { devnum: 1, slow: 0 });
                0
            }
            GET_SPEED => SPEED_HIGH,
            GET_CAPABILITIES => {
                arg.cast::<u32>().write(CAP_DISCONNECT_CLAIM);
                0
            }
            CONTROL => {
                let transfer = arg.cast::<CtrlTransfer>().read();
                // GET_CONFIGURATION
                assert_eq!((transfer.request_type, transfer.request), (0x80, 8));
                assert_eq!(transfer.length, 1);
                match STATE.with_borrow(|state| state.active_config) {
                    Some(config) => {
                        transfer.data.write(config);
                        1
                    }
                    None => error(libc::EPIPE),
                }
            }
            DISCONNECT_CLAIM => {
                // First field: the interface
                let interface = arg.cast::<u32>().read();
                STATE.with_borrow_mut(|state| state.claimed.push(interface));
                error(libc::EBUSY)
            }
            nr => panic!("unexpected usbfs ioctl {nr}"),
        }
    }
}
