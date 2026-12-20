//! `SessionMonitor`: logind's `Remote` flag for this session (xrdp, remote logins), with the
//! usual environment markers as a fallback. A session does not become remote later, so the
//! answer is read once.

use std::sync::OnceLock;

use zbus::blocking::Connection;

use crate::platform::SessionMonitor;

#[derive(Default)]
pub struct LinuxSessionMonitor {
    remote: OnceLock<bool>,
}

impl LinuxSessionMonitor {
    pub fn new() -> Self {
        Self::default()
    }
}

fn logind_remote() -> Option<bool> {
    let reply = Connection::system()
        .ok()?
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1/session/auto",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.Session", "Remote"),
        )
        .ok()?;
    bool::try_from(
        reply
            .body()
            .deserialize::<zbus::zvariant::OwnedValue>()
            .ok()?,
    )
    .ok()
}

impl SessionMonitor for LinuxSessionMonitor {
    fn is_remote_session(&self) -> bool {
        *self.remote.get_or_init(|| {
            logind_remote().unwrap_or(false)
                || std::env::var_os("XRDP_SESSION").is_some()
                || std::env::var_os("SSH_CONNECTION").is_some()
        })
    }
}
