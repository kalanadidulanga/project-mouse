//! Live checks against the real X server and D-Bus. Ignored by default (CI has neither); run on an
//! X11 desktop, without touching the mouse or keyboard, with:
//! `cargo test platform::linux::live -- --ignored --test-threads=1`

use std::time::Duration;

use zbus::blocking::Connection;

use super::{foreground, input, inspect, last_input_tick, power, tick_now, x};
use crate::core::awake::ES_SYSTEM_REQUIRED;
use crate::platform::{ForegroundMonitor, InputInjector, PowerGuard, PowerInspector};

/// Let the idle clock run, then check our input reset it.
fn resets_idle(send: impl FnOnce()) {
    std::thread::sleep(Duration::from_millis(1500));
    let before = x::idle_ms().expect("X idle clock");
    assert!(
        before >= 1000,
        "someone touched the mouse or keyboard (idle {before} ms)"
    );
    send();
    let after = x::idle_ms().unwrap();
    assert!(after < 300, "idle clock not reset: {before} -> {after} ms");
}

#[test]
#[ignore]
fn live_idle_tick_matches_the_x_idle_clock() {
    std::thread::sleep(Duration::from_millis(800));
    let idle = tick_now().wrapping_sub(last_input_tick());
    let x_idle = x::idle_ms().unwrap();
    assert!(idle.abs_diff(x_idle) < 100, "{idle} vs {x_idle}");
}

#[test]
#[ignore]
fn live_invisible_jiggle_resets_idle() {
    let inj = input::LinuxInputInjector::new();
    resets_idle(|| inj.virtual_jiggle().unwrap());
}

#[test]
#[ignore]
fn live_f15_resets_idle() {
    let inj = input::LinuxInputInjector::new();
    resets_idle(|| inj.key(0x7E).unwrap());
}

#[test]
#[ignore]
fn live_path_moves_and_returns_the_cursor() {
    let inj = input::LinuxInputInjector::new();
    let steps = [(0, 0), (20, 0), (0, 20), (-20, 0), (0, -20)];
    resets_idle(|| {
        let out = inj.move_path(&steps, 30, true).unwrap();
        assert!(!out.aborted, "path aborted");
        assert!(out.elapsed_ms >= 100, "path took {} ms", out.elapsed_ms);
    });
}

fn ours(list: &[(String, String, String, String, u32, u32)]) -> Vec<String> {
    list.iter()
        .filter(|i| i.1 == "project-mouse")
        .map(|i| format!("{}/{}", i.0, i.3))
        .collect()
}

fn logind_inhibitors() -> Vec<(String, String, String, String, u32, u32)> {
    Connection::system()
        .unwrap()
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "ListInhibitors",
            &(),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap()
}

fn gsm_inhibited(flags: u32) -> bool {
    Connection::session()
        .unwrap()
        .call_method(
            Some("org.gnome.SessionManager"),
            "/org/gnome/SessionManager",
            Some("org.gnome.SessionManager"),
            "IsInhibited",
            &(flags,),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap()
}

#[test]
#[ignore]
fn live_power_guard_holds_and_releases() {
    let g = power::LinuxPowerGuard::new();
    let idle_before = gsm_inhibited(8);

    g.set(false, "live test: keep running").unwrap();
    assert_eq!(ours(&logind_inhibitors()), vec!["sleep/block"]);
    assert!(gsm_inhibited(4), "session manager not holding suspend");
    let es = inspect::LinuxPowerInspector::new()
        .execution_state()
        .unwrap();
    assert!(es & ES_SYSTEM_REQUIRED != 0);

    g.set(true, "live test: keep presenting").unwrap();
    assert_eq!(ours(&logind_inhibitors()), vec!["sleep/block"]);
    assert!(gsm_inhibited(8), "session manager not holding idle");

    g.clear().unwrap();
    assert!(
        ours(&logind_inhibitors()).is_empty(),
        "logind lock left behind"
    );
    assert_eq!(
        gsm_inhibited(8),
        idle_before,
        "session idle lock left behind"
    );
}

#[test]
#[ignore]
fn live_foreground_and_state() {
    let f = foreground::LinuxForegroundMonitor::new();
    let app = f.foreground_app();
    let state = f.notification_state();
    eprintln!("foreground = {app:?}, state = {state:?}");
    assert!(app.is_some(), "no foreground app");
}

#[test]
#[ignore]
fn live_local_time_matches_date() {
    let out = std::process::Command::new("date")
        .arg("+%u %H %M")
        .output()
        .unwrap();
    let s = String::from_utf8(out.stdout).unwrap();
    let v: Vec<u16> = s.split_whitespace().map(|p| p.parse().unwrap()).collect();
    // `date +%u` is 1=Monday..7=Sunday; ours is 0=Monday..6=Sunday.
    let want = ((v[0] - 1) as u8, v[1] * 60 + v[2]);
    let got = super::local_time();
    assert!(
        got.0 == want.0 && got.1.abs_diff(want.1) <= 1,
        "{got:?} vs {want:?}"
    );
}
