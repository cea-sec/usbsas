//! Library of `hid-user`, a minimal HID userland driver: everything but the
//! access to the USB device.

pub mod report;
pub mod uinput;

#[cfg(test)]
mod test_descriptors;
