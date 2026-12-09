//! Security checks of the station, summed up by the health indicator of the
//! footer and detailed in its popup. The indicator is only displayed if the
//! configuration has a `[health]` section, which lists the checks whose
//! failure is a danger (red) and those whose failure is only a warning
//! (orange). They're done once, when the client starts (before it is
//! sandboxed): their result can't change while it runs.

use std::{fs, io, path::Path};
use usbsas_config::{Config, HealthCheck};

/// Directory of the EFI variables, relative to the root directory.
const EFIVARS: &str = "sys/firmware/efi/efivars";
/// Kernel lockdown state, relative to the root directory.
const LOCKDOWN: &str = "sys/kernel/security/lockdown";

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
/// and `health_<id>_nok` (details).
pub(crate) fn id(check: HealthCheck) -> &'static str {
    match check {
        HealthCheck::SecureBoot => "secure_boot",
        HealthCheck::SetupMode => "setup_mode",
        HealthCheck::CustomKeys => "custom_keys",
        HealthCheck::Uki => "uki",
        HealthCheck::Lockdown => "lockdown",
        HealthCheck::HidPorts => "hid_ports",
        HealthCheck::UsbPorts => "usb_ports",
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
            .map(|(check, failure)| {
                let flag = |ok: bool| if ok { Ok(()) } else { Err(vec![]) };
                let outcome: Result<(), Vec<String>> = match check {
                    HealthCheck::SecureBoot => {
                        flag(efivar_flag(root, "SecureBoot", GLOBAL_GUID, 1))
                    }
                    HealthCheck::SetupMode => flag(efivar_flag(root, "SetupMode", GLOBAL_GUID, 0)),
                    HealthCheck::CustomKeys => flag(custom_keys(root)),
                    HealthCheck::Uki => flag(efivar(root, "StubInfo", SYSTEMD_GUID).is_ok()),
                    HealthCheck::Lockdown => flag(lockdown(root)),
                    HealthCheck::HidPorts => flag(hid_ports_restricted(config)),
                    HealthCheck::UsbPorts => usb_ports_restricted(config),
                };
                let (level, details) = match outcome {
                    Ok(()) => (Level::Ok, vec![]),
                    Err(details) => {
                        log::warn!("health check failed: {} {details:?}", id(check));
                        (failure, details)
                    }
                };
                Check {
                    check,
                    level,
                    details,
                }
            })
            .collect(),
    )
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
