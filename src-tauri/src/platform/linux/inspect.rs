//! `PowerInspector` for "Why is my PC awake?": logind's blocking inhibitors, folded into the same
//! `EXECUTION_STATE` bits the report reads on Windows. A `sleep` block holds the system, an `idle`
//! block holds the display. `delay` inhibitors (NetworkManager and the like hold one all the time)
//! only postpone sleep by seconds, so they are not counted. Ours appears here too, as on Windows.

use zbus::blocking::Connection;

use crate::core::awake::{ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
use crate::platform::PowerInspector;

#[derive(Default)]
pub struct LinuxPowerInspector;

impl LinuxPowerInspector {
    pub fn new() -> Self {
        Self
    }
}

type Inhibitor = (String, String, String, String, u32, u32); // what, who, why, mode, uid, pid

fn fold(list: &[Inhibitor]) -> u32 {
    let mut es = 0;
    for (what, _, _, mode, _, _) in list {
        if mode != "block" {
            continue;
        }
        let kinds: Vec<&str> = what.split(':').collect();
        if kinds.contains(&"sleep") {
            es |= ES_SYSTEM_REQUIRED;
        }
        if kinds.contains(&"idle") {
            es |= ES_DISPLAY_REQUIRED;
        }
    }
    es
}

impl PowerInspector for LinuxPowerInspector {
    fn execution_state(&self) -> Option<u32> {
        let reply = Connection::system()
            .ok()?
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "ListInhibitors",
                &(),
            )
            .ok()?;
        let list: Vec<Inhibitor> = reply.body().deserialize().ok()?;
        Some(fold(&list))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inh(what: &str, mode: &str) -> Inhibitor {
        (what.into(), "x".into(), "y".into(), mode.into(), 1000, 1)
    }

    #[test]
    fn delay_inhibitors_do_not_count() {
        assert_eq!(
            fold(&[inh("sleep", "delay"), inh("shutdown:sleep", "delay")]),
            0
        );
    }

    #[test]
    fn blocks_map_to_system_and_display() {
        assert_eq!(fold(&[inh("sleep", "block")]), ES_SYSTEM_REQUIRED);
        assert_eq!(
            fold(&[inh("idle:sleep", "block")]),
            ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
        );
        assert_eq!(fold(&[inh("handle-lid-switch", "block")]), 0);
    }
}
