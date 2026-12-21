//! Fuzz target of the parsing of the udev properties of a USB device, some of
//! them being strings of the device.
//!
//! The input is the properties, a `NAME=value` per line like `udevadm info -q
//! property` prints them.

use std::collections::HashMap;
use usbsas_config::UsbPortAccesses;
use usbsas_proto::common::UsbDevice;
use usbsas_usbdev::device::{port_path, udev_decode, usb_device_from_props};

type Props = HashMap<String, String>;

/// Parse the properties, returns the device if it is accepted without policy.
pub fn run(data: &[u8]) -> Option<UsbDevice> {
    let mut props = Props::new();
    for line in data.split(|byte| *byte == b'\n') {
        let Some(pos) = line.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        let (name, value) = (&line[..pos], &line[pos + 1..]);
        check_decode(value);
        props.insert(
            String::from_utf8_lossy(name).into_owned(),
            String::from_utf8_lossy(value).into_owned(),
        );
    }

    let dev = parse(&props, None, None).ok()?.expect("ignored");
    check_device(&props, &dev);
    check_policy(&props, &dev);
    Some(dev)
}

fn parse(
    props: &Props,
    ports_src: Option<Vec<Vec<u8>>>,
    ports_dst: Option<Vec<Vec<u8>>>,
) -> usbsas_usbdev::Result<Option<UsbDevice>> {
    let accesses = UsbPortAccesses {
        ports_src,
        ports_dst,
        ports_hid: None,
    };
    usb_device_from_props(|name| props.get(name).cloned(), &Some(accesses))
}

/// `value` as a string of the device, encoded by udev, then as a string already
/// encoded.
fn check_decode(value: &[u8]) {
    let string = String::from_utf8_lossy(value);
    assert_eq!(udev_decode(&udev_encode(value)), string);
    assert_eq!(udev_decode(&string), naive_decode(&string));
}

/// Like `encode_devnode_name` of systemd: valid non-ASCII characters are kept.
pub fn udev_encode(value: &[u8]) -> String {
    let mut encoded = String::new();
    for chunk in value.utf8_chunks() {
        for c in chunk.valid().chars() {
            if !c.is_ascii() || c.is_ascii_alphanumeric() || "#+-.:=@_".contains(c) {
                encoded.push(c);
            } else {
                encoded.push_str(&format!("\\x{:02x}", c as u32));
            }
        }
        for byte in chunk.invalid() {
            encoded.push_str(&format!("\\x{byte:02x}"));
        }
    }
    encoded
}

/// Only `\xNN`, with two hexadecimal digits, is an escape sequence.
fn naive_decode(value: &str) -> String {
    let digit = |byte: u8| (byte as char).to_digit(16);
    let mut decoded = vec![];
    let mut rest = value.as_bytes();
    while let [first, tail @ ..] = rest {
        if let [b'\\', b'x', high, low, tail @ ..] = rest
            && let (Some(high), Some(low)) = (digit(*high), digit(*low))
        {
            decoded.push((high * 16 + low) as u8);
            rest = tail;
        } else {
            decoded.push(*first);
            rest = tail;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn check_device(props: &Props, dev: &UsbDevice) {
    let number = |name: &str, radix| {
        props
            .get(name)
            .map_or(0, |value| u32::from_str_radix(value, radix).unwrap())
    };
    let string = |name: &str| {
        props
            .get(name)
            .map_or("unknown".into(), |value| naive_decode(value))
    };
    assert_eq!(dev.busnum, number("BUSNUM", 10));
    assert_eq!(dev.devnum, number("DEVNUM", 10));
    assert_eq!(dev.vendorid, number("ID_VENDOR_ID", 16));
    assert_eq!(dev.productid, number("ID_MODEL_ID", 16));
    assert_eq!(dev.manufacturer, string("ID_VENDOR_ENC"));
    assert_eq!(dev.description, string("ID_MODEL_ENC"));
    let serial = props.get("ID_SERIAL_SHORT").map_or("unknown", |s| s);
    assert_eq!(dev.serial, serial);
    assert_eq!((dev.dev_size, dev.block_size), (None, None));
    assert!(dev.is_src);
    assert_eq!(dev.is_dst, !is_optical(props));
}

fn is_optical(props: &Props) -> bool {
    props["ID_USB_INTERFACES"].contains(":080250:")
}

/// A device is only accepted on an allowed port, and an optical disk reader is
/// never a destination.
fn check_policy(props: &Props, dev: &UsbDevice) {
    let port = port_path(dev.busnum as u8, &props["DEVPATH"]).unwrap();
    let parent = port[..port.len() - 1].to_vec();
    let child = [&port[..], &[1]].concat();
    let mut other_bus = port.clone();
    other_bus[0] ^= 1;
    let others = vec![parent, child, other_bus];

    let access = |ports_src: &[Vec<u8>], ports_dst: &[Vec<u8>]| {
        parse(props, Some(ports_src.to_vec()), Some(ports_dst.to_vec()))
            .unwrap()
            .map(|dev| (dev.is_src, dev.is_dst))
    };
    let port = [port];
    let optical = is_optical(props);
    assert_eq!(access(&others, &others), None);
    assert_eq!(access(&port, &others), Some((true, false)));
    let expected = if optical { None } else { Some((false, true)) };
    assert_eq!(access(&others, &port), expected);
    assert_eq!(access(&port, &port), Some((true, !optical)));
}

/// The seeds, with their name.
pub fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    let device = |ports: &str, interfaces: &str, vendor: &[u8], model: &[u8], serial: &str| {
        format!(
            "BUSNUM=001\nDEVNUM=021\nDEVPATH=/devices/pci0000:00/0000:00:14.0/usb1/{ports}\n\
             ID_USB_INTERFACES={interfaces}\nID_VENDOR_ID=0781\nID_MODEL_ID=5581\n\
             ID_VENDOR_ENC={}\nID_MODEL_ENC={}\nID_SERIAL_SHORT={serial}\n",
            udev_encode(vendor),
            udev_encode(model)
        )
        .into_bytes()
    };
    vec![
        (
            "key",
            device(
                "1-1/1-1.2",
                ":080650:",
                b"SanDisk's",
                b"Ultra USB 3.0",
                "4C53",
            ),
        ),
        (
            "optical",
            device("1-3", ":080250:", b"HL-DT-ST", b"DVD, RAM", "KZ_1"),
        ),
        (
            "composite",
            device(
                "1-1.4.2",
                ":080650:030101:",
                "é日".as_bytes(),
                b"a\\x41\xff\n\x1b[2J",
                "",
            ),
        ),
        (
            "minimal",
            b"BUSNUM=1\nDEVNUM=2\nDEVPATH=usb1/1-1\nID_USB_INTERFACES=:080650:".to_vec(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_are_accepted() {
        for (name, seed) in seeds() {
            let dev = run(&seed).unwrap_or_else(|| panic!("{name} refused"));
            assert_eq!(dev.is_dst, name != "optical", "{name}");
        }
        let composite = run(&seeds()[2].1).unwrap();
        assert_eq!(composite.manufacturer, "é日");
        assert_eq!(composite.description, "a\\x41\u{fffd}\n\u{1b}[2J");
    }

    #[test]
    fn encode() {
        // Properties of real devices
        assert_eq!(udev_encode(b"Components, Inc."), "Components\\x2c\\x20Inc.");
        assert_eq!(udev_encode(b"a\\b\xff"), "a\\x5cb\\xff");
        assert_eq!(udev_encode("é".as_bytes()), "é");
    }

    #[test]
    fn decode() {
        assert_eq!(naive_decode("a\\x20b\\xC3\\xa9"), "a bé");
        for value in ["\\", "\\x", "\\x4", "\\x+5", "\\xg0", "\\y41"] {
            assert_eq!(naive_decode(value), value);
        }
    }

    #[test]
    fn refused() {
        assert_eq!(run(b""), None);
        assert_eq!(run(b"BUSNUM=1\nDEVNUM"), None);
    }
}
