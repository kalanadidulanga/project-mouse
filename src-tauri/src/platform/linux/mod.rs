//! Linux implementations of the platform traits (docs/CROSS-PLATFORM.md §4).
//!
//! Power inhibition goes over D-Bus (logind, the session manager, the screensaver), so it works
//! under X11 and Wayland alike. Input injection, idle time and the foreground window need X11:
//! on a Wayland session there is no X connection, input injection returns an error, and the idle
//! clock reports "input just now", so the engine never moves on a clock it cannot read.

pub mod foreground;
pub mod input;
pub mod inspect;
#[cfg(test)]
mod live_tests;
pub mod load;
pub mod power;
pub mod process;
pub mod session;
mod x;

use crate::platform::PlatformError;

/// Any error into the platform error type.
pub(crate) fn err(e: impl std::fmt::Display) -> PlatformError {
    PlatformError(e.to_string())
}

/// Process setup before any window exists. WebKitGTK's DMA-BUF renderer draws a blank window on
/// some GPU drivers (seen on NVIDIA 470), so turn it off unless the user chose otherwise. The UI
/// is a few static panels, so software compositing costs nothing visible. Called while the
/// process is still single-threaded, which is what makes `set_var` sound.
pub fn prepare_process() {
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
}

/// Milliseconds since boot as a wrapping u32: the Linux stand-in for `GetTickCount`.
pub fn tick_now() -> u32 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_MONOTONIC cannot fail with a valid pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64)
        .wrapping_mul(1000)
        .wrapping_add(ts.tv_nsec as u64 / 1_000_000) as u32
}

/// `tick_now` minus the X server's idle time: the tick of the last input, ours included. With no
/// X display it is `tick_now`, which reads as "the user is here" and keeps the engine still.
pub fn last_input_tick() -> u32 {
    let now = tick_now();
    match x::idle_ms() {
        Some(idle) => now.wrapping_sub(idle),
        None => now,
    }
}

/// Local (weekday 0=Mon..6=Sun, minutes-of-day) from `localtime_r`.
pub fn local_time() -> (u8, u16) {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return (0, 0);
        }
        weekday_minutes(tm.tm_wday, tm.tm_hour, tm.tm_min)
    }
}

/// `tm_wday` is 0=Sunday..6=Saturday; the engine wants 0=Monday.
fn weekday_minutes(wday: i32, hour: i32, min: i32) -> (u8, u16) {
    (((wday + 6) % 7) as u8, (hour * 60 + min) as u16)
}

/// Resident set size from `/proc/self/statm` (second field, in pages).
pub fn working_set_bytes() -> u64 {
    let pages = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .unwrap_or(0);
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    pages * page.max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sunday_is_the_last_day_of_the_week() {
        assert_eq!(weekday_minutes(0, 9, 30), (6, 570));
        assert_eq!(weekday_minutes(1, 0, 0), (0, 0));
        assert_eq!(weekday_minutes(6, 23, 59), (5, 1439));
    }

    #[test]
    fn the_clock_moves_forward() {
        let a = tick_now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = tick_now();
        assert!(b.wrapping_sub(a) >= 20 && b.wrapping_sub(a) < 1000);
    }

    #[test]
    fn local_time_is_in_range() {
        let (d, m) = local_time();
        assert!(d < 7 && m < 1440);
    }
}
