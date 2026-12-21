//! Minimal HID userland driver. It reads raw HID reports from a USB mouse or
//! touch screen and replays them on a virtual `uinput` device. Only pointer
//! motion and left click are supported, no keyboard keys.

use rusb::{
    Context, DeviceHandle, Direction, Recipient, RequestType, TransferType, UsbContext,
    request_type,
};
use std::{env, io::Error, os::unix::io::AsRawFd, time::Duration};
use usbsas_hid::{
    report::{
        EventTranslator, PointerKind, PointerProfile, ReportState, Reports, decode_report,
        is_device_mode_report, parse_report,
    },
    uinput,
};

/// Same limit as the kernel
const MAX_HID_DESCRIPTOR_LENGTH: usize = 4096;

enum LibusbClassCode {
    Hid = 0x03,
}

/// Opened HID device.
pub struct UsbDevice {
    /// libusb handle
    pub handle: DeviceHandle<Context>,
    /// Claimed HID interface
    pub interface: u8,
    /// Interrupt IN endpoint receiving the reports
    pub ep_in: u8,
    /// Max packet size of `ep_in`
    pub ep_in_size: u16,
    /// Opened `/dev/bus/usb` file, kept open for libusb
    dev_file: std::fs::File,
}

impl UsbDevice {
    /// Wrap an opened device.
    pub fn new(
        handle: DeviceHandle<Context>,
        interface: u8,
        ep_in: u8,
        ep_in_size: u16,
        dev_file: std::fs::File,
    ) -> UsbDevice {
        UsbDevice {
            handle,
            interface,
            ep_in,
            ep_in_size,
            dev_file,
        }
    }
}

/// Open `/dev/bus/usb/BBB/DDD` and claim its HID interface.
fn open_device(busnum: u8, devnum: u8) -> Result<UsbDevice, rusb::Error> {
    rusb::disable_device_discovery()?;
    let libusb_ctx = Context::new()?;

    log::trace!("init dev {busnum} {devnum}");

    let device_path = format!("/dev/bus/usb/{busnum:03}/{devnum:03}");
    let dev_file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(device_path)
    {
        Ok(file) => file,
        Err(_) => return Err(rusb::Error::NotFound),
    };

    let handle = unsafe { libusb_ctx.open_device_with_fd(dev_file.as_raw_fd())? };

    for interface in handle.device().active_config_descriptor()?.interfaces() {
        for desc in interface.descriptors() {
            if desc.class_code() == LibusbClassCode::Hid as u8
            /*
            && (desc.sub_class_code() == 0x01)
            && desc.protocol_code() == 0x2 // Mouse*/
            {
                for endp in desc.endpoint_descriptors() {
                    if endp.transfer_type() == TransferType::Interrupt
                        && endp.direction() == Direction::In
                    {
                        handle.set_auto_detach_kernel_driver(true)?;
                        handle.claim_interface(interface.number())?;
                        log::debug!(
                            "Found interface: {} endpoint {:x}",
                            interface.number(),
                            endp.address()
                        );

                        let result = UsbDevice::new(
                            handle,
                            interface.number(),
                            endp.address(),
                            endp.max_packet_size(),
                            dev_file,
                        );
                        return Ok(result);
                    }
                }
            }
        }
    }
    Err(rusb::Error::NotFound)
}

fn get_hid_descriptor(device: &UsbDevice) -> Result<Vec<u8>, Error> {
    let mut buffer: Vec<u8> = vec![0; MAX_HID_DESCRIPTOR_LENGTH];

    let len = device
        .handle
        .read_control(
            request_type(Direction::In, RequestType::Standard, Recipient::Interface),
            0x6,    // Request descriptor
            0x2200, // HID Report
            device.interface.into(),
            &mut buffer,
            Duration::from_secs(5),
        )
        .map_err(|err| Error::other(format!("Error in get HID descriptor {err:?}")))?;
    if len >= buffer.len() {
        return Err(Error::other("Response too big"));
    }
    buffer.truncate(len);
    log::debug!("{len}, {buffer:?}");

    buffer.reverse();
    Ok(buffer)
}

/// Virtual `uinput` device replaying the physical one.
struct VirtualPointer {
    device: uinput::VirtualDevice,
    translator: EventTranslator,
}

impl VirtualPointer {
    fn new(device: uinput::VirtualDevice, kind: PointerKind) -> VirtualPointer {
        VirtualPointer {
            device,
            translator: EventTranslator::new(kind),
        }
    }

    fn emit(&mut self, state: &ReportState) -> Result<(), Error> {
        log::trace!("state {state:?}");
        let events = self.translator.translate(state);
        log::debug!("Emitting {events:?}");
        self.device.emit(events)
    }
}

fn request_reports(device: &UsbDevice, reports: &Reports) {
    for (report_id, report) in reports {
        let size = report.input_bits.max(report.feature_bits).div_ceil(8);
        let mut buffer = vec![0u8; size.min(usize::from(u16::MAX))];
        let result = device.handle.read_control(
            request_type(Direction::In, RequestType::Class, Recipient::Interface),
            0x1,                                 // GET_REPORT
            (0x3u16 << 8) | (*report_id as u16), //ReportType=Feature (3)
            device.interface.into(),
            &mut buffer,
            Duration::from_millis(1000),
        );
        log::debug!("Get report id: {report_id:?} {result:?}, {buffer:?}");

        if is_device_mode_report(report) {
            let buffer = [0x0, 0x0, 0x0];
            let result = device.handle.write_control(
                request_type(Direction::Out, RequestType::Class, Recipient::Interface),
                0x9,                                 // SET_REPORT
                (0x3u16 << 8) | (*report_id as u16), // ReportType=Feature (3)
                device.interface.into(),
                &buffer,
                Duration::from_millis(1000),
            );
            log::debug!("Set report {report_id:?} {result:?}, {buffer:?}");
        }
    }
}

fn main() -> Result<(), Error> {
    usbsas_utils::log::init_logger_with("info");

    let busnum = env::var("BUSNUM")
        .map_err(|err| Error::other(format!("Cannot get BUSNUM env: {err:?}")))?;

    let devnum = env::var("DEVNUM")
        .map_err(|err| Error::other(format!("Cannot get DEVNUM env: {err:?}")))?;

    let busnum = busnum
        .parse::<u8>()
        .map_err(|err| Error::other(format!("BUSNUM is not an integer: {err:?}")))?;

    let devnum = devnum
        .parse::<u8>()
        .map_err(|err| Error::other(format!("DEVNUM is not an integer: {err:?}")))?;

    if !rusb::supports_detach_kernel_driver() {
        return Err(Error::other(
            "libusb doesn't support detaching kernel driver",
        ));
    }

    log::info!("Starting hid-user with busnum: {busnum} devnum: {devnum}");

    let device = match open_device(busnum, devnum) {
        Ok(device) => device,
        Err(err) => {
            log::error!("Couldn't open device: {err}");
            std::process::exit(1);
        }
    };

    let descriptor = device
        .handle
        .device()
        .device_descriptor()
        .map_err(|err| Error::other(format!("Cannot get device descriptor: {err:?}")))?;
    let uinput_file = uinput::open()?;

    // Sandbox before reading anything else from the device: the HID report
    // descriptor and the reports are parsed under seccomp
    usbsas_sandbox::hiduser::seccomp(device.dev_file.as_raw_fd(), uinput_file.as_raw_fd())
        .map_err(|err| Error::other(format!("Error applying seccomp filter: {err}")))?;

    let buffer = get_hid_descriptor(&device)?;
    let reports = parse_report(buffer)?;
    request_reports(&device, &reports);

    let profile = PointerProfile::from_reports(&reports)?;
    log::info!("Pointer profile: {profile:?}");

    let uinput_device = profile
        .device_builder(descriptor.vendor_id(), descriptor.product_id())
        .build(uinput_file)?;
    let mut pointer = VirtualPointer::new(uinput_device, profile.kind);

    let mut buffer = vec![0; device.ep_in_size as usize];
    loop {
        match device
            .handle
            .read_interrupt(device.ep_in, &mut buffer, Duration::from_millis(1000))
        {
            Ok(len) => {
                let report = &buffer[..len];
                log::debug!("Read: {report:?}");
                match decode_report(report, &reports) {
                    Ok(state) => pointer.emit(&state)?,
                    // A report not matching the descriptor (keyboard report,
                    // short read...) is dropped, not fatal
                    Err(err) => log::debug!("Ignoring report: {err}"),
                }
            }
            Err(rusb::Error::Timeout) => {
                log::debug!("rusb timeout");
            }
            Err(err) => {
                log::error!("Err {err:?}, exiting");
                break;
            }
        }
    }
    Ok(())
}
