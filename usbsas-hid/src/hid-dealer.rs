//! HID dealer: starts a `hid-user` driver for each HID device plugged (on an
//! allowed port if `ports_hid` is configured), and stops it when the device is
//! unplugged.

use mio::{Events, Interest, Poll, Token};
use std::{
    collections::HashMap,
    error::Error,
    ffi::OsStr,
    process::{Child, Command},
    sync::{LazyLock, Mutex, mpsc},
    thread, time,
};
use usbsas_config::{conf_parse, conf_read};
use usbsas_utils::{USBSAS_BIN_PATH, clap::UsbsasClap};

/// Maximum number of hid-user processes running at the same time: a device
/// declaring itself as many HID devices can't start an unbounded number of
/// drivers.
const MAX_HID_USERS: usize = 3;

/// Running hid-user processes, by (bus, device) numbers.
static HM_SONS: LazyLock<Mutex<HashMap<(u8, u8), Child>>> = LazyLock::new(|| {
    let hm = HashMap::new();
    Mutex::new(hm)
});

/// Event sent by the udev thread.
enum DevEvent {
    Update(u8, u8),
    Remove(u8, u8),
}

/// Spawn hid-user for a device, with a minimal environment.
fn run_son(busnum: u8, devnum: u8) -> Result<Child, std::io::Error> {
    let mut filtered_env: HashMap<String, String> = std::env::vars()
        .filter(|(k, _)| {
            k == "TERM"
                || k == "LANG"
                || k == "HOME"
                || k == "PATH"
                || k == "RUST_LOG"
                || k == "RUST_BACKTRACE"
        })
        .collect();

    filtered_env.insert("BUSNUM".to_owned(), format!("{busnum}"));
    filtered_env.insert("DEVNUM".to_owned(), format!("{devnum}"));

    Command::new(format!("{USBSAS_BIN_PATH}/hid-user"))
        .env_clear()
        .envs(&filtered_env)
        .spawn()
}

/// (Re)start the hid-user of a device.
fn update_entry(busnum: u8, devnum: u8) {
    let mut sons = HM_SONS.lock().unwrap();
    let key = (busnum, devnum);
    if let Some(mut child) = sons.remove(&key) {
        log::debug!("killing hid-user for {busnum} {devnum}");
        child.kill().expect("Cannot kill son");
        let result = child.wait();
        log::debug!("wait: {result:?}");
    }

    // Don't count processes that exited but weren't reaped yet
    reap_sons(&mut sons);
    if sons.len() >= MAX_HID_USERS {
        log::error!(
            "Not running hid-user for {busnum} {devnum}: already {MAX_HID_USERS} HID devices in use"
        );
        return;
    }

    log::debug!("Run hid-user with {busnum} {devnum}");
    match run_son(busnum, devnum) {
        Ok(child) => {
            sons.insert(key, child);
        }
        Err(err) => {
            log::error!("Cannot run hid-user: {}", err);
        }
    }
}

/// Stop the hid-user of an unplugged device.
fn remove_entry(busnum: u8, devnum: u8) {
    log::debug!("Incoming remove for {busnum} {devnum}!");

    let mut sons = HM_SONS.lock().unwrap();
    let key = (busnum, devnum);
    if let Some(mut child) = sons.remove(&key) {
        log::info!("HID device unplugged, killing hid-user for {busnum} {devnum}");
        child.kill().expect("Cannot kill son");
        let result = child.wait();
        log::debug!("wait: {result:?}");
    } else {
        log::debug!("No hid-user for {busnum} {devnum}");
    }
}

/// Remove the hid-user processes that exited from `sons`.
fn reap_sons(sons: &mut HashMap<(u8, u8), Child>) {
    sons.retain(|&_, child| match child.try_wait() {
        Ok(Some(status)) => {
            log::debug!("Son {:?} ended with status {status}", child.id());
            false
        }
        Ok(None) => true,
        Err(err) => {
            log::error!("Wait son {:?} error {err:?}", child.id());
            false
        }
    })
}

/// Reap hid-user processes that exited, every second.
fn wait_sons() -> ! {
    loop {
        reap_sons(&mut HM_SONS.lock().unwrap());
        let wait_time = time::Duration::from_millis(1000);
        thread::sleep(wait_time);
    }
}

/// Whether `ID_USB_INTERFACES` (`:CCSSPP:CCSSPP:`) declares a HID
/// interface (class 03).
fn has_hid_interface(interfaces: &str) -> bool {
    interfaces
        .split(':')
        .any(|iface| iface.get(0..2) == Some("03"))
}

/// Physical path of a device: its bus number followed by the ports of its
/// sysfs `devpath` (e.g. `1.4` -> `[bus, 1, 4]`).
fn port_path(busnum: u8, devpath: &str) -> Option<Vec<u8>> {
    let mut path = vec![busnum];
    for port in devpath.split('.') {
        path.push(port.parse::<u8>().ok()?);
    }
    Some(path)
}

/// (busnum, devnum) of a device, from its udev properties.
fn busnum_devnum(device: &udev::Device) -> Option<(u8, u8)> {
    let busnum = device
        .property_value("BUSNUM")?
        .to_string_lossy()
        .parse::<u8>()
        .ok()?;
    let devnum = device
        .property_value("DEVNUM")?
        .to_string_lossy()
        .parse::<u8>()
        .ok()?;
    Some((busnum, devnum))
}

/// Check device is HID and is plugged on an allowed port
/// returns its (busnum, devnum)
fn checked_busnum_devnum(
    device: &udev::Device,
    ports_hid: &Option<Vec<Vec<u8>>>,
) -> Option<(u8, u8)> {
    if !has_hid_interface(
        &device
            .property_value("ID_USB_INTERFACES")?
            .to_string_lossy(),
    ) {
        return None;
    }

    let (busnum, devnum) = busnum_devnum(device)?;

    // Check physical port matches config if specified
    if let Some(ports_hid) = ports_hid {
        let dev_path = port_path(
            busnum,
            &device.attribute_value("devpath")?.to_string_lossy(),
        )?;
        if !ports_hid.contains(&dev_path) {
            log::warn!(
                "HID device ({busnum}, {devnum}) not allowed on this physical port ({dev_path:?})"
            );
            return None;
        }
    };

    Some((busnum, devnum))
}

/// Description of a device for logs.
fn dev_info(device: &udev::Device) -> String {
    format!(
        "ProductID: {}, VendorId: {}, Manufacturer: '{}', Product: '{}', Serial: {}",
        u32::from_str_radix(
            &device
                .attribute_value("idVendor")
                .unwrap_or(OsStr::new("0"))
                .to_string_lossy(),
            16,
        )
        .unwrap_or(0),
        u32::from_str_radix(
            &device
                .attribute_value("idProduct")
                .unwrap_or(OsStr::new("0"))
                .to_string_lossy(),
            16,
        )
        .unwrap_or(0),
        device
            .attribute_value("manufacturer")
            .unwrap_or(OsStr::new("unknown"))
            .to_string_lossy(),
        device
            .attribute_value("product")
            .unwrap_or(OsStr::new("unknown"))
            .to_string_lossy(),
        device
            .attribute_value("serial")
            .unwrap_or(OsStr::new("unknown"))
            .to_string_lossy(),
    )
}

/// Look for already plugged HID devices then monitor udev events for new ones
fn handle_udev_events(
    tx: mpsc::Sender<DevEvent>,
    ports_hid: Option<Vec<Vec<u8>>>,
) -> Result<(), Box<dyn Error>> {
    let monitor = udev::MonitorBuilder::new()?.match_subsystem_devtype("usb", "usb_device")?;
    let mut poll = Poll::new()?;

    let mut socket = monitor.listen()?;
    let mut events = Events::with_capacity(1024);

    poll.registry()
        .register(&mut socket, Token(0), Interest::READABLE)?;

    // Scan already plugged devices and update the HID ones
    let mut enumerator = udev::Enumerator::new()?;
    enumerator.match_subsystem("usb")?;

    for dev in enumerator.scan_devices()? {
        if let Some((busnum, devnum)) = checked_busnum_devnum(&dev, &ports_hid) {
            log::info!(
                "HID device already plugged at startup: {} - {} / {}",
                busnum,
                devnum,
                dev_info(&dev)
            );
            tx.send(DevEvent::Update(busnum, devnum))?;
        }
    }

    // Handle udev events
    loop {
        poll.poll(&mut events, None)?;

        for event in &events {
            if event.token() == Token(0) && event.is_readable() {
                for ev in socket.iter() {
                    match ev.event_type() {
                        udev::EventType::Add | udev::EventType::Change => {
                            if let Some((busnum, devnum)) =
                                checked_busnum_devnum(&ev.device(), &ports_hid)
                            {
                                log::info!(
                                    "HID device plugged: {} - {} / {}",
                                    busnum,
                                    devnum,
                                    dev_info(&ev.device())
                                );
                                tx.send(DevEvent::Update(busnum, devnum))?;
                            }
                        }
                        udev::EventType::Remove => {
                            // The device is gone from sysfs, its port can't be
                            // checked: stop its hid-user if there is one
                            if let Some((busnum, devnum)) = busnum_devnum(&ev.device()) {
                                log::debug!("USB device unplugged: {busnum} - {devnum}");

                                tx.send(DevEvent::Remove(busnum, devnum))?;
                            }
                        }
                        ev => log::debug!("Unsupported udev event: {ev}"),
                    }
                }
            }
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    usbsas_utils::log::init_logger_with("info");

    let matches = usbsas_utils::clap::new_usbsas_cmd("hid-dealer")
        .add_config_arg()
        .get_matches();
    let config_path = matches.get_one::<String>("config").unwrap().to_owned();

    usbsas_sandbox::landlock(
        Some(&[
            "/proc/",
            "/run/udev",
            "/sys/bus/",
            "/sys/class/",
            "/sys/devices/",
            "/lib",
            "/usr/lib",
            &config_path,
            USBSAS_BIN_PATH,
        ]),
        Some(&["/dev/bus/usb", "/dev/uinput"]),
        // hid-user and its dynamic loader
        Some(&[USBSAS_BIN_PATH, "/lib", "/usr/lib"]),
        None,
        None,
    )?;

    let config = conf_parse(&conf_read(&config_path)?)?;

    let hid_ports = if let Some(config) = config.usb_port_accesses {
        config.ports_hid
    } else {
        None
    };

    thread::spawn(wait_sons);

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Err(err) = handle_udev_events(tx, hid_ports) {
            log::error!("udev events thread error: {err}");
        }
    });

    for event in rx {
        match event {
            DevEvent::Update(busnum, devnum) => update_entry(busnum, devnum),
            DevEvent::Remove(busnum, devnum) => remove_entry(busnum, devnum),
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_interface() {
        assert!(has_hid_interface(":030102:"));
        assert!(has_hid_interface(":080650:030000:"));
        assert!(!has_hid_interface(":080650:"));
        assert!(!has_hid_interface(":090000:"));
        assert!(!has_hid_interface(":3:"));
        assert!(!has_hid_interface(""));
    }

    #[test]
    fn physical_port_path() {
        assert_eq!(port_path(1, "4"), Some(vec![1, 4]));
        assert_eq!(port_path(3, "1.4.2"), Some(vec![3, 1, 4, 2]));
        assert_eq!(port_path(1, "1.x"), None);
        assert_eq!(port_path(1, "300"), None);
        assert_eq!(port_path(1, ""), None);
    }
}
