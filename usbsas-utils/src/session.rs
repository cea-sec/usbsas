//! Session id of the current transfer session.
//!
//! The usbsas server picks the id (or keeps the one it was started with) and
//! its children receive it in their environment, see
//! `usbsas_process::UsbsasChildSpawner`.

use std::{env, sync::OnceLock};

/// Environment variable holding the session id.
pub const SESSION_ID_VAR: &str = "USBSAS_SESSION_ID";

static SESSION_ID: OnceLock<Option<String>> = OnceLock::new();

/// Session id of this process: `USBSAS_SESSION_ID` from the environment,
/// read once, or the one chosen by [`init_session_id`].
pub fn session_id() -> Option<&'static str> {
    SESSION_ID
        .get_or_init(|| env::var(SESSION_ID_VAR).ok())
        .as_deref()
}

/// Initialize the session id with `USBSAS_SESSION_ID` from the environment or,
/// if it isn't set, with `new()`.
///
/// Returns `None` if [`session_id`] was called before and found no id.
pub fn init_session_id(new: impl FnOnce() -> String) -> Option<&'static str> {
    SESSION_ID
        .get_or_init(|| Some(env::var(SESSION_ID_VAR).unwrap_or_else(|_| new())))
        .as_deref()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The only test of this module, as the id is global to the process.
    #[test]
    fn init_keeps_first_id() {
        let expected = env::var(SESSION_ID_VAR).unwrap_or_else(|_| "generated".into());
        assert_eq!(init_session_id(|| "generated".into()), Some(&*expected));
        assert_eq!(session_id(), Some(&*expected));
        // later calls don't change it
        assert_eq!(init_session_id(|| "other".into()), Some(&*expected));
    }
}
