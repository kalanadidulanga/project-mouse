//! `PowerGuard` over D-Bus, for X11 and Wayland alike (docs/CROSS-PLATFORM.md §4).
//!
//! - **System sleep:** a logind `sleep` inhibitor. logind holds it while we keep its file
//!   descriptor open; dropping the descriptor (or the process dying) releases it.
//! - **Desktop idle actions:** `org.gnome.SessionManager.Inhibit`, which GNOME, Cinnamon and MATE
//!   all implement. Flag 4 stops the desktop suspending on idle; flag 8 (only when the display
//!   must stay on) stops it blanking and locking the screen.
//! - **Display:** `org.freedesktop.ScreenSaver.Inhibit` as well, for KDE, XFCE and others.
//!
//! The session-bus inhibitors last as long as the connection that made them, so the connection
//! is held until `clear`. If the process dies, the bus drops them too: nothing outlives us.

use std::os::fd::OwnedFd;
use std::sync::Mutex;

use zbus::blocking::Connection;

use crate::platform::{PlatformError, PowerGuard, Result};

const APP: &str = "project-mouse";
const GSM_INHIBIT_SUSPEND: u32 = 4;
const GSM_INHIBIT_IDLE: u32 = 8;

#[derive(Default)]
struct Held {
    sleep_fd: Option<OwnedFd>,
    session: Option<Connection>,
    gsm_cookie: Option<u32>,
    screensaver_cookie: Option<u32>,
}

#[derive(Default)]
pub struct LinuxPowerGuard {
    held: Mutex<Held>,
}

impl LinuxPowerGuard {
    pub fn new() -> Self {
        Self::default()
    }
}

fn logind_sleep(reason: &str) -> zbus::Result<OwnedFd> {
    let conn = Connection::system()?;
    let reply = conn.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        "Inhibit",
        &("sleep", APP, reason, "block"),
    )?;
    let fd: zbus::zvariant::OwnedFd = reply.body().deserialize()?;
    Ok(fd.into())
}

fn gsm_inhibit(conn: &Connection, reason: &str, flags: u32) -> zbus::Result<u32> {
    conn.call_method(
        Some("org.gnome.SessionManager"),
        "/org/gnome/SessionManager",
        Some("org.gnome.SessionManager"),
        "Inhibit",
        &(APP, 0u32, reason, flags),
    )?
    .body()
    .deserialize()
}

fn screensaver_inhibit(conn: &Connection, reason: &str) -> zbus::Result<u32> {
    conn.call_method(
        Some("org.freedesktop.ScreenSaver"),
        "/org/freedesktop/ScreenSaver",
        Some("org.freedesktop.ScreenSaver"),
        "Inhibit",
        &(APP, reason),
    )?
    .body()
    .deserialize()
}

fn release(h: &mut Held) {
    h.sleep_fd = None; // closing the descriptor releases the logind inhibitor
    if let Some(conn) = h.session.take() {
        if let Some(c) = h.gsm_cookie.take() {
            let _ = conn.call_method(
                Some("org.gnome.SessionManager"),
                "/org/gnome/SessionManager",
                Some("org.gnome.SessionManager"),
                "Uninhibit",
                &(c,),
            );
        }
        if let Some(c) = h.screensaver_cookie.take() {
            let _ = conn.call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "UnInhibit",
                &(c,),
            );
        }
        // Dropping the connection releases anything the calls above missed.
    }
    h.gsm_cookie = None;
    h.screensaver_cookie = None;
}

impl PowerGuard for LinuxPowerGuard {
    fn set(&self, display: bool, reason: &str) -> Result<()> {
        let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
        release(&mut h);
        let mut errors = Vec::new();

        match logind_sleep(reason) {
            Ok(fd) => h.sleep_fd = Some(fd),
            Err(e) => errors.push(format!("logind: {e}")),
        }
        match Connection::session() {
            Ok(conn) => {
                let flags = GSM_INHIBIT_SUSPEND | if display { GSM_INHIBIT_IDLE } else { 0 };
                match gsm_inhibit(&conn, reason, flags) {
                    Ok(c) => h.gsm_cookie = Some(c),
                    Err(e) => errors.push(format!("session manager: {e}")),
                }
                if display {
                    match screensaver_inhibit(&conn, reason) {
                        Ok(c) => h.screensaver_cookie = Some(c),
                        Err(e) => errors.push(format!("screensaver: {e}")),
                    }
                }
                h.session = Some(conn);
            }
            Err(e) => errors.push(format!("session bus: {e}")),
        }

        let system_held = h.sleep_fd.is_some() || h.gsm_cookie.is_some();
        let display_held = h.screensaver_cookie.is_some() || h.gsm_cookie.is_some();
        if !errors.is_empty() {
            // Desktops implement different subsets; one missing interface is normal.
            tracing::debug!("power inhibit: {}", errors.join("; "));
        }
        if system_held && (!display || display_held) {
            Ok(())
        } else {
            Err(PlatformError(format!(
                "could not inhibit sleep: {}",
                errors.join("; ")
            )))
        }
    }

    fn clear(&self) -> Result<()> {
        let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
        release(&mut h);
        Ok(())
    }
}
