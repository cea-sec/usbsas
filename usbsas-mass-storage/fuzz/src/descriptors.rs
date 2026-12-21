//! Fuzz target of the USB descriptors: libusb and rusb, used like usbsas does
//! on an opened device.
//!
//! The input is what `GET_CONFIGURATION` returns (0xff: an error), then the
//! content of the `/dev/bus/usb/BBB/DDD` file: the device descriptor and its
//! configurations.

use crate::usbfs;
use rusb::{Context, UsbContext};
use std::os::fd::AsRawFd;
use usbsas_mass_storage::MassStorage;

const DT_INTERFACE: u8 = 4;
const MASS_STORAGE: u8 = 8;
const BULK_ONLY: u8 = 0x50;

/// What was found, to check that the target does something.
#[derive(Debug, Default, PartialEq)]
pub struct Found {
    /// Class and number of endpoints of each interface descriptor
    pub interfaces: Vec<(u8, usize)>,
    /// Interface `MassStorage` tried to claim
    pub claimed: Option<u32>,
}

pub fn run(data: &[u8]) -> Found {
    let Some((&config, descriptors)) = data.split_first() else {
        return Found::default();
    };
    let config = (config != 0xff).then_some(config);
    Found {
        interfaces: walk(descriptors, config).unwrap_or_default(),
        claimed: mass_storage(descriptors, config),
    }
}

thread_local! {
    static CONTEXT: Context = {
        rusb::disable_device_discovery().unwrap();
        Context::new().unwrap()
    };
}

/// Read everything from the descriptors: what hid-user and dev2scsi look at,
/// and more.
fn walk(descriptors: &[u8], active_config: Option<u8>) -> rusb::Result<Vec<(u8, usize)>> {
    let file = usbfs::open(descriptors, active_config);
    // SAFETY: the file is closed after the handle
    let handle = CONTEXT.with(|ctx| unsafe { ctx.open_device_with_fd(file.as_raw_fd()) })?;
    let device = handle.device();
    let desc = device.device_descriptor()?;
    let _ = format!("{desc:?} {:?}", (desc.vendor_id(), desc.product_id()));

    let config = device.active_config_descriptor()?;
    let _ = format!("{config:?}");
    let mut interfaces = vec![];
    for interface in config.interfaces() {
        let number = interface.number();
        for desc in interface.descriptors() {
            assert_eq!(desc.interface_number(), number);
            let _ = format!("{desc:?}");
            let mut endpoints = 0;
            for endpoint in desc.endpoint_descriptors() {
                let _ = format!("{endpoint:?}");
                let _ = (endpoint.transfer_type(), endpoint.direction());
                endpoints += 1;
            }
            assert_eq!(endpoints, usize::from(desc.num_endpoints()));
            interfaces.push((desc.class_code(), endpoints));
        }
    }
    Ok(interfaces)
}

/// Open the device like dev2scsi, up to the claim of its interface.
fn mass_storage(descriptors: &[u8], active_config: Option<u8>) -> Option<u32> {
    let file = usbfs::open(descriptors, active_config);
    if let Err(err) = MassStorage::from_opened_file(file).map(drop) {
        let _ = err.to_string();
    } else {
        panic!("opened without claiming the interface");
    }
    let claimed = usbfs::claimed();
    assert!(claimed.len() <= 1, "{claimed:?}");
    let interface = *claimed.first()?;
    // The number is the one of the first setting, the class may be in another
    let has = |check: &dyn Fn(&[u8]) -> bool| {
        descriptors
            .windows(9)
            .any(|desc| desc[1] == DT_INTERFACE && u32::from(desc[2]) == interface && check(desc))
    };
    assert!(
        has(&|desc| desc[5] == MASS_STORAGE && desc[7] == BULK_ONLY),
        "interface {interface} isn't a mass storage"
    );
    Some(interface)
}

/// Input for a device with these configurations: value, number of interfaces
/// and descriptors following the one of the configuration. The first one is
/// active.
fn device(configs: &[(u8, u8, &[&[u8]])]) -> Vec<u8> {
    let mut data = vec![configs[0].0];
    data.extend([
        18, 1, 0, 2, 0, 0, 0, 64, 0x34, 0x12, 0x78, 0x56, 0, 1, 1, 2, 3,
    ]);
    data.push(configs.len() as u8);
    for (value, interfaces, descriptors) in configs {
        let descriptors = descriptors.concat();
        data.extend([9, 2]);
        data.extend((9 + descriptors.len() as u16).to_le_bytes());
        data.extend([*interfaces, *value, 0, 0x80, 50]);
        data.extend(descriptors);
    }
    data
}

const MSC_INTERFACE: &[u8] = &[9, DT_INTERFACE, 0, 0, 2, MASS_STORAGE, 6, BULK_ONLY, 0];
const BULK_IN: &[u8] = &[7, 5, 0x81, 2, 0, 2, 0];
const BULK_OUT: &[u8] = &[7, 5, 0x02, 2, 0, 2, 0];
/// SuperSpeed endpoint companion
const COMPANION: &[u8] = &[6, 0x30, 15, 0, 0, 0];

/// Seeds, with their name.
pub fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    let hid_desc: &[u8] = &[9, 0x21, 0x11, 1, 0, 1, 0x22, 52, 0];
    let interrupt_in: &[u8] = &[7, 5, 0x81, 3, 8, 0, 10];
    let mouse: &[&[u8]] = &[
        &[9, DT_INTERFACE, 0, 0, 1, 3, 1, 2, 0],
        hid_desc,
        interrupt_in,
    ];
    let storage: &[&[u8]] = &[MSC_INTERFACE, BULK_IN, BULK_OUT];
    vec![
        ("storage", device(&[(1, 1, storage)])),
        ("mouse", device(&[(1, 1, mouse)])),
        (
            // Bulk only and UAS settings
            "storage_uas",
            device(&[(
                1,
                1,
                &[
                    MSC_INTERFACE,
                    BULK_IN,
                    COMPANION,
                    BULK_OUT,
                    COMPANION,
                    &[9, DT_INTERFACE, 0, 1, 2, MASS_STORAGE, 6, 0x62, 0],
                    BULK_IN,
                    COMPANION,
                    // Pipe usage
                    &[4, 0x24, 3, 0],
                    BULK_OUT,
                    COMPANION,
                    &[4, 0x24, 4, 0],
                ],
            )]),
        ),
        (
            // Interface association, then a mouse and a mass storage
            "composite",
            device(&[(
                1,
                2,
                &[
                    &[8, 11, 0, 2, 0, 0, 0, 0],
                    &[9, DT_INTERFACE, 0, 0, 1, 3, 1, 2, 0],
                    hid_desc,
                    interrupt_in,
                    &[9, DT_INTERFACE, 1, 0, 2, MASS_STORAGE, 6, BULK_ONLY, 0],
                    BULK_IN,
                    BULK_OUT,
                ],
            )]),
        ),
        ("two_configs", device(&[(2, 1, storage), (1, 1, mouse)])),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(name: &str) -> Found {
        let seeds = seeds();
        run(&seeds.iter().find(|seed| seed.0 == name).unwrap().1)
    }

    #[test]
    fn seeds_are_parsed() {
        for (name, interfaces, claimed) in [
            ("storage", vec![(8, 2)], Some(0)),
            ("mouse", vec![(3, 1)], None),
            ("storage_uas", vec![(8, 2), (8, 2)], Some(0)),
            ("composite", vec![(3, 1), (8, 2)], Some(1)),
            ("two_configs", vec![(8, 2)], Some(0)),
        ] {
            let expected = Found {
                interfaces,
                claimed,
            };
            assert_eq!(found(name), expected, "{name}");
        }
    }

    #[test]
    fn active_configuration() {
        let mut data = device(&[(2, 0, &[]), (1, 1, &[MSC_INTERFACE, BULK_IN, BULK_OUT])]);
        assert_eq!(run(&data).claimed, None);
        data[0] = 1;
        assert_eq!(run(&data).claimed, Some(0));
        // No answer: the first one
        data[0] = 0xff;
        assert_eq!(run(&data).claimed, None);
    }

    #[test]
    fn descriptor_cut_short() {
        // Endpoints announced but not parsed: null pointer in libusb < 1.0.30
        let hid_cut: &[u8] = &[9, 0x21, 0x11, 1];
        let data = device(&[(1, 1, &[MSC_INTERFACE, hid_cut])]);
        let expected = Found {
            interfaces: vec![(8, 0)],
            claimed: None,
        };
        assert_eq!(run(&data), expected);
    }

    #[test]
    fn truncated() {
        for (_, seed) in seeds() {
            for len in 0..seed.len() {
                run(&seed[..len]);
            }
        }
    }
}
