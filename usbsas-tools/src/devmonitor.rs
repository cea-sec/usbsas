//! Simple program that displays plugged & unplugged USB device with their
//! logical path to configure USB ports restrictions in usbsas.
//!
//! The port path is computed as usbsas-usbdev does (from the `DEVPATH`
//! property), so what is printed here is what usbsas compares with
//! `[usb_port_accesses]`. A device whose event can't be parsed is reported and
//! skipped, it doesn't stop the monitor.

use mio::{Events, Interest, Poll, Token};
use thiserror::Error;

#[derive(Error, Debug, PartialEq)]
enum Error {
    #[error("ParseInt error {0}")]
    ParseInt(#[from] std::num::ParseIntError),
    #[error("{0}")]
    NoValue(&'static str),
}
type Result<T> = std::result::Result<T, Error>;

/// Kinds of a device, from the interface classes of its `ID_USB_INTERFACES`
/// property (`:CCSSPP:CCSSPP:`). All of them are listed: a composite device
/// (for instance a USB key that is also a keyboard) must not look like a plain
/// mass storage device.
fn device_kinds(interfaces: &str) -> String {
    let mut kinds = Vec::new();
    for (class, kind) in [("08", "Mass Storage"), ("03", "HID")] {
        if interfaces
            .split(':')
            .any(|iface| iface.get(0..2) == Some(class))
        {
            kinds.push(kind);
        }
    }
    if kinds.is_empty() {
        "unknown".into()
    } else {
        kinds.join(" + ")
    }
}

/// Port path of a device: its bus number followed by the ports of the last
/// component of its `DEVPATH` (e.g. `.../usb1/1-2/1-2.3` -> `[bus, 2, 3]`).
/// Same as usbsas-usbdev.
fn port_path(busnum: u8, devpath: &str) -> Result<Vec<u8>> {
    let (_, ports) = devpath
        .rsplit('/')
        .next()
        .and_then(|name| name.split_once('-'))
        .ok_or(Error::NoValue("no port in devpath (root hub?)"))?;
    let mut path = vec![busnum];
    for port in ports.split('.') {
        path.push(port.parse::<u8>()?);
    }
    Ok(path)
}

/// Line to print for an udev event on a USB device, `None` for events other
/// than add and remove.
fn describe_event(
    event_type: udev::EventType,
    prop: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>> {
    let busnum = prop("BUSNUM")
        .ok_or(Error::NoValue("no busnum"))?
        .parse::<u8>()?;
    let devnum = prop("DEVNUM")
        .ok_or(Error::NoValue("no devnum"))?
        .parse::<u8>()?;

    Ok(match event_type {
        udev::EventType::Add => {
            let kinds = prop("ID_USB_INTERFACES").map_or("unknown".into(), |i| device_kinds(&i));
            let path = port_path(
                busnum,
                &prop("DEVPATH").ok_or(Error::NoValue("no devpath"))?,
            )?;
            Some(format!(
                "Add {kinds} device ({busnum}, {devnum}), on USB port: {path:?}"
            ))
        }
        udev::EventType::Remove => Some(format!("Remove device ({busnum}, {devnum})")),
        _ => None,
    })
}

fn main() -> std::io::Result<()> {
    env_logger::init_from_env(env_logger::Env::default().filter_or("RUST_LOG", "info"));

    let monitor = udev::MonitorBuilder::new()?.match_subsystem_devtype("usb", "usb_device")?;
    let mut poll = Poll::new()?;
    let mut socket = monitor.listen()?;
    let mut events = Events::with_capacity(1024);

    poll.registry()
        .register(&mut socket, Token(0), Interest::READABLE)?;

    loop {
        poll.poll(&mut events, None)?;

        for event in &events {
            if event.token() != Token(0) || !event.is_readable() {
                continue;
            }
            for ev in socket.iter() {
                log::trace!("{ev:#?}");
                let prop = |name: &str| {
                    ev.property_value(name)
                        .map(|val| val.to_string_lossy().into_owned())
                };
                match describe_event(ev.event_type(), prop) {
                    Ok(Some(line)) => log::info!("{line}"),
                    Ok(None) => (),
                    Err(err) => log::warn!(
                        "{:?} event on {}: {err}",
                        ev.event_type(),
                        ev.syspath().display()
                    ),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use udev::EventType;

    /// Properties of a USB key on port 1-1.2, as sent by udevd, with `set`
    /// added or replaced and `unset` removed.
    fn props(set: &[(&str, &str)], unset: &[&str]) -> impl Fn(&str) -> Option<String> {
        let mut map: HashMap<String, String> = [
            ("BUSNUM", "001"),
            ("DEVNUM", "021"),
            ("DEVPATH", "/devices/pci0000:00/0000:00:14.0/usb1/1-1/1-1.2"),
            ("ID_USB_INTERFACES", ":080650:"),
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

    fn describe(
        event_type: EventType,
        set: &[(&str, &str)],
        unset: &[&str],
    ) -> Result<Option<String>> {
        describe_event(event_type, props(set, unset))
    }

    #[test]
    fn kinds() {
        assert_eq!(device_kinds(":080650:"), "Mass Storage");
        // UAS and optical drives are mass storage too
        assert_eq!(device_kinds(":080662:"), "Mass Storage");
        assert_eq!(device_kinds(":080250:"), "Mass Storage");
        assert_eq!(device_kinds(":030101:030102:"), "HID");
        // Composite: both are reported, whatever the order
        assert_eq!(device_kinds(":030101:080650:"), "Mass Storage + HID");
        assert_eq!(device_kinds(":080650:030101:"), "Mass Storage + HID");
        assert_eq!(device_kinds(":0e0100:0e0200:"), "unknown");
        assert_eq!(device_kinds(""), "unknown");
        assert_eq!(device_kinds(":0:"), "unknown");
        // "08" or "03" elsewhere than in the class isn't a match
        assert_eq!(device_kinds(":ff0803:ff0308:"), "unknown");
    }

    #[test]
    fn port_paths() {
        assert_eq!(port_path(1, "/devices/x/usb1/1-3"), Ok(vec![1, 3]));
        assert_eq!(
            port_path(5, "/devices/x/usb5/5-2/5-2.3/5-2.3.1"),
            Ok(vec![5, 2, 3, 1])
        );
        assert_eq!(port_path(2, "2-4.1"), Ok(vec![2, 4, 1]));
        // Root hub: no port
        assert!(matches!(
            port_path(1, "/devices/pci0000:00/0000:00:14.0/usb1"),
            Err(Error::NoValue(_))
        ));
        // Ports that aren't u8
        assert!(matches!(port_path(1, "/x/1-256"), Err(Error::ParseInt(_))));
        assert!(matches!(port_path(1, "/x/1-2..3"), Err(Error::ParseInt(_))));
        assert!(matches!(port_path(1, "/x/1-"), Err(Error::ParseInt(_))));
        // The interface number isn't a port
        assert!(matches!(
            port_path(1, "/x/1-2:1.0"),
            Err(Error::ParseInt(_))
        ));
        assert!(matches!(port_path(1, ""), Err(Error::NoValue(_))));
    }

    #[test]
    fn add() {
        assert_eq!(
            describe(EventType::Add, &[], &[]),
            Ok(Some(
                "Add Mass Storage device (1, 21), on USB port: [1, 1, 2]".into()
            ))
        );
        assert_eq!(
            describe(
                EventType::Add,
                &[("ID_USB_INTERFACES", ":080650:030101:")],
                &[]
            ),
            Ok(Some(
                "Add Mass Storage + HID device (1, 21), on USB port: [1, 1, 2]".into()
            ))
        );
        // Still reported without interfaces, so its port can be configured
        assert_eq!(
            describe(EventType::Add, &[], &["ID_USB_INTERFACES"]),
            Ok(Some(
                "Add unknown device (1, 21), on USB port: [1, 1, 2]".into()
            ))
        );
    }

    #[test]
    fn remove() {
        // Remove events don't need DEVPATH nor interfaces
        assert_eq!(
            describe(EventType::Remove, &[], &["DEVPATH", "ID_USB_INTERFACES"]),
            Ok(Some("Remove device (1, 21)".into()))
        );
    }

    #[test]
    fn other_events() {
        for event_type in [EventType::Bind, EventType::Unbind, EventType::Change] {
            assert_eq!(describe(event_type, &[], &[]), Ok(None));
        }
    }

    #[test]
    fn invalid() {
        for event_type in [EventType::Add, EventType::Remove] {
            assert_eq!(
                describe(event_type, &[], &["BUSNUM"]),
                Err(Error::NoValue("no busnum"))
            );
            assert_eq!(
                describe(event_type, &[], &["DEVNUM"]),
                Err(Error::NoValue("no devnum"))
            );
            assert!(matches!(
                describe(event_type, &[("BUSNUM", "256")], &[]),
                Err(Error::ParseInt(_))
            ));
            assert!(matches!(
                describe(event_type, &[("DEVNUM", "-1")], &[]),
                Err(Error::ParseInt(_))
            ));
        }
        assert_eq!(
            describe(EventType::Add, &[], &["DEVPATH"]),
            Err(Error::NoValue("no devpath"))
        );
    }
}
