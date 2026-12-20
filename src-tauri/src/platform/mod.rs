//! The portability boundary (CROSS-PLATFORM §2, constitution IV).
//! No `#[cfg(windows)]` anywhere in `core/`; it lives only under here.

#[cfg(target_os = "linux")]
pub mod linux;
pub mod mock;
#[cfg(windows)]
pub mod windows;

use std::fmt;
use std::sync::Arc;

use crate::core::rule::NotifState;

pub type Result<T> = std::result::Result<T, PlatformError>;

#[derive(Debug)]
pub struct PlatformError(pub String);

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for PlatformError {}

/// Low-level power inhibition. The reconciler in `power/` is the single owner that decides
/// *when* to call these; the guard only realises the OS request. Idempotency lives in the
/// reconciler, not here.
pub trait PowerGuard: Send + Sync {
    /// Hold system+execution required, and display required iff `display`, with `reason`
    /// visible in `powercfg /requests`. Replaces any request already held.
    fn set(&self, display: bool, reason: &str) -> Result<()>;
    /// Release everything held. Safe to call when nothing is held.
    fn clear(&self) -> Result<()>;
}

/// Names of currently-running processes (executable file names). The caller cadence-limits how
/// often it asks, enumeration is ~1-3 ms. FEATURES B1.
pub trait ProcessMonitor: Send + Sync {
    fn running_process_names(&self) -> Vec<String>;
}

/// Foreground app name + the single-call notification state (presentation/fullscreen/game/locked).
/// FEATURES B7, B10.
pub trait ForegroundMonitor: Send + Sync {
    fn foreground_app(&self) -> Option<String>;
    fn notification_state(&self) -> NotifState;
}

/// The machine-wide `EXECUTION_STATE` aggregate, for "Why is my PC awake?" (FEATURES E1).
/// `None` means the OS refused the read, which is not the same as "nothing is held", and the
/// two must never be collapsed.
pub trait PowerInspector: Send + Sync {
    fn execution_state(&self) -> Option<u32>;
}

/// Whether this is a remote session (RDP / Citrix / Horizon). FEATURES B6.
pub trait SessionMonitor: Send + Sync {
    fn is_remote_session(&self) -> bool;
}

/// AC line status + battery percent. FEATURES B5.
pub trait PowerSource: Send + Sync {
    /// `(on_ac, battery_percent)` where percent is 0..=100 (100 when unknown/no battery).
    fn power_status(&self) -> (bool, u8);
}

/// How a path ended (spec 006 FR-005).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathOutcome {
    /// How long it took. The engine treats that whole span as its own input.
    pub elapsed_ms: u32,
    /// The user took the mouse mid-path, and the rest of the path was skipped.
    pub aborted: bool,
}

/// Synthetic input (the opt-in engine, FEATURES Part C). A non-error return does NOT mean the input
/// landed, UIPI can discard it silently (gotcha 3); verify via the idle clock (C7).
pub trait InputInjector: Send + Sync {
    /// A virtual jiggle: net-zero visible cursor movement that still resets the idle timer (C1).
    fn virtual_jiggle(&self) -> Result<()>;
    /// Press and release a virtual key (default `VK_F15`), down+up in one call (C3, gotcha 8).
    fn key(&self, vk: u16) -> Result<()>;
    /// Trace a closed path, `step_ms` apart (spec 006 FR-004). With `abortable`, stop at once if
    /// the cursor is not where the previous step put it, because the user has taken the mouse.
    fn move_path(&self, steps: &[(i32, i32)], step_ms: u32, abortable: bool)
        -> Result<PathOutcome>;
}

// ponytail: autostart is handled by the cross-platform `tauri-plugin-autostart` (HKCU\Run on
// Windows) at the shell layer, so it needs no trait in this OS-abstraction boundary.

/// What the current OS can actually do, the UI asks rather than assumes (CROSS-PLATFORM §2).
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // consumed by the capability-aware UI in M3
pub struct Capabilities {
    pub can_prevent_system_sleep: bool,
    pub can_prevent_display_sleep: bool,
    pub can_autostart: bool,
}

/// Everything the engine is allowed to know about the OS.
pub struct Platform {
    /// `Arc` so the panic hook can hold a clone and release the request on an abort.
    pub power: Arc<dyn PowerGuard>,
    /// `Arc` so the scheduler thread can sample without going through Tauri state.
    pub processes: Arc<dyn ProcessMonitor>,
    pub foreground: Arc<dyn ForegroundMonitor>,
    pub power_source: Arc<dyn PowerSource>,
    pub input: Arc<dyn InputInjector>,
    pub inspector: Arc<dyn PowerInspector>,
    pub session: Arc<dyn SessionMonitor>,
    #[allow(dead_code)] // consumed by the capability-aware UI in M3
    pub caps: Capabilities,
}

/// Trim the process working set back to the OS (post-startup / post-teardown). No-op off Windows.
pub fn trim_working_set() {
    #[cfg(windows)]
    windows::trim_working_set();
}

/// The OS's name, for user-facing wording ("Windows blocked the last move").
#[cfg(windows)]
pub const OS_NAME: &str = "Windows";
#[cfg(not(windows))]
pub const OS_NAME: &str = "Linux";

/// The tray's autostart item.
#[cfg(windows)]
pub const AUTOSTART_LABEL: &str = "Start with Windows";
#[cfg(not(windows))]
pub const AUTOSTART_LABEL: &str = "Start when I log in";

/// Per-OS process setup, first thing in `run`, before any thread or window exists.
pub fn prepare_process() {
    #[cfg(target_os = "linux")]
    linux::prepare_process();
}

/// The taskbar overlay dot (running / paused). A Windows taskbar feature; a no-op elsewhere.
pub fn set_taskbar_dot<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    icon: Option<tauri::image::Image<'static>>,
) {
    #[cfg(windows)]
    let _ = window.set_overlay_icon(icon);
    #[cfg(not(windows))]
    let _ = (window, icon);
}

/// Run `on_tick` every ~`period_ms` until it returns `false`. Windows uses a coalescing waitable
/// timer (idle CPU ~0, ARCHITECTURE §7); other OSes fall back to a sleep loop.
pub fn run_tick_loop(period_ms: u32, tolerable_ms: u32, on_tick: impl FnMut() -> bool) {
    #[cfg(windows)]
    {
        windows::run_tick_loop(period_ms, tolerable_ms, on_tick);
    }
    #[cfg(not(windows))]
    {
        let _ = tolerable_ms;
        let mut on_tick = on_tick;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(period_ms as u64));
            if !on_tick() {
                break;
            }
        }
    }
}

/// Local (weekday 0=Mon..6=Sun, minutes-of-day 0..1440) for schedule evaluation. (0,0) where no
/// backend exists.
pub fn local_time() -> (u8, u16) {
    #[cfg(windows)]
    {
        windows::local_time()
    }
    #[cfg(target_os = "linux")]
    {
        linux::local_time()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        (0, 0)
    }
}

/// Raw last-input tick (u32, `GetLastInputInfo.dwTime` on Windows), for the self-injection
/// filter. Same clock domain as `tick_now`. 0 where no backend exists.
pub fn last_input_tick() -> u32 {
    #[cfg(windows)]
    {
        windows::last_input_tick()
    }
    #[cfg(target_os = "linux")]
    {
        linux::last_input_tick()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        0
    }
}

/// Raw millisecond tick (u32, `GetTickCount` on Windows), same clock domain as
/// `last_input_tick`. 0 where no backend exists.
pub fn tick_now() -> u32 {
    #[cfg(windows)]
    {
        windows::tick_now()
    }
    #[cfg(target_os = "linux")]
    {
        linux::tick_now()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        0
    }
}

// (system idle in ms is derived from last_input_tick/tick_now by the input engine's IdleTracker.)

/// This process's working-set bytes (for the memory readout). 0 where no backend exists.
pub fn working_set_bytes() -> u64 {
    #[cfg(windows)]
    {
        windows::working_set_bytes()
    }
    #[cfg(target_os = "linux")]
    {
        linux::working_set_bytes()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        0
    }
}

/// The real platform for this build: Windows, Linux (X11; power inhibition also on Wayland), and
/// no-op guards elsewhere so the crate still compiles.
pub fn real() -> Platform {
    #[cfg(windows)]
    {
        Platform {
            power: Arc::new(windows::power::WindowsPowerGuard::new()),
            processes: Arc::new(windows::process::WindowsProcessMonitor::new()),
            foreground: Arc::new(windows::foreground::WindowsForegroundMonitor::new()),
            power_source: Arc::new(windows::load::WindowsPowerSource::new()),
            input: Arc::new(windows::input::WindowsInputInjector::new()),
            inspector: Arc::new(windows::inspect::WindowsPowerInspector::new()),
            session: Arc::new(windows::session::WindowsSessionMonitor::new()),
            caps: Capabilities {
                can_prevent_system_sleep: true,
                can_prevent_display_sleep: true,
                can_autostart: true,
            },
        }
    }
    #[cfg(target_os = "linux")]
    {
        Platform {
            power: Arc::new(linux::power::LinuxPowerGuard::new()),
            processes: Arc::new(linux::process::LinuxProcessMonitor::new()),
            foreground: Arc::new(linux::foreground::LinuxForegroundMonitor::new()),
            power_source: Arc::new(linux::load::LinuxPowerSource::new()),
            input: Arc::new(linux::input::LinuxInputInjector::new()),
            inspector: Arc::new(linux::inspect::LinuxPowerInspector::new()),
            session: Arc::new(linux::session::LinuxSessionMonitor::new()),
            caps: Capabilities {
                can_prevent_system_sleep: true,
                can_prevent_display_sleep: true,
                can_autostart: true,
            },
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Platform {
            power: Arc::new(mock::NoopPowerGuard::default()),
            processes: Arc::new(mock::NoopProcessMonitor::default()),
            foreground: Arc::new(mock::NoopForegroundMonitor::default()),
            power_source: Arc::new(mock::NoopPowerSource::default()),
            input: Arc::new(mock::NoopInjector::default()),
            inspector: Arc::new(mock::NoopPowerInspector::default()),
            session: Arc::new(mock::NoopSessionMonitor::default()),
            caps: Capabilities {
                can_prevent_system_sleep: false,
                can_prevent_display_sleep: false,
                can_autostart: false,
            },
        }
    }
}
