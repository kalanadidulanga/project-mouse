//! `ForegroundMonitor`: the active window's process (EWMH `_NET_ACTIVE_WINDOW` → `_NET_WM_PID`),
//! and a notification state built from what Linux can tell us: the screen is locked or the
//! screensaver is up (`NotPresent`), or the active window is full screen (`Busy`).

use std::sync::{Mutex, OnceLock};

use x11rb::protocol::xproto::{Atom, AtomEnum};
use zbus::blocking::Connection;

use super::process::{process_name, stored_form};
use super::x;
use crate::core::rule::NotifState;
use crate::platform::ForegroundMonitor;

/// Screensavers that answer `GetActive`, tried in order; the first that answers is kept.
const SCREENSAVERS: [(&str, &str); 4] = [
    ("org.cinnamon.ScreenSaver", "/org/cinnamon/ScreenSaver"),
    ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver"),
    ("org.mate.ScreenSaver", "/org/mate/ScreenSaver"),
    (
        "org.freedesktop.ScreenSaver",
        "/org/freedesktop/ScreenSaver",
    ),
];

struct Atoms {
    active_window: Atom,
    wm_pid: Atom,
    wm_state: Atom,
    fullscreen: Atom,
}

fn atoms() -> Option<&'static Atoms> {
    static ATOMS: OnceLock<Option<Atoms>> = OnceLock::new();
    ATOMS
        .get_or_init(|| {
            let x = x::get()?;
            Some(Atoms {
                active_window: x::atom(x, "_NET_ACTIVE_WINDOW")?,
                wm_pid: x::atom(x, "_NET_WM_PID")?,
                wm_state: x::atom(x, "_NET_WM_STATE")?,
                fullscreen: x::atom(x, "_NET_WM_STATE_FULLSCREEN")?,
            })
        })
        .as_ref()
}

#[derive(Default)]
struct Bus {
    session: Option<Connection>,
    system: Option<Connection>,
    /// Index into `SCREENSAVERS` of the one that answered.
    screensaver: Option<usize>,
}

#[derive(Default)]
pub struct LinuxForegroundMonitor {
    bus: Mutex<Bus>,
}

impl LinuxForegroundMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    fn active_window(&self) -> Option<u32> {
        let (x, a) = (x::get()?, atoms()?);
        let w = *x::prop32(x, x.root, a.active_window, AtomEnum::WINDOW, 1).first()?;
        (w != 0).then_some(w)
    }

    fn fullscreen(&self) -> bool {
        let (Some(x), Some(a), Some(w)) = (x::get(), atoms(), self.active_window()) else {
            return false;
        };
        x::prop32(x, w, a.wm_state, AtomEnum::ATOM, 32).contains(&a.fullscreen)
    }

    fn locked(&self) -> bool {
        let mut bus = self.bus.lock().unwrap_or_else(|e| e.into_inner());
        if bus.system.is_none() {
            bus.system = Connection::system().ok();
        }
        if let Some(sys) = &bus.system {
            let hint = sys
                .call_method(
                    Some("org.freedesktop.login1"),
                    "/org/freedesktop/login1/session/auto",
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.freedesktop.login1.Session", "LockedHint"),
                )
                .ok()
                .and_then(|m| m.body().deserialize::<zbus::zvariant::OwnedValue>().ok())
                .and_then(|v| bool::try_from(v).ok());
            if hint == Some(true) {
                return true;
            }
        }
        if bus.session.is_none() {
            bus.session = Connection::session().ok();
        }
        let Some(session) = bus.session.clone() else {
            return false;
        };
        let ask = |i: usize| -> Option<bool> {
            let (dest, path) = SCREENSAVERS[i];
            session
                .call_method(Some(dest), path, Some(dest), "GetActive", &())
                .ok()?
                .body()
                .deserialize::<bool>()
                .ok()
        };
        if let Some(i) = bus.screensaver {
            if let Some(active) = ask(i) {
                return active;
            }
        }
        for i in 0..SCREENSAVERS.len() {
            if let Some(active) = ask(i) {
                bus.screensaver = Some(i);
                return active;
            }
        }
        false
    }
}

impl ForegroundMonitor for LinuxForegroundMonitor {
    fn foreground_app(&self) -> Option<String> {
        let (x, a) = (x::get()?, atoms()?);
        let w = self.active_window()?;
        let pid = *x::prop32(x, w, a.wm_pid, AtomEnum::CARDINAL, 1).first()?;
        process_name(pid).map(|n| stored_form(&n))
    }

    fn notification_state(&self) -> NotifState {
        if self.locked() {
            NotifState::NotPresent
        } else if self.fullscreen() {
            NotifState::Busy
        } else {
            NotifState::Normal
        }
    }
}
