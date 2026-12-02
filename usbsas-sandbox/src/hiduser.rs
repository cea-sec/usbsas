use crate::{Result, seccomp};
use syscallz::{Action, Cmp, Comparator, Syscall};

use std::os::unix::io::RawFd;

/// libusb on the HID device, write and close on the uinput device.
pub fn seccomp(device_fd: RawFd, uinput_device: RawFd) -> Result<()> {
    // Write and close on the uinput device
    let mut ctx = seccomp::new_context_with_common_rules(vec![], vec![uinput_device])?;

    seccomp::apply_libusb_rules(&mut ctx, device_fd)?;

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
