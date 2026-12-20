//! project-mouse: Start/Stop over a wake engine and an input engine (spec 005). A scheduler thread
//! ticks ~1 s: it samples state, evaluates the active profile, reconciles power and runs the input
//! engine.

mod appearance;
mod config;
mod core;
mod ipc;
mod logging;
mod platform;
mod power;
mod sampler;
mod tray;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_updater::UpdaterExt;

use crate::config::model::Appearance;
use crate::config::{model::Config, store};
use crate::core::autopilot::{self, Autopilot, Command, RunFor, Timetable};
use crate::core::engine::Engine;
use crate::core::evaluator::soonest_expiry_secs;
use crate::core::input_engine::{InputEngine, InputSettings};
use crate::core::modes::WakeMode;
use crate::core::profiles;
use crate::core::rule::{Condition, Profile, Rule};
use crate::core::running::{self, RunSettings};
use crate::platform::PowerGuard;
use crate::sampler::Sampler;

/// Panic-hook backstop: `panic = "abort"` skips `Drop`, and `app.exit`/`process::exit` don't run
/// destructors either, so the request is released explicitly on every path (FR-005).
static PANIC_GUARD: OnceLock<Arc<dyn PowerGuard>> = OnceLock::new();

/// Set before releasing power on exit, so the scheduler thread stops ticking (and cannot
/// re-acquire a request after release).
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// The version a background check found, if any. Held here rather than written straight to the
/// tray tooltip: the scheduler rewrites that tooltip whenever the mode changes, which used to
/// wipe the only notice the user ever got.
static UPDATE_AVAILABLE: Mutex<Option<String>> = Mutex::new(None);

/// Whether background checks run. Mirrors `Config::auto_update`.
static AUTO_UPDATE: AtomicBool = AtomicBool::new(true);
/// Whether Ctrl+Alt+K is ours. Another app can hold it, and then Behaviour says so.
pub(crate) static HOTKEY_OK: AtomicBool = AtomicBool::new(false);

pub(crate) fn update_available() -> Option<String> {
    UPDATE_AVAILABLE.lock().unwrap().clone()
}

pub(crate) fn auto_update_enabled() -> bool {
    AUTO_UPDATE.load(Ordering::SeqCst)
}

pub(crate) fn set_auto_update(app: &tauri::AppHandle, on: bool) {
    AUTO_UPDATE.store(on, Ordering::SeqCst);
    persist_current(app);
}

pub(crate) type SharedEngine = Arc<Mutex<Engine>>;
pub(crate) type SharedInput = Arc<Mutex<InputEngine>>;
/// Every profile on disk. The engine holds one of them; this is the set (research R3).
pub(crate) type SharedProfiles = Arc<Mutex<Vec<Profile>>>;
/// What Start means (spec 005).
pub(crate) type SharedRun = Arc<Mutex<RunSettings>>;
/// Schedules and blackouts (spec 006).
pub(crate) type SharedTimetable = Arc<Mutex<Timetable>>;
/// Schedule edges and the Run-for deadline (spec 006).
pub(crate) type SharedAutopilot = Arc<Mutex<Autopilot>>;
/// Always on top, the taskbar dot, notifications.
pub(crate) type SharedAppearance = Arc<Mutex<Appearance>>;

/// Where the config file lives, and whether saving is allowed. Saving is disabled when the on-disk
/// config was corrupt, so we never overwrite a file the user may want to recover (FEATURES D8).
struct Persist {
    path: PathBuf,
    enabled: bool,
}

/// `logs` beside the settings file: beside the exe when that folder is writable (the Windows
/// install and portable copies, as before), else in the per-user settings folder.
fn log_dir() -> PathBuf {
    store::resolve_config_path()
        .parent()
        .map(|d| d.join("logs"))
        .unwrap_or_else(std::env::temp_dir)
}

/// `--while-process msbuild.exe [--while-process X ...]` → a profile with one process-bound rule
/// (SC-001). This is how M2 is exercised before the rule-builder UI (M3).
fn profile_from_args() -> Option<Profile> {
    let mut names = Vec::new();
    let mut args = std::env::args();
    while let Some(a) = args.next() {
        if a == "--while-process" {
            if let Some(name) = args.next() {
                names.push(name);
            }
        }
    }
    if names.is_empty() {
        return None;
    }
    let mut p = Profile::new("cli", "CLI");
    p.rules.push(Rule {
        id: "cli-while-process".into(),
        name: format!("Keep running while {}", names.join(", ")),
        enabled: true,
        conditions: vec![Condition::ProcessRunning(names)],
        mode: WakeMode::KeepRunning,
    });
    Some(p)
}

fn mode_from_cli(s: &str) -> Option<WakeMode> {
    match s.to_ascii_lowercase().as_str() {
        "off" => Some(WakeMode::Off),
        "running" | "keep_running" => Some(WakeMode::KeepRunning),
        "presenting" | "keep_presenting" => Some(WakeMode::KeepPresenting),
        _ => None,
    }
}

/// `--keep running|presenting|off` from argv: the startup initial mode (D10).
fn cli_keep_mode() -> Option<WakeMode> {
    let mut args = std::env::args();
    while let Some(a) = args.next() {
        if a == "--keep" {
            return args.next().and_then(|v| mode_from_cli(&v));
        }
    }
    None
}

/// Spec 005 FR-001: a launch shows the window, except autostart, which passes `--minimized` and
/// belongs in the tray.
fn opens_window_at_launch(args: &[String]) -> bool {
    !args.iter().any(|a| a == "--minimized")
}

/// A second launch carrying only a control flag (`--keep`, `--release`) is a script talking to
/// us. Anything else is a person opening the app again, and they should see it.
fn forwarded_opens_window(argv: &[String]) -> bool {
    argv.iter().any(|a| a == "--show")
        || !argv
            .iter()
            .any(|a| matches!(a.as_str(), "--keep" | "--release" | "--minimized"))
}

/// Apply what a *second* invocation forwarded to the running instance (single-instance): flags
/// control it (D10), and a plain launch brings the window back (spec 005 FR-001).
fn apply_forwarded(app: &tauri::AppHandle, argv: &[String]) {
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--release" => apply_mode(app, WakeMode::Off),
            "--keep" => {
                if let Some(m) = it.next().and_then(|v| mode_from_cli(v)) {
                    apply_mode(app, m);
                }
            }
            _ => {}
        }
    }
    if forwarded_opens_window(argv) {
        open_window(app);
    }
}

/// Create the settings window on demand (reusing the declared `create:false` config), or focus it
/// if it already exists. Destroyed, not hidden, on close (ARCHITECTURE §3).
fn open_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    match app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .cloned()
    {
        Some(cfg) => match tauri::WebviewWindowBuilder::from_config(app, &cfg) {
            Ok(b) => {
                let _ = b.build();
                let (running, paused) = window_state(app);
                appearance::sync_window(app, running, paused);
            }
            Err(e) => tracing::error!("window build error: {e}"),
        },
        None => tracing::error!("no 'main' window config"),
    }
}

/// Every start and stop goes through here (spec 005 FR-003). Set the manual mode, overlay
/// whatever pause applies right now (spec 006 FR-012), and reconcile power at once rather than on
/// the next tick. Stopping clears a Run-for deadline. Then tell the tray and any open window.
/// Lock order: run → timetable → autopilot → engine → input, never two at once except the last
/// pair.
pub(crate) fn apply_mode(app: &tauri::AppHandle, mode: WakeMode) {
    let settings = *app.state::<SharedRun>().lock().unwrap();
    let snap = app.state::<Arc<Sampler>>().last();
    let pause = if mode == WakeMode::Off {
        app.state::<SharedAutopilot>()
            .lock()
            .unwrap()
            .set_deadline(None);
        None
    } else {
        let tt = app.state::<SharedTimetable>();
        let tt = tt.lock().unwrap();
        autopilot::pause_reason(&settings, &tt.blackouts, &snap)
    };
    {
        let engine = app.state::<SharedEngine>();
        let input = app.state::<SharedInput>();
        let mut e = engine.lock().unwrap();
        let mut ie = input.lock().unwrap();
        running::apply(&mut e, &mut ie, &settings, mode, pause);
        e.tick(&snap);
    }
    after_change(app);
}

/// Start, and end by itself after `run_for` (spec 006 FR-007).
pub(crate) fn start_for(app: &tauri::AppHandle, run_for: RunFor) {
    set_running(app, true);
    set_run_for(app, run_for);
}

/// Change when a running Start ends. Nothing happens while stopped.
pub(crate) fn set_run_for(app: &tauri::AppHandle, run_for: RunFor) {
    if !is_running(app) {
        return;
    }
    let snap = app.state::<Arc<Sampler>>().last();
    let deadline = autopilot::deadline_for(run_for, snap.epoch_secs, snap.minutes);
    app.state::<SharedAutopilot>()
        .lock()
        .unwrap()
        .set_deadline(deadline);
    after_change(app);
}

/// New schedules and blackouts take effect at once and are saved. Returns what was stored.
pub(crate) fn set_timetable(app: &tauri::AppHandle, t: Timetable) -> Timetable {
    let t = t.sanitised();
    *app.state::<SharedTimetable>().lock().unwrap() = t.clone();
    let mode = app.state::<SharedEngine>().lock().unwrap().manual();
    apply_mode(app, mode);
    persist_current(app);
    t
}

/// Start or stop, using whatever Start means right now.
pub(crate) fn set_running(app: &tauri::AppHandle, on: bool) {
    let mode = if on {
        app.state::<SharedRun>().lock().unwrap().start_mode()
    } else {
        WakeMode::Off
    };
    apply_mode(app, mode);
}

pub(crate) fn is_running(app: &tauri::AppHandle) -> bool {
    running::is_running(&app.state::<SharedEngine>().lock().unwrap())
}

/// New settings take effect at once, running or not, and are saved.
pub(crate) fn set_run_settings(app: &tauri::AppHandle, settings: RunSettings) {
    *app.state::<SharedRun>().lock().unwrap() = settings;
    let on = is_running(app);
    set_running(app, on);
    persist_current(app);
}

/// Turn autostart on or off and report what actually took effect, keeping the tray's check item
/// and the Settings switch in step.
pub(crate) fn set_autostart(app: &tauri::AppHandle, on: bool) -> Result<bool, String> {
    let mgr = app.autolaunch();
    let res = if on { mgr.enable() } else { mgr.disable() };
    tray::sync(app);
    if app.get_webview_window("main").is_some() {
        let _ = app.emit("state:changed", ());
    }
    res.map_err(|e| e.to_string())?;
    tracing::info!(enabled = on, "autostart set");
    Ok(mgr.is_enabled().unwrap_or(on))
}

/// Replace "keep awake while these apps run" (spec 006 FR-026), take effect at once, and save.
pub(crate) fn set_apps(app: &tauri::AppHandle, names: Vec<String>) -> Vec<String> {
    let list = {
        let engine = app.state::<SharedEngine>();
        let mut e = engine.lock().unwrap();
        let mut profile = e.profile().clone();
        let list = core::apps::set_apps(&mut profile, names);
        e.set_profile(profile);
        list
    };
    persist_current(app);
    after_change(app);
    list
}

/// Whether it is running and, if so, paused: what the taskbar dot shows.
fn window_state(app: &tauri::AppHandle) -> (bool, bool) {
    let running = is_running(app);
    if !running {
        return (false, false);
    }
    let settings = *app.state::<SharedRun>().lock().unwrap();
    let snap = app.state::<Arc<Sampler>>().last();
    let tt = app.state::<SharedTimetable>();
    let paused = autopilot::pause_reason(&settings, &tt.lock().unwrap().blackouts, &snap)
        .is_some_and(|p| p.is_shown(settings.move_mouse));
    (true, paused)
}

/// New appearance settings take effect at once and are saved.
pub(crate) fn set_appearance(app: &tauri::AppHandle, a: Appearance) {
    *app.state::<SharedAppearance>().lock().unwrap() = a;
    let (running, paused) = window_state(app);
    appearance::sync_window(app, running, paused);
    persist_current(app);
}

/// Tell the tray and an open window that the state changed.
fn after_change(app: &tauri::AppHandle) {
    tray::sync(app);
    let (running, paused) = window_state(app);
    appearance::sync_window(app, running, paused);
    if app.get_webview_window("main").is_some() {
        let _ = app.emit("state:changed", ());
    }
}

/// Persist the whole current config atomically: profiles, input settings, run settings and the
/// update switch. Disabled when the on-disk config was corrupt, so we never overwrite a
/// recoverable file.
pub(crate) fn persist_current(app: &tauri::AppHandle) {
    let profile = app
        .state::<SharedEngine>()
        .lock()
        .unwrap()
        .profile()
        .clone();
    let input = app.state::<SharedInput>().lock().unwrap().settings();
    let run = *app.state::<SharedRun>().lock().unwrap();
    let timetable = app.state::<SharedTimetable>().lock().unwrap().clone();
    let appearance = *app.state::<SharedAppearance>().lock().unwrap();
    let p = app.state::<Mutex<Persist>>();
    let p = p.lock().unwrap();
    if !p.enabled {
        return;
    }
    // Merge the live profile into the stored collection. Writing `vec![profile]` here, as this
    // did until 2026-08-28, destroyed every other profile on the next save (research R3).
    let all = match app.try_state::<SharedProfiles>() {
        Some(state) => {
            let mut list = state.lock().unwrap();
            profiles::upsert(&mut list, profile.clone());
            list.clone()
        }
        None => vec![profile.clone()],
    };
    let cfg = Config {
        active_profile: profile.id.clone(),
        profiles: all,
        input,
        run,
        timetable,
        appearance,
        auto_update: auto_update_enabled(),
        ..Config::default()
    };
    if let Err(e) = store::save_atomic(&p.path, &cfg) {
        tracing::error!("config save failed: {e}");
    }
}

fn toggle_autostart(app: &tauri::AppHandle) {
    let now = app.autolaunch().is_enabled().unwrap_or(false);
    if let Err(e) = set_autostart(app, !now) {
        tracing::error!("autostart toggle failed: {e}");
    }
}

/// Load `id` into the engine, writing the live profile back into the collection first so
/// unsaved rule edits survive the switch.
pub(crate) fn switch_profile(app: &tauri::AppHandle, id: &str) {
    let (Some(engine), Some(stored)) = (
        app.try_state::<SharedEngine>(),
        app.try_state::<SharedProfiles>(),
    ) else {
        return;
    };
    {
        let mut e = engine.lock().unwrap();
        let mut list = stored.lock().unwrap();
        profiles::upsert(&mut list, e.profile().clone());
        match profiles::find(&list, id) {
            Some(p) => e.set_profile(p.clone()),
            None => {
                tracing::warn!(%id, "switch_profile: no such profile");
                return;
            }
        }
    }
    persist_current(app);
    tray::sync(app);
}

fn release_all(app: &tauri::AppHandle) {
    SHUTDOWN.store(true, Ordering::SeqCst);
    if let Some(engine) = app.try_state::<SharedEngine>() {
        engine.lock().unwrap().release();
    }
}

/// Check for an update (UPDATES.md §4). `auto` = a background check that only *hints* (never
/// interrupts); a manual check downloads + installs. Windows force-exits during install, so
/// `on_before_exit` releases the power request first.
async fn check_and_install(app: tauri::AppHandle, auto: bool) {
    let updater = match app
        .updater_builder()
        .on_before_exit(|| {
            if let Some(g) = PANIC_GUARD.get() {
                let _ = g.clear();
            }
        })
        .build()
    {
        Ok(u) => u,
        Err(e) => {
            tracing::error!("updater build failed: {e}");
            return;
        }
    };
    match updater.check().await {
        Ok(Some(update)) => {
            let v = update.version.clone();
            tracing::info!("update available: {v}");
            if auto {
                // Record it and let the tooltip composer pick it up; the UI reads the same flag.
                // A background check never installs, UPDATES.md §6, "never interrupt".
                *UPDATE_AVAILABLE.lock().unwrap() = Some(v.clone());
                if app.get_webview_window("main").is_some() {
                    let _ = app.emit("state:changed", ());
                }
                return;
            }
            match update.download_and_install(|_, _| {}, || {}).await {
                Ok(_) => tracing::info!("update {v} installed; restarting"),
                Err(e) => tracing::error!("update install failed: {e}"),
            }
        }
        Ok(None) => {
            *UPDATE_AVAILABLE.lock().unwrap() = None;
            if !auto {
                tracing::info!("already up to date");
            }
        }
        Err(e) => tracing::error!("update check failed: {e}"),
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    platform::prepare_process();
    let _log_guard = logging::init(&log_dir());

    let platform = platform::real();
    let power = platform.power.clone();
    let _ = PANIC_GUARD.set(power.clone());
    std::panic::set_hook(Box::new(|info| {
        if let Some(g) = PANIC_GUARD.get() {
            let _ = g.clear();
        }
        eprintln!("panic: {info}");
    }));

    // Restore last manual mode + active profile; a corrupt config disables saving so it is
    // preserved (FEATURES D8).
    let cfg_path = store::resolve_config_path();
    let (
        initial_profile,
        initial_input,
        run_settings,
        timetable_value,
        appearance_value,
        stored,
        save_enabled,
    ) = match store::load(&cfg_path) {
        Ok(c) => (
            c.active().cloned(),
            c.input,
            c.run,
            c.timetable.sanitised(),
            c.appearance,
            c.profiles.clone(),
            true,
        ),
        Err(e) => {
            tracing::error!("config load failed ({e}); starting stopped and preserving the file");
            (
                None,
                InputSettings::default(),
                RunSettings::default(),
                Timetable::default(),
                Appearance::default(),
                Vec::new(),
                false,
            )
        }
    };

    let mut engine = Engine::new(power);
    if let Some(p) = initial_profile {
        engine.set_profile(p);
    }
    if let Some(profile) = profile_from_args() {
        tracing::info!("CLI --while-process overrides the active profile for this session");
        engine.set_profile(profile);
    }
    let mut input_engine = InputEngine::new(platform.input.clone(), platform::tick_now());
    input_engine.set_settings(initial_input);

    // Spec 005 FR-014: the running state is not saved. `--keep` picks a mode for this launch;
    // otherwise Start on launch decides.
    let initial_mode = match cli_keep_mode() {
        Some(m) => m,
        None if run_settings.start_on_launch => run_settings.start_mode(),
        None => WakeMode::Off,
    };
    let sampler = Arc::new(Sampler::new(
        platform.processes.clone(),
        platform.foreground.clone(),
        platform.power_source.clone(),
        platform.session.clone(),
    ));
    // Sample once before anything reads `last()`: until then it is the default snapshot (epoch 0).
    let startup_snap = sampler.snapshot();
    let startup_pause = if initial_mode == WakeMode::Off {
        None
    } else {
        autopilot::pause_reason(&run_settings, &timetable_value.blackouts, &startup_snap)
    };
    running::apply(
        &mut engine,
        &mut input_engine,
        &run_settings,
        initial_mode,
        startup_pause,
    );

    let engine: SharedEngine = Arc::new(Mutex::new(engine));
    // The engine always holds a profile, so the collection is never empty.
    let mut stored = stored;
    profiles::upsert(&mut stored, engine.lock().unwrap().profile().clone());
    let stored_profiles: SharedProfiles = Arc::new(Mutex::new(stored));
    let input_engine: SharedInput = Arc::new(Mutex::new(input_engine));
    let run_state: SharedRun = Arc::new(Mutex::new(run_settings));
    let timetable: SharedTimetable = Arc::new(Mutex::new(timetable_value.clone()));
    let appearance: SharedAppearance = Arc::new(Mutex::new(appearance_value));
    let auto: SharedAutopilot = Arc::new(Mutex::new(Autopilot::default()));

    let inspector = platform.inspector.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            tracing::info!("second instance forwarded args: {argv:?}");
            apply_forwarded(app, &argv);
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        // Global hotkey (D3): Ctrl+Alt+K toggles the wake lock with no window.
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state() == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        set_running(app, !is_running(app));
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .manage(engine.clone())
        .manage(input_engine.clone())
        .manage(stored_profiles.clone())
        .manage(run_state.clone())
        .manage(timetable.clone())
        .manage(appearance.clone())
        .manage(auto.clone())
        .manage(sampler.clone())
        .manage(inspector)
        .manage(Mutex::new(Persist {
            path: cfg_path,
            enabled: save_enabled,
        }))
        .invoke_handler(tauri::generate_handler![
            ipc::get_status,
            ipc::hotkey_ok,
            ipc::start,
            ipc::stop,
            ipc::set_run_for,
            ipc::get_timetable,
            ipc::get_appearance,
            ipc::set_appearance,
            ipc::set_timetable,
            ipc::test_move,
            ipc::get_run_settings,
            ipc::set_run_settings,
            ipc::get_autostart,
            ipc::set_autostart,
            ipc::get_diagnostics,
            ipc::get_logs,
            ipc::get_rules,
            ipc::delete_rule,
            ipc::set_rule_enabled,
            ipc::get_input_settings,
            ipc::set_input_settings,
            ipc::why_awake,
            ipc::get_apps,
            ipc::set_apps,
            ipc::list_running_apps,
            ipc::get_update_status,
            ipc::set_auto_update,
            ipc::check_for_update,
            ipc::install_update,
            ipc::import_move_mouse,
        ])
        .on_window_event(|window, event| {
            // Destroy the webview on close, never hide (ARCHITECTURE §3). This returns the
            // ~130 MB of WebView2 processes; the app stays alive via prevent_exit.
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                let _ = window.destroy();
                // Destroying the webview frees the *child processes*, but our own working set
                // keeps whatever it grew to, Windows does not hand pages back unprompted.
                // Measured: 27 MB open, still 28 MB thirty seconds after close without this.
                // Same trim the app does at startup, once teardown has settled.
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    platform::trim_working_set();
                });
            }
        })
        .setup(move |app| {
            // Registered here, not in the plugin builder: another app holding Ctrl+Alt+K made the
            // builder fail and the whole app panic at launch. Now it only loses the hotkey.
            {
                use tauri_plugin_global_shortcut::GlobalShortcutExt;
                match app.global_shortcut().register("ctrl+alt+k") {
                    Ok(()) => HOTKEY_OK.store(true, Ordering::SeqCst),
                    Err(e) => tracing::warn!("Ctrl+Alt+K is taken by another app, so it is off: {e}"),
                }
            }
            let icons = tray::Icons::new(
                app.default_window_icon()
                    .cloned()
                    .expect("bundled window icon")
                    .to_owned(),
            );
            let running_now = is_running(app.handle());
            let first = if running_now {
                icons.on.clone()
            } else {
                icons.off.clone()
            };
            app.manage(icons);
            app.manage(appearance::Dots::new());
            let _tray = TrayIconBuilder::with_id("main")
                .icon(first)
                .tooltip("project-mouse")
                .menu(&tray::menu(app.handle(), running_now)?)
                .show_menu_on_left_click(false) // left = open window, right = menu
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        open_window(tray.app_handle());
                    }
                })
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "toggle" => set_running(app, !is_running(app)),
                    "open" => open_window(app),
                    "autostart" => toggle_autostart(app),
                    "check_update" => {
                        tauri::async_runtime::spawn(check_and_install(app.clone(), false));
                    }
                    "quit" => {
                        release_all(app);
                        app.exit(0);
                    }
                    id => {
                        if let Some(pid) = id.strip_prefix("profile:") {
                            switch_profile(app, pid);
                        }
                    }
                })
                .build(app)?;

            // Scheduler thread: owns nothing but a clone; ticks, evaluates, reconciles.
            let sched_engine = engine.clone();
            let sched_input = input_engine.clone();
            let sched_run = run_state.clone();
            let sched_tt = timetable.clone();
            let sched_auto = auto.clone();
            let sched_sampler = sampler.clone();
            let sched_app = app.handle().clone();
            std::thread::spawn(move || {
                let mut last_tip = String::new();
                let mut last_pause = None;
                let mut blocked_told = false;
                platform::run_tick_loop(1000, 200, move || {
                    if SHUTDOWN.load(Ordering::SeqCst) {
                        return false;
                    }
                    let snap = sched_sampler.snapshot();
                    // Phase 0 (spec 006): schedules and Run for may start or stop; pauses overlay.
                    let was_on = running::is_running(&sched_engine.lock().unwrap());
                    let decision = {
                        let run = *sched_run.lock().unwrap();
                        let tt = sched_tt.lock().unwrap().clone();
                        sched_auto.lock().unwrap().tick(&run, &tt, &snap, was_on)
                    };
                    match decision.command {
                        Some(Command::Start(_)) => set_running(&sched_app, true),
                        Some(Command::Stop(_)) => set_running(&sched_app, false),
                        None if decision.pause != last_pause => {
                            let mode = sched_engine.lock().unwrap().manual();
                            apply_mode(&sched_app, mode);
                        }
                        None => {}
                    }
                    if let Some(cmd) = decision.command {
                        appearance::notify(&sched_app, appearance::command_text(cmd));
                    }
                    last_pause = decision.pause;
                    // Phase 1: reconcile the power engine against desired state.
                    let (on, effective, remaining) = {
                        let mut e = sched_engine.lock().unwrap();
                        e.tick(&snap);
                        (
                            running::is_running(&e),
                            e.mode(),
                            soonest_expiry_secs(e.profile(), &snap),
                        )
                    };
                    // Phase 2: the input engine (off unless running with moves on and not paused).
                    let (blocked, next) = {
                        let mut ie = sched_input.lock().unwrap();
                        ie.tick(platform::last_input_tick(), platform::tick_now());
                        (ie.enabled() && ie.blocked, ie.next_move_in_secs())
                    };
                    if blocked && !blocked_told {
                        appearance::notify(
                            &sched_app,
                            "Windows blocked a mouse move. An app running as administrator is in front; click another window.",
                        );
                        blocked_told = true;
                    }
                    if !on {
                        blocked_told = false;
                    }
                    let move_mouse = sched_run.lock().unwrap().move_mouse;
                    let pause = decision.pause.filter(|p| on && p.is_shown(move_mouse));
                    let kind =
                        running::status_kind(on, move_mouse, blocked, effective, pause.is_some());
                    let tip =
                        tray::tooltip(kind, next, pause, remaining, update_available().as_deref());
                    // Pushed only when the text changes. While running that is once a second,
                    // which is also what keeps an open window's countdown live.
                    if tip != last_tip {
                        last_tip = tip.clone();
                        if let Some(tray) = sched_app.tray_by_id("main") {
                            let _ = tray.set_tooltip(Some(&tip));
                        }
                        // Notify the UI only when a window is actually alive (ARCHITECTURE §8).
                        if sched_app.get_webview_window("main").is_some() {
                            let _ = sched_app.emit("state:changed", ());
                        }
                    }
                    true
                });
            });

            tracing::info!("project-mouse started (tray + scheduler running)");
            let args: Vec<String> = std::env::args().collect();
            if opens_window_at_launch(&args) {
                open_window(app.handle());
            }
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(3));
                platform::trim_working_set();
            });

            // Auto update-check: 10 s after start, then every 6 h. Background checks only *hint*
            // (tooltip), never interrupt; the tray 'Check for updates…' item installs (UPDATES.md §6).
            let up = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(10));
                loop {
                    if SHUTDOWN.load(Ordering::SeqCst) {
                        break;
                    }
                    if auto_update_enabled() {
                        tauri::async_runtime::spawn(check_and_install(up.clone(), true));
                    }
                    // 6 h with up to 30 min of jitter, so a popular release does not produce a
                    // synchronised thundering herd at the top of the hour (UPDATES.md §6). Seeded
                    // from the tick, no RNG state, and it varies per machine.
                    let jitter = (crate::platform::tick_now() % 1_800) as u64;
                    std::thread::sleep(std::time::Duration::from_secs(6 * 3600 + jitter));
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error building tauri app")
        .run(|app, event| match event {
            tauri::RunEvent::ExitRequested {
                code: None, api, ..
            } => api.prevent_exit(),
            tauri::RunEvent::Exit => release_all(app),
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_plain_launch_opens_the_window() {
        assert!(opens_window_at_launch(&args(&["project-mouse.exe"])));
    }

    #[test]
    fn autostart_stays_in_the_tray() {
        assert!(!opens_window_at_launch(&args(&[
            "project-mouse.exe",
            "--minimized"
        ])));
    }

    #[test]
    fn launching_again_shows_the_window() {
        assert!(forwarded_opens_window(&args(&["project-mouse.exe"])));
    }

    #[test]
    fn a_control_flag_from_a_script_does_not() {
        assert!(!forwarded_opens_window(&args(&[
            "pm.exe", "--keep", "running"
        ])));
        assert!(!forwarded_opens_window(&args(&["pm.exe", "--release"])));
        assert!(!forwarded_opens_window(&args(&["pm.exe", "--minimized"])));
    }

    #[test]
    fn show_always_shows() {
        assert!(forwarded_opens_window(&args(&[
            "pm.exe",
            "--release",
            "--show"
        ])));
    }
}
