//! Parse usbsas toml configuration file. `conf_read()` and `conf_parse()` are
//! separated so that processes can read the file, enter `seccomp` and parse it
//! after.
//!
//! See `doc/configuration.md` for the description of each option. Unknown
//! sections and options are refused.

use serde::Deserialize;
use std::{fs, io};

/// Remote server, destination (`[[networks]]`) or source (`[source_network]`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    /// Short name displayed to the user
    pub description: String,
    /// Long description displayed to the user
    pub longdescr: String,
    pub url: String,
    /// Kerberos service name (e.g. `HTTP@your.domain`), if Kerberos
    /// authentication is used
    pub krb_service_name: Option<String>,
}

/// Command destination (`[command]`), executed on the transfer tar.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    /// Short name displayed to the user
    pub description: String,
    /// Long description displayed to the user
    pub longdescr: String,
    /// Path of the executable
    pub command_bin: String,
    /// Arguments, `%SOURCE_FILE%` is replaced by the path of the tar
    pub command_args: Vec<String>,
}

/// Local directory source (`[[src_local_dirs]]`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalDir {
    pub path: String,
    /// Short name displayed to the user
    pub description: String,
    /// Long description displayed to the user
    pub longdescr: String,
}

/// Command executed after a transfer (`[post_copy]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostCopy {
    pub description: String,
    /// Path of the executable
    pub command_bin: String,
    /// Arguments, `%SOURCE_FILE%` is replaced by the path of the output (tar or
    /// file system image)
    pub command_args: Vec<String>,
}

/// File name filter (`[[filters]]`). A file matching a filter is not
/// transferred. A filter matches if all of its set conditions match, they're
/// tested case insensitively on the base name of the file and of each of its
/// parent directories: the content of a filtered directory is filtered too.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    /// Name contains all these strings
    pub contain: Option<Vec<String>>,
    /// Name starts with this string
    pub start: Option<String>,
    /// Name ends with this string
    pub end: Option<String>,
    /// Name is exactly this string
    pub exact: Option<String>,
}

impl Filter {
    fn is_empty(&self) -> bool {
        self.contain.as_ref().is_none_or(Vec::is_empty)
            && self.start.is_none()
            && self.end.is_none()
            && self.exact.is_none()
    }
}

/// Question added by the administrator to the FAQ of the client (`[[faq]]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaqEntry {
    pub question: String,
    pub answer: String,
    /// Only displayed in this language (`en` or `fr`), in all of them if unset
    pub lang: Option<String>,
}

/// Security check of the station, displayed by the health indicator of the
/// client. Named in snake case in the configuration (`secure_boot`), and
/// `net/<interface>` for `Net`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String")]
pub enum HealthCheck {
    /// The station booted with Secure Boot enabled
    SecureBoot,
    /// Secure Boot isn't in setup mode (a platform key is enrolled)
    SetupMode,
    /// No Microsoft certificate in the Secure Boot databases (`db` and `KEK`)
    CustomKeys,
    /// The station booted a unified kernel image (systemd-stub)
    Uki,
    /// The kernel lockdown is enabled
    Lockdown,
    /// The kernel supports the landlock ABI the sandbox needs (version 4)
    Landlock,
    /// The kernel doesn't handle USB mass storage and HID devices itself
    /// (`usb_storage`, `uas`, HID drivers...)
    KernelModules,
    /// The kernel only configures the USB devices allowed by usbsas
    /// (`usbcore.authorized_default=0`, interfaces denied by default on every
    /// bus)
    UsbAuthorization,
    /// `usb_port_accesses.ports_hid` is set
    HidPorts,
    /// `usb_port_accesses.ports_src` and `usb_port_accesses.ports_dst` are set
    UsbPorts,
    /// The root file system is on an encrypted (dm-crypt) device
    DiskEncryption,
    /// `/tmp`, `/var/tmp` and `/dev/shm` are mounted `nodev,nosuid,noexec`
    TmpMounts,
    /// The root file system is mounted read only
    ReadonlyRoot,
    /// The recommended kernel hardening sysctls are set
    KernelSysctl,
    /// An IOMMU is enabled and Thunderbolt doesn't accept every device
    Dma,
    /// No Wi-Fi interface nor Bluetooth adapter
    Wireless,
    /// At least 20 % of the file system of `out_directory` is available
    FreeSpace,
    /// The network interface is up and has an IP address (`net/<interface>`),
    /// never done by default
    Net(String),
}

impl TryFrom<String> for HealthCheck {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        if let Some(interface) = name.strip_prefix("net/") {
            // a file name in /sys/class/net, at most IFNAMSIZ - 1 bytes
            if interface.is_empty()
                || interface.len() > 15
                || matches!(interface, "." | "..")
                || interface
                    .chars()
                    .any(|c| c == '/' || c == ':' || c.is_whitespace() || c.is_control())
            {
                return Err(format!("invalid network interface: `{interface}`"));
            }
            return Ok(HealthCheck::Net(interface.to_string()));
        }
        Ok(match name.as_str() {
            "secure_boot" => HealthCheck::SecureBoot,
            "setup_mode" => HealthCheck::SetupMode,
            "custom_keys" => HealthCheck::CustomKeys,
            "uki" => HealthCheck::Uki,
            "lockdown" => HealthCheck::Lockdown,
            "landlock" => HealthCheck::Landlock,
            "kernel_modules" => HealthCheck::KernelModules,
            "usb_authorization" => HealthCheck::UsbAuthorization,
            "hid_ports" => HealthCheck::HidPorts,
            "usb_ports" => HealthCheck::UsbPorts,
            "disk_encryption" => HealthCheck::DiskEncryption,
            "tmp_mounts" => HealthCheck::TmpMounts,
            "readonly_root" => HealthCheck::ReadonlyRoot,
            "kernel_sysctl" => HealthCheck::KernelSysctl,
            "dma" => HealthCheck::Dma,
            "wireless" => HealthCheck::Wireless,
            "free_space" => HealthCheck::FreeSpace,
            _ => return Err(format!("unknown health check `{name}`")),
        })
    }
}

impl HealthCheck {
    /// Every check without parameter, in their default order.
    pub const ALL: &[HealthCheck] = &[
        HealthCheck::SecureBoot,
        HealthCheck::SetupMode,
        HealthCheck::CustomKeys,
        HealthCheck::Uki,
        HealthCheck::Lockdown,
        HealthCheck::Landlock,
        HealthCheck::KernelModules,
        HealthCheck::UsbAuthorization,
        HealthCheck::HidPorts,
        HealthCheck::UsbPorts,
        HealthCheck::DiskEncryption,
        HealthCheck::TmpMounts,
        HealthCheck::ReadonlyRoot,
        HealthCheck::KernelSysctl,
        HealthCheck::Dma,
        HealthCheck::Wireless,
        HealthCheck::FreeSpace,
    ];

    /// Checks in `warning` by default: the others are in `danger`.
    pub const WARNING: &[HealthCheck] = &[
        HealthCheck::CustomKeys,
        HealthCheck::Uki,
        HealthCheck::UsbAuthorization,
        HealthCheck::HidPorts,
        HealthCheck::UsbPorts,
        HealthCheck::TmpMounts,
        HealthCheck::ReadonlyRoot,
        HealthCheck::KernelSysctl,
        HealthCheck::Dma,
        HealthCheck::Wireless,
        HealthCheck::FreeSpace,
    ];
}

/// Health indicator of the client (`[health]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Health {
    /// Checks whose failure makes the indicator red, in display order
    pub danger: Option<Vec<HealthCheck>>,
    /// Checks whose failure makes the indicator orange (unless a `danger`
    /// check fails too), displayed after the `danger` ones
    pub warning: Option<Vec<HealthCheck>>,
}

impl Health {
    /// Checks whose failure makes the indicator red.
    pub fn danger(&self) -> Vec<HealthCheck> {
        match (&self.danger, &self.warning) {
            (Some(danger), _) => danger.clone(),
            (None, Some(_)) => vec![],
            (None, None) => HealthCheck::ALL
                .iter()
                .filter(|check| !HealthCheck::WARNING.contains(check))
                .cloned()
                .collect(),
        }
    }

    /// Checks whose failure makes the indicator orange.
    pub fn warning(&self) -> Vec<HealthCheck> {
        match (&self.danger, &self.warning) {
            (_, Some(warning)) => warning.clone(),
            (Some(_), None) => vec![],
            (None, None) => HealthCheck::WARNING.to_vec(),
        }
    }
}

/// Remote analyzer (`[analyzer]`). Only files from USB sources are analyzed.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Analyzer {
    pub url: String,
    /// Kerberos service name, if Kerberos authentication is used
    pub krb_service_name: Option<String>,
    /// Analyze files transferred to a USB device
    pub analyze_usb: bool,
    /// Analyze files transferred to a network
    pub analyze_net: bool,
    /// Analyze files transferred to the command
    pub analyze_cmd: bool,
    /// Max time to wait for the analysis result
    #[serde(default = "default_analyzer_poll_timeout")]
    pub poll_timeout: u64,
}

/// Restrict devices to USB ports (`[usb_port_accesses]`). A port is a list of
/// numbers: the bus, then the port number at each level of hubs (e.g. `[3, 2,
/// 5]`: port 5 of the hub on port 2 of bus 3). If a list isn't set, every port
/// is allowed.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsbPortAccesses {
    /// Ports where source devices can be plugged
    pub ports_src: Option<Vec<Vec<u8>>>,
    /// Ports where destination devices can be plugged
    pub ports_dst: Option<Vec<Vec<u8>>>,
    /// Ports where HID devices can be plugged
    pub ports_hid: Option<Vec<Vec<u8>>>,
}

/// Transfer reports (`[report]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    /// Write the report on the destination
    pub write_dest: bool,
    /// Directory where the client saves reports
    pub write_local: Option<String>,
}

/// usbsas configuration.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Directory of the session's working files (`/tmp/usbsas` by default)
    #[serde(default = "default_out_dir")]
    pub out_directory: String,
    pub report: Option<Report>,
    /// Title displayed in the client menu ("USBSAS" by default)
    pub window_title: Option<String>,
    /// Command destination
    pub command: Option<Command>,
    /// Network destinations
    pub networks: Option<Vec<Network>>,
    /// Network source
    pub source_network: Option<Network>,
    /// Local directory sources
    pub src_local_dirs: Option<Vec<LocalDir>>,
    pub filters: Option<Vec<Filter>>,
    /// Maximum depth of the files of a transfer source
    #[serde(default = "default_max_depth")]
    pub max_depth: usize,
    /// Maximum number of entries (files and directories) of a selection once
    /// expanded
    #[serde(default = "default_max_entries")]
    pub max_entries: usize,
    /// Maximum number of disk images kept in `out_directory`, new disk images
    /// are refused once it's reached
    #[serde(default = "default_max_disk_images")]
    pub max_disk_images: usize,
    pub post_copy: Option<PostCopy>,
    pub analyzer: Option<Analyzer>,
    pub usb_port_accesses: Option<UsbPortAccesses>,
    /// Language of the client (`en` or `fr`)
    pub lang: Option<String>,
    /// Image displayed in the client menu
    pub menu_img: Option<String>,
    /// Questions added at the end of the FAQ of the client
    pub faq: Option<Vec<FaqEntry>>,
    /// Health indicator of the client
    pub health: Option<Health>,
    /// Keep the session's working files after the session (false by default)
    pub keep_tmp_files: Option<bool>,
    // filled by usbsas process
    /// Free space in `out_directory`, in bytes (set by usbsas at runtime, not
    /// read from the file)
    #[serde(skip)]
    pub available_space: Option<u64>,
    /// Number of disk images in `out_directory` (set by usbsas at runtime, not
    /// read from the file)
    #[serde(skip)]
    pub disk_images: Option<usize>,
    /// Id of the session (set by usbsas at runtime, not read from the file)
    #[serde(skip)]
    pub session_id: Option<String>,
}

fn default_out_dir() -> String {
    String::from("/tmp/usbsas")
}

fn default_max_depth() -> usize {
    20
}

fn default_max_entries() -> usize {
    100_000
}

fn default_max_disk_images() -> usize {
    3
}

fn default_analyzer_poll_timeout() -> u64 {
    1800
}

/// Read the configuration file.
pub fn conf_read(config_path: &str) -> io::Result<String> {
    log::debug!("read config file: {config_path}");
    fs::read_to_string(config_path)
}

/// Parse the content of a configuration file.
pub fn conf_parse(conf_str: &str) -> io::Result<Config> {
    let invalid = |err: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Couldn't parse config: {err}"),
        )
    };
    let config: Config = toml::from_str(conf_str).map_err(|err| invalid(err.to_string()))?;
    if config.filters.iter().flatten().any(Filter::is_empty) {
        return Err(invalid("filter without condition".into()));
    }
    if let Some(lang) = config
        .faq
        .iter()
        .flatten()
        .filter_map(|entry| entry.lang.as_deref())
        .find(|lang| !matches!(*lang, "en" | "fr" | "sl"))
    {
        return Err(invalid(format!("unsupported FAQ lang: {lang}")));
    }
    if let Some(health) = &config.health {
        let (danger, warning) = (health.danger(), health.warning());
        if danger.is_empty() && warning.is_empty() {
            return Err(invalid("health without check".into()));
        }
        for list in [&danger, &warning] {
            for (i, check) in list.iter().enumerate() {
                if list[..i].contains(check) {
                    return Err(invalid(format!("duplicate health check: {check:?}")));
                }
            }
        }
        if let Some(check) = warning.iter().find(|check| danger.contains(check)) {
            return Err(invalid(format!(
                "health check both danger and warning: {check:?}"
            )));
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests;
