//! `ProcessMonitor` over `/proc`.
//!
//! The settings store app names the Windows way: `notepad` is saved as `notepad.exe`, and the
//! "add an app" list shows names ending in `.exe` (core/apps.rs, ipc). Rather than teach the core
//! about operating systems, Linux reports each process as `name.exe` too, so `firefox` matches
//! `firefox.exe`. A name that already has a dot (`python3.12`) is stored as typed, so it is
//! reported both ways.

use crate::platform::ProcessMonitor;

#[derive(Default)]
pub struct LinuxProcessMonitor;

impl LinuxProcessMonitor {
    pub fn new() -> Self {
        Self
    }
}

impl ProcessMonitor for LinuxProcessMonitor {
    fn running_process_names(&self) -> Vec<String> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for entry in dir.flatten() {
            let pid = entry.file_name();
            let Some(pid) = pid.to_str().and_then(|p| p.parse::<u32>().ok()) else {
                continue;
            };
            if let Some(name) = process_name(pid) {
                if name.contains('.') {
                    names.push(name.clone());
                }
                names.push(format!("{name}.exe"));
            }
        }
        names
    }
}

/// The name a user would recognise: the executable's file name. `comm` is cut at 15 bytes, so a
/// long name is taken from `argv[0]` instead. Kernel threads (no command line) are skipped.
pub fn process_name(pid: u32) -> Option<String> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if cmdline.is_empty() {
        return None;
    }
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let comm = comm.trim_end_matches('\n');
    if comm.len() < 15 {
        return Some(comm.to_string());
    }
    let argv0 = cmdline.split(|&b| b == 0).next().unwrap_or_default();
    let argv0 = String::from_utf8_lossy(argv0);
    let base = argv0.rsplit('/').next().unwrap_or_default();
    // Only trust argv[0] if it is the same program (some processes rewrite their title).
    if base.starts_with(comm) {
        Some(base.to_string())
    } else {
        Some(comm.to_string())
    }
}

/// How a single process name is written in settings: `firefox.exe`, but `python3.12` as is.
pub fn stored_form(name: &str) -> String {
    if name.contains('.') {
        name.to_string()
    } else {
        format!("{name}.exe")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_listed() {
        let me = process_name(std::process::id()).expect("own process name");
        let all = LinuxProcessMonitor::new().running_process_names();
        assert!(all.contains(&format!("{me}.exe")), "{me} not in list");
    }

    #[test]
    fn stored_form_matches_the_settings_rule() {
        assert_eq!(stored_form("firefox"), "firefox.exe");
        assert_eq!(stored_form("python3.12"), "python3.12");
    }
}
