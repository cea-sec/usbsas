//! Devices from their udev properties. Names and serial numbers are strings of
//! the device, which is untrusted.

use crate::{Error, Result};
use log::info;
use usbsas_config::UsbPortAccesses;
use usbsas_proto::common::UsbDevice;

/// Decode a property encoded by udev (`ID_VENDOR_ENC`, `ID_MODEL_ENC`):
/// unsafe bytes are written as `\xNN`.
pub fn udev_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && bytes.get(i + 1) == Some(&b'x')
            && let Some(byte) = bytes
                .get(i + 2..i + 4)
                // `from_str_radix` accepts a sign
                .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            decoded.push(byte);
            i += 4;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Port path of a device (bus number then ports, e.g. `[1, 1, 2]`), from its
/// bus number and the last component of its `DEVPATH` (e.g. `.../usb1/1-1.2`).
pub fn port_path(busnum: u8, devpath: &str) -> Result<Vec<u8>> {
    let (_, ports) = devpath
        .rsplit('/')
        .next()
        .and_then(|name| name.split_once('-'))
        .ok_or(Error::NoneValue)?;
    let mut dev_path = vec![busnum];
    for port in ports.split('.') {
        dev_path.push(port.parse::<u8>()?);
    }
    Ok(dev_path)
}

/// Build a device from its udev properties.
/// Returns `None` if the device is plugged on a port that is neither a source nor
/// a destination port.
pub fn usb_device_from_props(
    prop: impl Fn(&str) -> Option<String>,
    usb_port_accesses: &Option<UsbPortAccesses>,
) -> Result<Option<UsbDevice>> {
    let busnum = prop("BUSNUM").ok_or(Error::NoneValue)?.parse::<u8>()?;
    let dev_path = port_path(busnum, &prop("DEVPATH").ok_or(Error::NoneValue)?)?;

    // Check if device is connected to an allowed port if policy configured
    let (is_src, mut is_dst) = if let Some(config) = usb_port_accesses {
        (
            if let Some(ref ports) = config.ports_src {
                ports.contains(&dev_path)
            } else {
                true
            },
            if let Some(ref ports) = config.ports_dst {
                ports.contains(&dev_path)
            } else {
                true
            },
        )
    } else {
        (true, true)
    };

    // Never destination if optical disk reader
    if prop("ID_USB_INTERFACES")
        .ok_or(Error::NoneValue)?
        .contains(":080250:")
    {
        is_dst = false;
    }

    if !is_src && !is_dst {
        log::warn!(
            "Ignoring device plugged in unauthorized port {:?}",
            dev_path.as_slice()
        );
        return Ok(None);
    }

    let dev = UsbDevice {
        busnum: busnum.into(),
        devnum: prop("DEVNUM").ok_or(Error::NoneValue)?.parse::<u32>()?,
        vendorid: u32::from_str_radix(&prop("ID_VENDOR_ID").unwrap_or("0".into()), 16)?,
        productid: u32::from_str_radix(&prop("ID_MODEL_ID").unwrap_or("0".into()), 16)?,
        manufacturer: prop("ID_VENDOR_ENC").map_or("unknown".into(), |v| udev_decode(&v)),
        description: prop("ID_MODEL_ENC").map_or("unknown".into(), |v| udev_decode(&v)),
        serial: prop("ID_SERIAL_SHORT").unwrap_or("unknown".into()),
        dev_size: None,
        block_size: None,
        is_src,
        is_dst,
    };

    info!(
        "Device plugged {}-{} ({} - {} - {}) {:?}, src: {}, dst: {}]",
        dev.busnum,
        dev.devnum,
        dev.manufacturer,
        dev.description,
        dev.serial,
        dev_path.as_slice(),
        dev.is_src,
        dev.is_dst
    );

    Ok(Some(dev))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Properties of a USB key on port 1-1.2, as sent by udevd, with `set`
    /// added or replaced and `unset` removed.
    fn props(set: &[(&str, &str)], unset: &[&str]) -> impl Fn(&str) -> Option<String> {
        let mut map: HashMap<String, String> = [
            ("BUSNUM", "001"),
            ("DEVNUM", "021"),
            ("DEVPATH", "/devices/pci0000:00/0000:00:14.0/usb1/1-1/1-1.2"),
            ("ID_USB_INTERFACES", ":080650:"),
            ("ID_VENDOR_ID", "0781"),
            ("ID_MODEL_ID", "5581"),
            ("ID_VENDOR_ENC", "SanDisk\\x27s"),
            ("ID_MODEL_ENC", "Ultra\\x20USB\\x203.0"),
            ("ID_SERIAL_SHORT", "4C530001"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        for (k, v) in set {
            map.insert(k.to_string(), v.to_string());
        }
        for k in unset {
            map.remove(*k);
        }
        move |name| map.get(name).cloned()
    }

    pub(crate) fn device(set: &[(&str, &str)], unset: &[&str]) -> UsbDevice {
        usb_device_from_props(props(set, unset), &None)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn decode() {
        assert_eq!(udev_decode("Ultra\\x20USB\\x203.0"), "Ultra USB 3.0");
        assert_eq!(udev_decode("\\xc3\\xa9"), "é");
        assert_eq!(udev_decode("\\x5cx41"), "\\x41");
        // Not an escape: kept as is
        assert_eq!(udev_decode("a\\x2"), "a\\x2");
        assert_eq!(udev_decode("a\\xzz\\"), "a\\xzz\\");
        assert_eq!(udev_decode("a\\y"), "a\\y");
        assert_eq!(udev_decode("a\\x+5"), "a\\x+5");
        assert_eq!(udev_decode(""), "");
        // Invalid UTF-8
        assert_eq!(udev_decode("a\\xffb"), "a\u{fffd}b");
    }

    #[test]
    fn ports() {
        assert_eq!(port_path(1, "/devices/x/usb1/1-10").unwrap(), [1, 10]);
        assert_eq!(
            port_path(3, "/devices/x/usb3/3-1/3-1.4/3-1.4.2").unwrap(),
            [3, 1, 4, 2]
        );
        // Root hub
        assert!(port_path(1, "/devices/x/usb1").is_err());
        assert!(port_path(1, "").is_err());
        assert!(port_path(1, "/devices/x/usb1/1-").is_err());
        assert!(port_path(1, "/devices/x/usb1/1-a").is_err());
        assert!(port_path(1, "/devices/x/usb1/1-1..2").is_err());
        assert!(port_path(1, "/devices/x/usb1/1-1.256").is_err());
    }

    #[test]
    fn device_props() {
        let dev = device(&[], &[]);
        assert_eq!((dev.busnum, dev.devnum), (1, 21));
        assert_eq!((dev.vendorid, dev.productid), (0x0781, 0x5581));
        assert_eq!(dev.manufacturer, "SanDisk's");
        assert_eq!(dev.description, "Ultra USB 3.0");
        assert_eq!(dev.serial, "4C530001");
        assert_eq!((dev.dev_size, dev.block_size), (None, None));
        assert!(dev.is_src && dev.is_dst);

        // Optional properties
        let dev = device(
            &[],
            &[
                "ID_VENDOR_ID",
                "ID_MODEL_ID",
                "ID_VENDOR_ENC",
                "ID_MODEL_ENC",
                "ID_SERIAL_SHORT",
            ],
        );
        assert_eq!((dev.vendorid, dev.productid), (0, 0));
        assert_eq!(dev.manufacturer, "unknown");
        assert_eq!(dev.description, "unknown");
        assert_eq!(dev.serial, "unknown");

        // Optical disk readers are never destinations
        let dev = device(&[("ID_USB_INTERFACES", ":080250:")], &[]);
        assert!(dev.is_src && !dev.is_dst);
        let dev = device(&[("ID_USB_INTERFACES", ":080650:080250:")], &[]);
        assert!(dev.is_src && !dev.is_dst);
    }

    #[test]
    fn device_props_errors() {
        for name in ["BUSNUM", "DEVNUM", "DEVPATH", "ID_USB_INTERFACES"] {
            assert!(
                usb_device_from_props(props(&[], &[name]), &None).is_err(),
                "missing {name}"
            );
        }
        for (name, value) in [
            ("BUSNUM", "256"),
            ("BUSNUM", ""),
            ("DEVNUM", "-1"),
            ("DEVNUM", "x"),
            ("DEVPATH", "/devices/x/usb1"),
            ("DEVPATH", "/devices/x/usb1/1-1.x"),
            ("ID_VENDOR_ID", "zz"),
            ("ID_MODEL_ID", "123456789"),
        ] {
            assert!(
                usb_device_from_props(props(&[(name, value)], &[]), &None).is_err(),
                "{name}={value}"
            );
        }
    }

    #[test]
    fn port_policy() {
        let policy = |src: Option<Vec<Vec<u8>>>, dst: Option<Vec<Vec<u8>>>| {
            Some(UsbPortAccesses {
                ports_src: src,
                ports_dst: dst,
                ports_hid: None,
            })
        };
        let on_port = |port: &str, interfaces: &str, accesses: &Option<UsbPortAccesses>| {
            let devpath = format!("/devices/x/usb1/{port}");
            usb_device_from_props(
                props(
                    &[("DEVPATH", &devpath), ("ID_USB_INTERFACES", interfaces)],
                    &[],
                ),
                accesses,
            )
            .unwrap()
            .map(|dev| (dev.is_src, dev.is_dst))
        };
        let key = ":080650:";
        let optical = ":080250:";

        let accesses = policy(Some(vec![vec![1, 1, 2]]), Some(vec![vec![1, 3]]));
        assert_eq!(on_port("1-1.2", key, &accesses), Some((true, false)));
        assert_eq!(on_port("1-3", key, &accesses), Some((false, true)));
        assert_eq!(on_port("1-4", key, &accesses), None);
        // Same port numbers on another bus
        assert_eq!(
            usb_device_from_props(props(&[("BUSNUM", "2")], &[]), &accesses).unwrap(),
            None
        );
        // Prefix of an allowed port
        assert_eq!(on_port("1-1", key, &accesses), None);
        // Optical disk reader on a destination port
        assert_eq!(on_port("1-3", optical, &accesses), None);
        assert_eq!(on_port("1-1.2", optical, &accesses), Some((true, false)));

        // Unset lists allow every port
        let accesses = policy(Some(vec![vec![1, 1, 2]]), None);
        assert_eq!(on_port("1-1.2", key, &accesses), Some((true, true)));
        assert_eq!(on_port("1-4", key, &accesses), Some((false, true)));
        let accesses = policy(None, Some(vec![vec![1, 3]]));
        assert_eq!(on_port("1-4", key, &accesses), Some((true, false)));
        assert_eq!(on_port("1-3", optical, &accesses), Some((true, false)));
        let accesses = policy(None, None);
        assert_eq!(on_port("1-4", key, &accesses), Some((true, true)));

        // Empty lists allow none
        let accesses = policy(Some(vec![]), Some(vec![]));
        assert_eq!(on_port("1-1.2", key, &accesses), None);
    }
}
