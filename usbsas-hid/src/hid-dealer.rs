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
    update_sons(&mut HM_SONS.lock().unwrap(), busnum, devnum, run_son);
}

/// (Re)start the process of a device in `sons` with `spawn`, unless
/// `MAX_HID_USERS` other devices already have one.
fn update_sons(
    sons: &mut HashMap<(u8, u8), Child>,
    busnum: u8,
    devnum: u8,
    spawn: impl FnOnce(u8, u8) -> Result<Child, std::io::Error>,
) {
    let key = (busnum, devnum);
    if let Some(mut child) = sons.remove(&key) {
        log::debug!("killing hid-user for {busnum} {devnum}");
        child.kill().expect("Cannot kill son");
        let result = child.wait();
        log::debug!("wait: {result:?}");
    }

    // Don't count processes that exited but weren't reaped yet
    reap_sons(sons);
    if sons.len() >= MAX_HID_USERS {
        log::error!(
            "Not running hid-user for {busnum} {devnum}: already {MAX_HID_USERS} HID devices in use"
        );
        return;
    }

    log::debug!("Run hid-user with {busnum} {devnum}");
    match spawn(busnum, devnum) {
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

/// The udev properties and sysfs attributes hid-dealer reads from a device,
/// so the checks below can be tested without a real device.
trait DevProps {
    fn property(&self, key: &str) -> Option<String>;
    fn attribute(&self, key: &str) -> Option<String>;
}

impl DevProps for udev::Device {
    fn property(&self, key: &str) -> Option<String> {
        self.property_value(key)
            .map(|val| val.to_string_lossy().into_owned())
    }
    fn attribute(&self, key: &str) -> Option<String> {
        self.attribute_value(key)
            .map(|val| val.to_string_lossy().into_owned())
    }
}

/// (busnum, devnum) of a device, from its udev properties.
fn busnum_devnum(device: &impl DevProps) -> Option<(u8, u8)> {
    let busnum = device.property("BUSNUM")?.parse::<u8>().ok()?;
    let devnum = device.property("DEVNUM")?.parse::<u8>().ok()?;
    Some((busnum, devnum))
}

/// Warning to log at startup when `ports_hid` doesn't restrict HID devices to
/// some ports (not set), or refuses all of them (empty list).
fn ports_hid_warning(ports_hid: &Option<Vec<Vec<u8>>>) -> Option<&'static str> {
    match ports_hid {
        None => Some(
            "no HID port configured (ports_hid in [usb_port_accesses]): \
             HID devices are accepted on every USB port",
        ),
        Some(ports) if ports.is_empty() => {
            Some("ports_hid in [usb_port_accesses] is empty: every HID device is refused")
        }
        Some(_) => None,
    }
}

/// Check device is HID and is plugged on an allowed port
/// returns its (busnum, devnum)
fn checked_busnum_devnum(
    device: &impl DevProps,
    ports_hid: &Option<Vec<Vec<u8>>>,
) -> Option<(u8, u8)> {
    if !has_hid_interface(&device.property("ID_USB_INTERFACES")?) {
        return None;
    }

    let (busnum, devnum) = busnum_devnum(device)?;

    // Check physical port matches config if specified
    if let Some(ports_hid) = ports_hid {
        let dev_path = port_path(busnum, &device.attribute("devpath")?)?;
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
    if let Some(warning) = ports_hid_warning(&hid_ports) {
        log::warn!("{warning}");
    }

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

    /// Fake udev device: properties and sysfs attributes.
    #[derive(Default)]
    struct FakeDev {
        props: HashMap<&'static str, &'static str>,
        attrs: HashMap<&'static str, &'static str>,
    }

    impl FakeDev {
        /// HID keyboard on bus 1, device 5, plugged at `devpath`.
        fn hid(devpath: &'static str) -> Self {
            let mut dev = FakeDev::default();
            dev.props.insert("ID_USB_INTERFACES", ":030101:");
            dev.props.insert("BUSNUM", "001");
            dev.props.insert("DEVNUM", "005");
            dev.attrs.insert("devpath", devpath);
            dev
        }
    }

    impl DevProps for FakeDev {
        fn property(&self, key: &str) -> Option<String> {
            self.props.get(key).map(|val| val.to_string())
        }
        fn attribute(&self, key: &str) -> Option<String> {
            self.attrs.get(key).map(|val| val.to_string())
        }
    }

    #[test]
    fn port_check_no_filter() {
        // Without ports_hid, every HID device is accepted, wherever it is
        assert_eq!(
            checked_busnum_devnum(&FakeDev::hid("4"), &None),
            Some((1, 5))
        );
        assert_eq!(
            checked_busnum_devnum(&FakeDev::hid("2.3.1"), &None),
            Some((1, 5))
        );
        // even when its devpath can't be read
        let mut dev = FakeDev::hid("4");
        dev.attrs.remove("devpath");
        assert_eq!(checked_busnum_devnum(&dev, &None), Some((1, 5)));
    }

    #[test]
    fn port_check_allowed() {
        let ports = Some(vec![vec![1, 4], vec![1, 2, 3]]);
        assert_eq!(
            checked_busnum_devnum(&FakeDev::hid("4"), &ports),
            Some((1, 5))
        );
        // Behind a hub on an allowed path
        assert_eq!(
            checked_busnum_devnum(&FakeDev::hid("2.3"), &ports),
            Some((1, 5))
        );
    }

    #[test]
    fn port_check_denied() {
        let ports = Some(vec![vec![1, 4], vec![1, 2, 3]]);
        // Other port
        assert_eq!(checked_busnum_devnum(&FakeDev::hid("3"), &ports), None);
        // Behind a hub plugged on an allowed port: only exact paths match
        assert_eq!(checked_busnum_devnum(&FakeDev::hid("4.1"), &ports), None);
        // Prefix of an allowed path (the hub's own port)
        assert_eq!(checked_busnum_devnum(&FakeDev::hid("2"), &ports), None);
        // Same port on another bus
        let mut dev = FakeDev::hid("4");
        dev.props.insert("BUSNUM", "002");
        assert_eq!(checked_busnum_devnum(&dev, &ports), None);
        // Empty list: nothing is allowed
        assert_eq!(
            checked_busnum_devnum(&FakeDev::hid("4"), &Some(vec![])),
            None
        );
    }

    #[test]
    fn port_check_unreadable_devpath() {
        // With filtering on, a device whose port can't be read is refused
        let ports = Some(vec![vec![1, 4]]);
        let mut dev = FakeDev::hid("4");
        dev.attrs.remove("devpath");
        assert_eq!(checked_busnum_devnum(&dev, &ports), None);
        for devpath in ["", "4.x", "4.300", "4."] {
            assert_eq!(
                checked_busnum_devnum(&FakeDev::hid(devpath), &ports),
                None,
                "devpath {devpath:?}"
            );
        }
    }

    #[test]
    fn port_check_not_hid() {
        // Mass storage on an allowed port
        let ports = Some(vec![vec![1, 4]]);
        let mut dev = FakeDev::hid("4");
        dev.props.insert("ID_USB_INTERFACES", ":080650:");
        assert_eq!(checked_busnum_devnum(&dev, &ports), None);
        assert_eq!(checked_busnum_devnum(&dev, &None), None);
        // No interfaces property
        dev.props.remove("ID_USB_INTERFACES");
        assert_eq!(checked_busnum_devnum(&dev, &None), None);
    }

    #[test]
    fn port_check_bad_numbers() {
        for (key, val) in [
            ("BUSNUM", "256"),
            ("BUSNUM", "-1"),
            ("BUSNUM", ""),
            ("DEVNUM", "abc"),
            ("DEVNUM", "1000"),
        ] {
            let mut dev = FakeDev::hid("4");
            dev.props.insert(key, val);
            assert_eq!(checked_busnum_devnum(&dev, &None), None, "{key}={val}");
        }
        let mut dev = FakeDev::hid("4");
        dev.props.remove("DEVNUM");
        assert_eq!(checked_busnum_devnum(&dev, &None), None);
        assert_eq!(busnum_devnum(&dev), None);
    }

    /// Processes started by `update_sons` in a test, killed at the end even
    /// if the test fails.
    #[derive(Default)]
    struct TestSons(HashMap<(u8, u8), Child>);

    impl Drop for TestSons {
        fn drop(&mut self) {
            for child in self.0.values_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// Stand-in for hid-user: runs until killed.
    fn spawn_sleep(_: u8, _: u8) -> Result<Child, std::io::Error> {
        Command::new("sleep").arg("60").spawn()
    }

    /// Stand-in for hid-user: exits at once.
    fn spawn_true(_: u8, _: u8) -> Result<Child, std::io::Error> {
        Command::new("true").spawn()
    }

    fn spawn_fail(_: u8, _: u8) -> Result<Child, std::io::Error> {
        Err(std::io::Error::other("cannot spawn"))
    }

    /// Start one process per device, for devices 1 to `count` on bus 1.
    fn fill(sons: &mut TestSons, count: u8) {
        for devnum in 1..=count {
            update_sons(&mut sons.0, 1, devnum, spawn_sleep);
        }
    }

    #[test]
    fn limit_refuses_extra_device() {
        let mut sons = TestSons::default();
        fill(&mut sons, MAX_HID_USERS as u8);
        assert_eq!(sons.0.len(), MAX_HID_USERS);

        let mut spawned = false;
        update_sons(&mut sons.0, 1, 10, |b, d| {
            spawned = true;
            spawn_sleep(b, d)
        });
        assert!(!spawned, "a process was started past the limit");
        assert_eq!(sons.0.len(), MAX_HID_USERS);
        assert!(!sons.0.contains_key(&(1, 10)));

        // The running ones are left alone
        for child in sons.0.values_mut() {
            assert!(matches!(child.try_wait(), Ok(None)));
        }
    }

    #[test]
    fn limit_frees_slot_on_remove() {
        let mut sons = TestSons::default();
        fill(&mut sons, MAX_HID_USERS as u8);

        // Same as remove_entry
        let mut child = sons.0.remove(&(1, 1)).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();

        update_sons(&mut sons.0, 1, 10, spawn_sleep);
        assert_eq!(sons.0.len(), MAX_HID_USERS);
        assert!(sons.0.contains_key(&(1, 10)));
    }

    #[test]
    fn limit_ignores_exited_sons() {
        let mut sons = TestSons::default();
        fill(&mut sons, MAX_HID_USERS as u8 - 1);
        // A hid-user that exits on its own (device error, seccomp kill...)
        update_sons(&mut sons.0, 1, 9, spawn_true);
        assert_eq!(sons.0.len(), MAX_HID_USERS);
        sons.0.get_mut(&(1, 9)).unwrap().wait().unwrap();

        // Not reaped by wait_sons yet: update_sons must not count it
        update_sons(&mut sons.0, 1, 10, spawn_sleep);
        assert!(sons.0.contains_key(&(1, 10)));
        assert!(!sons.0.contains_key(&(1, 9)));
        assert_eq!(sons.0.len(), MAX_HID_USERS);
    }

    #[test]
    fn limit_allows_restart_of_running_device() {
        let mut sons = TestSons::default();
        fill(&mut sons, MAX_HID_USERS as u8);
        let old_pid = sons.0[&(1, 2)].id();

        // A change event for a device that has a process restarts it: its
        // own slot doesn't count against the limit
        update_sons(&mut sons.0, 1, 2, spawn_sleep);
        assert_eq!(sons.0.len(), MAX_HID_USERS);
        assert_ne!(sons.0[&(1, 2)].id(), old_pid);
    }

    #[test]
    fn limit_counts_all_buses() {
        let mut sons = TestSons::default();
        for busnum in 1..=MAX_HID_USERS as u8 {
            update_sons(&mut sons.0, busnum, 1, spawn_sleep);
        }
        update_sons(&mut sons.0, 9, 1, spawn_sleep);
        assert_eq!(sons.0.len(), MAX_HID_USERS);
        assert!(!sons.0.contains_key(&(9, 1)));
    }

    #[test]
    fn spawn_error_takes_no_slot() {
        let mut sons = TestSons::default();
        update_sons(&mut sons.0, 1, 1, spawn_fail);
        assert!(sons.0.is_empty());
        fill(&mut sons, MAX_HID_USERS as u8);
        assert_eq!(sons.0.len(), MAX_HID_USERS);
    }

    #[test]
    fn ports_hid_warnings() {
        assert!(ports_hid_warning(&None).unwrap().contains("every USB port"));
        assert!(
            ports_hid_warning(&Some(vec![]))
                .unwrap()
                .contains("refused")
        );
        assert_eq!(ports_hid_warning(&Some(vec![vec![3, 3]])), None);
    }
}
