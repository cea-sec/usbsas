//! Security checks of the station, summed up by the health indicator of the
//! footer and detailed in its popup. The indicator is only displayed if the
//! configuration has a `[health]` section, which lists the checks whose
//! failure is a danger (red) and those whose failure is only a warning
//! (orange). They're done when the client starts (before it is sandboxed).
//! The ones whose result can change while it runs (`free_space`,
//! `net/<interface>`) are done again when a session is reset, see `refresh`.

use std::{
    fs, io,
    net::IpAddr,
    path::{Path, PathBuf},
};
use usbsas_config::{Config, HealthCheck};

/// Directory of the EFI variables, relative to the root directory.
const EFIVARS: &str = "sys/firmware/efi/efivars";
/// Kernel lockdown state, relative to the root directory.
const LOCKDOWN: &str = "sys/kernel/security/lockdown";
/// Mounts seen by the client, relative to the root directory.
const MOUNTINFO: &str = "proc/self/mountinfo";
/// Loaded kernel modules, relative to the root directory.
const MODULES: &str = "proc/modules";
/// Kernel sysctls, relative to the root directory.
const SYSCTL_KERNEL: &str = "proc/sys/kernel";

/// Mount points that shouldn't allow devices, setuid and executables.
const TMP_DIRS: &[&str] = &["/tmp", "/var/tmp", "/dev/shm"];
/// Options expected on `TMP_DIRS`.
const TMP_OPTIONS: &[&str] = &["nodev", "nosuid", "noexec"];
/// Kernel hardening sysctls (`kernel.<name>`), their accepted values and
/// whether their absence is accepted: it is when the feature they restrict
/// isn't built in the kernel (BPF syscall, kexec, magic SysRq), not when the
/// restriction itself isn't (Yama).
const SYSCTLS: &[(&str, &[&str], bool)] = &[
    ("kptr_restrict", &["2"], false),
    ("dmesg_restrict", &["1"], false),
    ("unprivileged_bpf_disabled", &["1", "2"], true),
    ("yama/ptrace_scope", &["2", "3"], false),
    ("kexec_load_disabled", &["1"], true),
    ("sysrq", &["0"], true),
];

/// GUID of the global EFI variables (`SecureBoot`, `SetupMode`, `KEK`...).
const GLOBAL_GUID: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";
/// GUID of the `db` EFI variable (EFI_IMAGE_SECURITY_DATABASE_GUID).
const DB_GUID: &str = "d719b2cb-3d3a-4596-a3bc-dad00e67656f";
/// GUID of the variables set by systemd's boot loader and stub.
const SYSTEMD_GUID: &str = "4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";

/// Signature type of X.509 certificates (EFI_CERT_X509_GUID), as stored.
const CERT_X509: [u8; 16] = guid(
    0xa5c0_59a1,
    0x94e4,
    0x4aa7,
    *b"\x87\xb5\xab\x15\x5c\x2b\xf0\x72",
);
/// Owner of Microsoft's Secure Boot certificates, as stored.
const MICROSOFT_OWNER: [u8; 16] = guid(
    0x77fa_9abd,
    0x0359,
    0x4d32,
    *b"\xbd\x60\x28\xf4\xe7\x8f\x78\x4b",
);

/// A GUID as stored in EFI structures (first three fields little endian).
const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let (a, b, c) = (a.to_le_bytes(), b.to_le_bytes(), c.to_le_bytes());
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

/// Id of a check in the translations: `health_<id>` (title), `health_<id>_ok`
/// and `health_<id>_nok` (details). Every `net/<interface>` check is `net`.
pub(crate) fn id(check: &HealthCheck) -> &'static str {
    match check {
        HealthCheck::SecureBoot => "secure_boot",
        HealthCheck::SetupMode => "setup_mode",
        HealthCheck::CustomKeys => "custom_keys",
        HealthCheck::Uki => "uki",
        HealthCheck::Lockdown => "lockdown",
        HealthCheck::Landlock => "landlock",
        HealthCheck::KernelModules => "kernel_modules",
        HealthCheck::UsbAuthorization => "usb_authorization",
        HealthCheck::HidPorts => "hid_ports",
        HealthCheck::UsbPorts => "usb_ports",
        HealthCheck::DiskEncryption => "disk_encryption",
        HealthCheck::TmpMounts => "tmp_mounts",
        HealthCheck::ReadonlyRoot => "readonly_root",
        HealthCheck::KernelSysctl => "kernel_sysctl",
        HealthCheck::Dma => "dma",
        HealthCheck::Wireless => "wireless",
        HealthCheck::FreeSpace => "free_space",
        HealthCheck::Net(_) => "net",
    }
}

/// Health of the station, or result of a check, from the best to the worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    /// Green
    Ok,
    /// Orange: a `warning` check failed
    Warning,
    /// Red: a `danger` check failed
    Danger,
}

/// Result of a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub check: HealthCheck,
    pub level: Level,
    /// Level if it fails, `Danger` or `Warning` depending on its list
    pub failure: Level,
    /// What failed, when the check covers several things (mount points,
    /// sysctls...). Technical, not translated.
    pub details: Vec<String>,
}

/// Overall health of the station: the level of its worst check.
pub(crate) fn overall(checks: &[Check]) -> Level {
    checks
        .iter()
        .map(|check| check.level)
        .max()
        .unwrap_or(Level::Ok)
}

/// Run the checks of the configuration, reading the system files under
/// `root` (`/` except in tests). `None` if the health indicator isn't enabled.
pub(crate) fn checks(config: &Config, root: &Path) -> Option<Vec<Check>> {
    checks_with(
        config,
        root,
        &Probes {
            addresses: &interface_addresses,
            space: &file_system_space,
            landlock: &landlock_supported,
        },
    )
}

/// What the checks get from system calls rather than files, replaced in tests.
pub(crate) struct Probes<'a> {
    /// IP addresses of a network interface
    pub addresses: &'a dyn Fn(&str) -> Vec<IpAddr>,
    /// Space of the file system of a path
    pub space: &'a dyn Fn(&Path) -> io::Result<Space>,
    /// Whether the kernel supports every landlock rule of the sandbox, the
    /// unsupported ones otherwise
    pub landlock: &'a dyn Fn() -> Result<(), String>,
}

/// Space of a file system, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Space {
    /// Available to unprivileged users
    pub available: u64,
    pub total: u64,
}

/// Space of the file system of `path`.
fn file_system_space(path: &Path) -> io::Result<Space> {
    let stats = nix::sys::statvfs::statvfs(path)?;
    Ok(Space {
        available: stats
            .fragment_size()
            .saturating_mul(stats.blocks_available()),
        total: stats.fragment_size().saturating_mul(stats.blocks()),
    })
}

/// Whether the kernel supports every landlock rule of the sandbox of usbsas,
/// see `usbsas_sandbox::landlock_supported`.
fn landlock_supported() -> Result<(), String> {
    usbsas_sandbox::landlock_supported().map_err(|err| err.to_string())
}

/// IP addresses of the network interface `interface`, empty if it doesn't
/// exist.
fn interface_addresses(interface: &str) -> Vec<IpAddr> {
    let networks = match sysinfo::Networks::new_with_refreshed_list() {
        Ok(networks) => networks,
        Err(err) => {
            log::warn!("can't list network interfaces: {err}");
            return vec![];
        }
    };
    networks
        .iter()
        .filter(|(name, _)| name.as_os_str() == interface)
        .flat_map(|(_, data)| data.ip_networks().iter().map(|net| net.addr))
        .collect()
}

/// `checks`, with the system calls done by `probes`.
pub(crate) fn checks_with(config: &Config, root: &Path, probes: &Probes) -> Option<Vec<Check>> {
    let health = config.health.as_ref()?;
    let danger = health
        .danger()
        .into_iter()
        .map(|check| (check, Level::Danger));
    let warning = health
        .warning()
        .into_iter()
        .map(|check| (check, Level::Warning));
    Some(
        danger
            .chain(warning)
            .map(|(check, failure)| run(check, failure, config, root, probes))
            .collect(),
    )
}

/// Whether the result of `check` can change while the client runs: it's done
/// again by `refresh`.
pub(crate) fn changes(check: &HealthCheck) -> bool {
    matches!(check, HealthCheck::FreeSpace | HealthCheck::Net(_))
}

/// Do again the checks of `checks` whose result can change (see `changes`).
pub(crate) fn refresh(checks: &mut [Check], config: &Config, root: &Path) {
    refresh_with(
        checks,
        config,
        root,
        &Probes {
            addresses: &interface_addresses,
            space: &file_system_space,
            landlock: &landlock_supported,
        },
    );
}

/// `refresh`, with the system calls done by `probes`.
pub(crate) fn refresh_with(checks: &mut [Check], config: &Config, root: &Path, probes: &Probes) {
    for check in checks.iter_mut().filter(|check| changes(&check.check)) {
        *check = run(check.check.clone(), check.failure, config, root, probes);
    }
}

/// Paths the checks read after the client is sandboxed (see `refresh`),
/// besides the ones it already reads: the directories of the network
/// interfaces checked, `/sys/class/net/<interface>` being a link to them.
pub(crate) fn sandbox_paths(config: &Config) -> Vec<PathBuf> {
    let Some(health) = &config.health else {
        return vec![];
    };
    health
        .danger()
        .iter()
        .chain(&health.warning())
        .filter_map(|check| match check {
            HealthCheck::Net(interface) => {
                fs::canonicalize(Path::new("/sys/class/net").join(interface)).ok()
            }
            _ => None,
        })
        .collect()
}

/// Do `check`, whose level is `failure` if it fails.
fn run(check: HealthCheck, failure: Level, config: &Config, root: &Path, probes: &Probes) -> Check {
    let flag = |ok: bool| if ok { Ok(()) } else { Err(vec![]) };
    let problems = |problems: Vec<String>| {
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    };
    let outcome: Result<(), Vec<String>> = match &check {
        HealthCheck::SecureBoot => flag(efivar_flag(root, "SecureBoot", GLOBAL_GUID, 1)),
        HealthCheck::SetupMode => flag(efivar_flag(root, "SetupMode", GLOBAL_GUID, 0)),
        HealthCheck::CustomKeys => flag(custom_keys(root)),
        HealthCheck::Uki => flag(efivar(root, "StubInfo", SYSTEMD_GUID).is_ok()),
        HealthCheck::Lockdown => flag(lockdown(root)),
        HealthCheck::Landlock => {
            (probes.landlock)().map_err(|err| vec![format!("landlock not fully supported: {err}")])
        }
        HealthCheck::KernelModules => problems(kernel_modules(root)),
        HealthCheck::UsbAuthorization => problems(usb_authorization(root)),
        HealthCheck::HidPorts => flag(hid_ports_restricted(config)),
        HealthCheck::UsbPorts => usb_ports_restricted(config),
        HealthCheck::DiskEncryption => disk_encryption(root),
        HealthCheck::TmpMounts => problems(tmp_mounts(root)),
        HealthCheck::ReadonlyRoot => readonly_root(root),
        HealthCheck::KernelSysctl => problems(kernel_sysctl(root)),
        HealthCheck::Dma => problems(dma(root)),
        HealthCheck::Wireless => problems(wireless(root)),
        HealthCheck::FreeSpace => free_space(
            &root.join(config.out_directory.trim_start_matches('/')),
            probes.space,
        ),
        HealthCheck::Net(interface) => {
            problems(net(root, interface, &(probes.addresses)(interface)))
        }
    };
    let (level, details) = match outcome {
        Ok(()) => (Level::Ok, vec![]),
        Err(details) => {
            log::warn!("health check failed: {check:?} {details:?}");
            (failure, details)
        }
    };
    Check {
        check,
        level,
        failure,
        details,
    }
}

/// Value of an EFI variable, without its attributes. Fails without EFI
/// (legacy BIOS boot) or if the variable isn't set.
fn efivar(root: &Path, name: &str, guid: &str) -> io::Result<Vec<u8>> {
    let mut data = fs::read(root.join(EFIVARS).join(format!("{name}-{guid}")))?;
    if data.len() < 4 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // the first 4 bytes are the attributes
    Ok(data.split_off(4))
}

/// Whether the one byte EFI variable `name` has the value `expected`.
fn efivar_flag(root: &Path, name: &str, guid: &str, expected: u8) -> bool {
    match efivar(root, name, guid) {
        Ok(value) => value == [expected],
        Err(err) => {
            log::warn!("can't read EFI variable {name}: {err}");
            false
        }
    }
}

/// Whether the Secure Boot databases allowed to sign boot loaders (`db`) and
/// to update `db` (`KEK`) don't contain any Microsoft certificate, i.e. the
/// administrator enrolled their own keys and removed the default ones.
fn custom_keys(root: &Path) -> bool {
    [("db", DB_GUID), ("KEK", GLOBAL_GUID)]
        .iter()
        .all(|(name, guid)| match efivar(root, name, guid) {
            Ok(data) => match x509_certs(&data) {
                Some(certs) => !certs.iter().any(|(owner, cert)| {
                    *owner == MICROSOFT_OWNER
                        || cert
                            .windows(b"Microsoft Corporation".len())
                            .any(|w| w == b"Microsoft Corporation")
                }),
                None => {
                    log::warn!("invalid EFI signature lists in {name}");
                    false
                }
            },
            Err(err) => {
                log::warn!("can't read EFI variable {name}: {err}");
                false
            }
        })
}

/// Owners and X.509 certificates of EFI signature lists (`db`, `KEK`...).
/// `None` if the lists are malformed.
fn x509_certs(mut data: &[u8]) -> Option<Vec<([u8; 16], &[u8])>> {
    let u32_at = |data: &[u8], offset: usize| -> Option<usize> {
        let bytes = data.get(offset..offset + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?) as usize)
    };
    let mut certs = Vec::new();
    // EFI_SIGNATURE_LIST: type (16), list size (4), header size (4),
    // signature size (4), header, signatures
    while !data.is_empty() {
        let sig_type = data.get(..16)?;
        let list_size = u32_at(data, 16)?;
        let header_size = u32_at(data, 20)?;
        let sig_size = u32_at(data, 24)?;
        let list = data.get(..list_size)?;
        let mut sigs = list.get(28usize.checked_add(header_size)?..)?;
        // EFI_SIGNATURE_DATA: owner (16), data
        if sig_size <= 16 || sigs.len() % sig_size != 0 {
            return None;
        }
        if sig_type == CERT_X509 {
            while !sigs.is_empty() {
                let (sig, rest) = sigs.split_at(sig_size);
                certs.push((sig[..16].try_into().ok()?, &sig[16..]));
                sigs = rest;
            }
        }
        data = &data[list_size..];
    }
    Some(certs)
}

/// Whether the kernel lockdown is enabled. The file lists the modes, the
/// current one between brackets: `none [integrity] confidentiality`.
fn lockdown(root: &Path) -> bool {
    match fs::read_to_string(root.join(LOCKDOWN)) {
        Ok(modes) => modes
            .split_whitespace()
            .any(|mode| matches!(mode, "[integrity]" | "[confidentiality]")),
        Err(err) => {
            log::warn!("can't read kernel lockdown state: {err}");
            false
        }
    }
}

/// Whether HID devices (mice, touch screens) are only accepted on some USB
/// ports. An empty `ports_hid` rejects every HID device: it is restricted too.
fn hid_ports_restricted(config: &Config) -> bool {
    config
        .usb_port_accesses
        .as_ref()
        .is_some_and(|ports| ports.ports_hid.is_some())
}

/// Whether sources and destinations are only accepted on some USB ports, the
/// unset lists (`ports_src`, `ports_dst`) otherwise.
fn usb_ports_restricted(config: &Config) -> Result<(), Vec<String>> {
    let ports = config.usb_port_accesses.as_ref();
    let missing: Vec<String> = [
        (
            "ports_src",
            ports.and_then(|ports| ports.ports_src.as_ref()),
        ),
        (
            "ports_dst",
            ports.and_then(|ports| ports.ports_dst.as_ref()),
        ),
    ]
    .into_iter()
    .filter(|(_, list)| list.is_none())
    .map(|(name, _)| format!("usb_port_accesses.{name}"))
    .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing)
    }
}

/// A mount of `/proc/self/mountinfo`.
#[derive(Debug)]
struct Mount {
    point: String,
    /// Options of the mount itself (not of the file system)
    options: Vec<String>,
    source: String,
    /// Options of the file system (its superblock), shared by all its mounts
    super_options: Vec<String>,
}

/// Mounts seen by the client, in mount order. Empty if they can't be read.
fn mounts(root: &Path) -> Vec<Mount> {
    // spaces... are escaped as octal (\040)
    let unescape = |field: &str| {
        let mut out = Vec::new();
        let bytes = field.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes.get(i..i + 4) {
                Some([b'\\', a, b, c]) if [a, b, c].iter().all(|d| (b'0'..=b'7').contains(d)) => {
                    out.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                    i += 4;
                }
                _ => {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let mountinfo = match fs::read_to_string(root.join(MOUNTINFO)) {
        Ok(mountinfo) => mountinfo,
        Err(err) => {
            log::warn!("can't read mounts: {err}");
            return Vec::new();
        }
    };
    // id parent major:minor root point options [optional fields...] - type source super_options
    mountinfo
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(' ').collect();
            let sep = fields.iter().position(|field| *field == "-")?;
            Some(Mount {
                point: unescape(fields.get(4)?),
                options: fields.get(5)?.split(',').map(String::from).collect(),
                source: unescape(fields.get(sep + 2)?),
                super_options: fields.get(sep + 3)?.split(',').map(String::from).collect(),
            })
        })
        .collect()
}

/// Mount containing `path`: the deepest mount point, the last mounted if
/// several are mounted on it.
fn mount_of<'a>(mounts: &'a [Mount], path: &str) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|mount| {
            mount.point == "/"
                || path == mount.point
                || path.starts_with(&format!("{}/", mount.point))
        })
        .max_by_key(|mount| mount.point.len())
        .and_then(|deepest| mounts.iter().rfind(|mount| mount.point == deepest.point))
}

/// Whether the root file system is on a dm-crypt device, possibly under other
/// device mapper devices (LVM on LUKS...).
fn disk_encryption(root: &Path) -> Result<(), Vec<String>> {
    let mounts = mounts(root);
    let Some(mount) = mount_of(&mounts, "/") else {
        return Err(vec!["/ not found in the mounts".into()]);
    };
    let device = mount
        .source
        .strip_prefix('/')
        .filter(|_| mount.source.starts_with("/dev/"))
        .and_then(|source| fs::canonicalize(root.join(source)).ok())
        .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()));
    match device {
        Some(device) if dm_crypt(root, &device, 0) => Ok(()),
        _ => Err(vec![format!("/ on {}", mount.source)]),
    }
}

/// Whether the block device `name` is a dm-crypt device or is built on one.
fn dm_crypt(root: &Path, name: &str, depth: usize) -> bool {
    let dir: PathBuf = root.join("sys/class/block").join(name);
    if fs::read_to_string(dir.join("dm/uuid")).is_ok_and(|uuid| uuid.starts_with("CRYPT-")) {
        return true;
    }
    depth < 8
        && dir_entries(&dir.join("slaves"))
            .iter()
            .any(|slave| dm_crypt(root, slave, depth + 1))
}

/// Names of the entries of a directory, sorted, none if it can't be read.
fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Mount options missing on the temporary directories.
fn tmp_mounts(root: &Path) -> Vec<String> {
    let mounts = mounts(root);
    TMP_DIRS
        .iter()
        .filter_map(|dir| {
            let Some(mount) = mount_of(&mounts, dir) else {
                return Some(format!("{dir}: not found in the mounts"));
            };
            let missing: Vec<&str> = TMP_OPTIONS
                .iter()
                .copied()
                .filter(|option| !mount.options.iter().any(|o| o == option))
                .collect();
            if missing.is_empty() {
                return None;
            }
            let on = if mount.point == *dir {
                String::new()
            } else {
                format!(" (on {})", mount.point)
            };
            Some(format!("{dir}{on}: {} missing", missing.join(", ")))
        })
        .collect()
}

/// Whether the root file system is mounted read only. The file system itself
/// must be: the client runs with ProtectSystem=strict, so its own view of `/`
/// is a read only bind mount even when the file system is writable.
fn readonly_root(root: &Path) -> Result<(), Vec<String>> {
    let mounts = mounts(root);
    match mount_of(&mounts, "/") {
        Some(mount) if mount.super_options.iter().any(|option| option == "ro") => Ok(()),
        Some(_) => Err(vec![]),
        None => Err(vec!["/ not found in the mounts".into()]),
    }
}

/// Kernel hardening sysctls not set to an accepted value.
fn kernel_sysctl(root: &Path) -> Vec<String> {
    SYSCTLS
        .iter()
        .filter_map(|(name, accepted, absence_accepted)| {
            let sysctl = format!("kernel.{}", name.replace('/', "."));
            match fs::read_to_string(root.join(SYSCTL_KERNEL).join(name)) {
                Ok(value) if accepted.contains(&value.trim()) => None,
                Err(err) if *absence_accepted && err.kind() == io::ErrorKind::NotFound => None,
                Ok(value) => Some(format!(
                    "{sysctl} = {} ({} expected)",
                    value.trim(),
                    accepted.join(" or ")
                )),
                Err(_) => Some(format!("{sysctl} can't be read")),
            }
        })
        .collect()
}

/// Missing protections against DMA attacks: an IOMMU must be enabled and
/// Thunderbolt mustn't accept devices without authorization.
fn dma(root: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    if dir_entries(&root.join("sys/class/iommu")).is_empty() {
        problems.push("no IOMMU enabled".into());
    }
    let thunderbolt = root.join("sys/bus/thunderbolt/devices");
    for domain in dir_entries(&thunderbolt) {
        if domain.starts_with("domain")
            && fs::read_to_string(thunderbolt.join(&domain).join("security"))
                .is_ok_and(|level| level.trim() == "none")
        {
            problems.push(format!("Thunderbolt {domain}: security level none"));
        }
    }
    problems
}

/// Wi-Fi interfaces and Bluetooth adapters of the station.
fn wireless(root: &Path) -> Vec<String> {
    let net = root.join("sys/class/net");
    dir_entries(&net)
        .into_iter()
        .filter(|iface| {
            net.join(iface).join("wireless").exists() || net.join(iface).join("phy80211").exists()
        })
        .map(|iface| format!("Wi-Fi interface {iface}"))
        .chain(
            dir_entries(&root.join("sys/class/bluetooth"))
                .into_iter()
                .map(|adapter| format!("Bluetooth adapter {adapter}")),
        )
        .collect()
}

/// Kernel modules handling the devices usbsas handles itself: USB mass storage
/// (blocked by `usbsas-server`), HID, mice and keyboards (blocked by
/// `usbsas-hid`), with what they register in `/sys` if anything: their driver,
/// their bus (`hid`) or their device (`mousedev`), which also exists when
/// they're built in the kernel.
const DEVICE_MODULES: &[(&str, Option<&str>)] = &[
    ("usb_storage", Some("bus/usb/drivers/usb-storage")),
    ("uas", Some("bus/usb/drivers/uas")),
    ("hid", Some("bus/hid")),
    ("usbhid", Some("bus/usb/drivers/usbhid")),
    ("hid_generic", Some("bus/hid/drivers/hid-generic")),
    ("hid_multitouch", Some("bus/hid/drivers/hid-multitouch")),
    ("usbmouse", Some("bus/usb/drivers/usbmouse")),
    ("mousedev", Some("class/input/mice")),
    ("psmouse", Some("bus/serio/drivers/psmouse")),
    ("atkbd", Some("bus/serio/drivers/atkbd")),
    ("i8042", Some("bus/platform/drivers/i8042")),
];

/// Modules of `DEVICE_MODULES` loaded or built in the running kernel.
fn kernel_modules(root: &Path) -> Vec<String> {
    let loaded = match fs::read_to_string(root.join(MODULES)) {
        Ok(modules) => modules,
        Err(err) => return vec![format!("/{MODULES} can't be read: {err}")],
    };
    let loaded: Vec<&str> = loaded
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    DEVICE_MODULES
        .iter()
        .filter_map(|(module, sys)| {
            if loaded.contains(module) {
                Some(format!("{module} loaded"))
            } else if let Some(sys) = sys
                && root.join("sys").join(sys).exists()
            {
                Some(format!("{module} built in the kernel"))
            } else {
                None
            }
        })
        .collect()
}

/// Default authorization of new USB devices, relative to the root directory.
const USB_AUTHORIZED_DEFAULT: &str = "sys/module/usbcore/parameters/authorized_default";
/// USB devices, root hubs (`usb<bus>`) included, relative to the root
/// directory.
const USB_DEVICES: &str = "sys/bus/usb/devices";

/// Why the kernel could configure USB devices that usbsas doesn't allow: new
/// devices must stay unauthorized (`usbcore.authorized_default=0`) until
/// `usbsas-usb-authorize` authorizes them, and their interfaces too
/// (`interface_authorized_default` of every root hub, set by the same script).
fn usb_authorization(root: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    match fs::read_to_string(root.join(USB_AUTHORIZED_DEFAULT)) {
        Ok(value) if value.trim() == "0" => (),
        Ok(value) => problems.push(format!(
            "usbcore.authorized_default = {} (0 expected)",
            value.trim()
        )),
        Err(_) => problems.push("usbcore.authorized_default can't be read".into()),
    }
    let devices = root.join(USB_DEVICES);
    for hub in dir_entries(&devices) {
        if hub
            .strip_prefix("usb")
            .is_none_or(|bus| bus.is_empty() || !bus.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        match fs::read_to_string(devices.join(&hub).join("interface_authorized_default")) {
            Ok(value) if value.trim() == "0" => (),
            Ok(value) => problems.push(format!(
                "{hub}: interface_authorized_default = {} (0 expected)",
                value.trim()
            )),
            Err(_) => problems.push(format!("{hub}: interface_authorized_default can't be read")),
        }
    }
    problems
}

/// Minimum available space in `out_directory`, in percent of its file system.
pub(crate) const FREE_SPACE_PERCENT: u64 = 20;

/// Whether at least `FREE_SPACE_PERCENT` % of the file system of `dir` (the
/// working directory of usbsas) is available, its space being given by
/// `space`.
fn free_space(dir: &Path, space: &dyn Fn(&Path) -> io::Result<Space>) -> Result<(), Vec<String>> {
    let Space { available, total } = match space(dir) {
        Ok(space) => space,
        Err(err) => return Err(vec![format!("{}: {err}", dir.display())]),
    };
    // u128: no overflow
    if u128::from(available) * 100 >= u128::from(total) * u128::from(FREE_SPACE_PERCENT) {
        return Ok(());
    }
    Err(vec![format!(
        "{}: {} available out of {} ({}%, {FREE_SPACE_PERCENT}% expected)",
        dir.display(),
        bytesize::ByteSize(available),
        bytesize::ByteSize(total),
        u128::from(available) * 100 / u128::from(total.max(1)),
    )])
}

/// Problems of the network interface `interface`, whose IP addresses are
/// `addresses`: it must be up and have an address, link-local ones aside.
fn net(root: &Path, interface: &str, addresses: &[IpAddr]) -> Vec<String> {
    let dir = root.join("sys/class/net").join(interface);
    if !dir.exists() {
        return vec![format!("{interface} not found")];
    }
    let read = |file: &str| {
        fs::read_to_string(dir.join(file))
            .map(|value| value.trim().to_string())
            .unwrap_or_default()
    };
    let mut problems = Vec::new();
    // Interfaces without link state (some virtual ones) report "unknown":
    // they are up if IFF_UP is set
    let operstate = read("operstate");
    let up = match operstate.as_str() {
        "up" => true,
        "unknown" => u32::from_str_radix(read("flags").trim_start_matches("0x"), 16)
            .is_ok_and(|flags| flags & libc::IFF_UP as u32 != 0),
        _ => false,
    };
    if !up {
        problems.push(format!("{interface} is down (operstate: {operstate})"));
    }
    let link_local = |addr: &IpAddr| match addr {
        IpAddr::V4(addr) => addr.is_link_local(),
        IpAddr::V6(addr) => addr.is_unicast_link_local(),
    };
    if addresses.iter().all(link_local) {
        problems.push(format!("{interface} has no IP address"));
    }
    problems
}
