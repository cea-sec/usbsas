use crate::{Result, seccomp};
use syscallz::{Action, Cmp, Comparator, Context, Syscall};

use std::os::unix::io::RawFd;

/* linux/uinput.h ioctls */
const fn ioc(dir: u64, nr: u64, size: u64) -> u64 {
    (dir << 30) | (size << 16) | ((b'U' as u64) << 8) | nr
}
const IOC_NONE: u64 = 0;
const IOC_WRITE: u64 = 1;
/// `sizeof(struct uinput_setup)`
const UINPUT_SETUP_SIZE: u64 = 92;
/// `sizeof(struct uinput_abs_setup)`
const UINPUT_ABS_SETUP_SIZE: u64 = 28;
const INT_SIZE: u64 = 4;

pub const UI_DEV_CREATE: u64 = ioc(IOC_NONE, 1, 0);
pub const UI_DEV_SETUP: u64 = ioc(IOC_WRITE, 3, UINPUT_SETUP_SIZE);
pub const UI_ABS_SETUP: u64 = ioc(IOC_WRITE, 4, UINPUT_ABS_SETUP_SIZE);
pub const UI_SET_EVBIT: u64 = ioc(IOC_WRITE, 100, INT_SIZE);
pub const UI_SET_KEYBIT: u64 = ioc(IOC_WRITE, 101, INT_SIZE);
pub const UI_SET_RELBIT: u64 = ioc(IOC_WRITE, 102, INT_SIZE);
pub const UI_SET_ABSBIT: u64 = ioc(IOC_WRITE, 103, INT_SIZE);
pub const UI_SET_PROPBIT: u64 = ioc(IOC_WRITE, 110, INT_SIZE);

/* linux/input-event-codes.h */
/// Event types the virtual device may declare: EV_SYN, EV_KEY, EV_REL, EV_ABS.
pub const UINPUT_EV_TYPES: &[u16] = &[0x00, 0x01, 0x02, 0x03];
/// Keys: BTN_LEFT, BTN_RIGHT, BTN_MIDDLE and BTN_TOUCH, no keyboard key.
pub const UINPUT_KEYS: &[u16] = &[0x110, 0x111, 0x112, 0x14a];
/// Relative axes: REL_X, REL_Y, REL_HWHEEL, REL_WHEEL.
pub const UINPUT_RELS: &[u16] = &[0x00, 0x01, 0x06, 0x08];
/// Absolute axes: ABS_X, ABS_Y, ABS_MT_SLOT, ABS_MT_POSITION_X,
/// ABS_MT_POSITION_Y, ABS_MT_TRACKING_ID.
pub const UINPUT_ABS: &[u16] = &[0x00, 0x01, 0x2f, 0x35, 0x36, 0x39];
/// Properties: INPUT_PROP_POINTER, INPUT_PROP_DIRECT.
pub const UINPUT_PROPS: &[u16] = &[0x00, 0x01];

/// Allow `ioctl(fd, request, arg)`, any `arg` if `None`.
fn allow_ioctl(ctx: &mut Context, fd: RawFd, request: u64, arg: Option<u16>) -> Result<()> {
    let mut comparators = vec![
        Comparator::new(0, Cmp::MaskedEq, u64::from(u32::MAX), Some(fd as u64)),
        Comparator::new(1, Cmp::Eq, request, None),
    ];
    if let Some(arg) = arg {
        comparators.push(Comparator::new(
            2,
            Cmp::MaskedEq,
            u64::from(u32::MAX),
            Some(u64::from(arg)),
        ));
    }
    ctx.set_rule_for_syscall(Action::Allow, Syscall::ioctl, &comparators)?;
    Ok(())
}

/// libusb on the HID device, creation of a pointer on the uinput device and
/// write of its events.
///
/// It's applied before the report descriptor of the device is read: if the
/// device manages to compromise hid-user, it can only create a virtual
/// pointer, never a keyboard.
pub fn seccomp(device_fd: RawFd, uinput_fd: RawFd) -> Result<()> {
    let mut ctx = seccomp::new_context_with_common_rules(vec![], vec![uinput_fd])?;

    seccomp::apply_libusb_rules(&mut ctx, device_fd)?;

    // Setup of the virtual device, limited to the capabilities of a pointer
    for (request, codes) in [
        (UI_SET_EVBIT, UINPUT_EV_TYPES),
        (UI_SET_KEYBIT, UINPUT_KEYS),
        (UI_SET_RELBIT, UINPUT_RELS),
        (UI_SET_ABSBIT, UINPUT_ABS),
        (UI_SET_PROPBIT, UINPUT_PROPS),
    ] {
        for code in codes {
            allow_ioctl(&mut ctx, uinput_fd, request, Some(*code))?;
        }
    }
    for request in [UI_ABS_SETUP, UI_DEV_SETUP, UI_DEV_CREATE] {
        allow_ioctl(&mut ctx, uinput_fd, request, None)?;
    }

    ctx.allow_syscall(Syscall::poll)?;

    ctx.set_rule_for_syscall(
        Action::Allow,
        Syscall::ioctl,
        &[
            Comparator::new(0, Cmp::MaskedEq, u64::from(u32::MAX), Some(1)),
            #[cfg(target_env = "musl")]
            Comparator::new(1, Cmp::Eq, libc::TCGETS as u64, None),
            #[cfg(not(target_env = "musl"))]
            Comparator::new(1, Cmp::Eq, libc::TCGETS, None),
        ],
    )?;
    ctx.set_rule_for_syscall(
        Action::Allow,
        Syscall::ioctl,
        &[
            Comparator::new(0, Cmp::MaskedEq, u64::from(u32::MAX), Some(1)),
            #[cfg(target_env = "musl")]
            Comparator::new(1, Cmp::Eq, libc::TCGETS2 as u64, None),
            #[cfg(not(target_env = "musl"))]
            Comparator::new(1, Cmp::Eq, libc::TCGETS2, None),
        ],
    )?;

    ctx.load()?;

    Ok(())
}
