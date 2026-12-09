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

/// GUID of the global EFI variables (`SecureBoot`, `SetupMode`, `KEK`...).
const GLOBAL_GUID: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// Id of a check in the translations: `health_<id>` (title), `health_<id>_ok`
/// and `health_<id>_nok` (details).
pub(crate) fn id(check: HealthCheck) -> &'static str {
    match check {
        HealthCheck::SecureBoot => "secure_boot",
        HealthCheck::SetupMode => "setup_mode",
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
