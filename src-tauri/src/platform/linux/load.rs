//! `PowerSource` from `/sys/class/power_supply`. A desktop with no battery reads as on AC at 100%.

use std::path::Path;

use crate::platform::PowerSource;

#[derive(Default)]
pub struct LinuxPowerSource;

impl LinuxPowerSource {
    pub fn new() -> Self {
        Self
    }
}

impl PowerSource for LinuxPowerSource {
    fn power_status(&self) -> (bool, u8) {
        status(Path::new("/sys/class/power_supply"))
    }
}

fn read(dir: &Path, file: &str) -> String {
    std::fs::read_to_string(dir.join(file))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn status(root: &Path) -> (bool, u8) {
    let mut mains_seen = false;
    let mut mains_online = false;
    let mut discharging = false;
    let mut percent: Option<u8> = None;
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let dir = entry.path();
        match read(&dir, "type").as_str() {
            "Mains" | "USB" => {
                mains_seen = true;
                mains_online |= read(&dir, "online") == "1";
            }
            // `scope` = Device marks a mouse or headset battery, not the machine's.
            "Battery" if read(&dir, "scope") != "Device" => {
                discharging |= read(&dir, "status") == "Discharging";
                if let Ok(p) = read(&dir, "capacity").parse::<u8>() {
                    percent = Some(percent.map_or(p, |q| q.min(p)).min(100));
                }
            }
            _ => {}
        }
    }
    let on_ac = if mains_seen {
        mains_online
    } else {
        !discharging
    };
    (on_ac, percent.unwrap_or(100))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supply(root: &Path, name: &str, files: &[(&str, &str)]) {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        for (f, v) in files {
            std::fs::write(d.join(f), format!("{v}\n")).unwrap();
        }
    }

    fn root(tag: &str) -> std::path::PathBuf {
        let r = std::env::temp_dir().join(format!("pm-ps-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&r);
        std::fs::create_dir_all(&r).unwrap();
        r
    }

    #[test]
    fn no_supplies_is_a_desktop_on_ac() {
        let r = root("none");
        assert_eq!(status(&r), (true, 100));
    }

    #[test]
    fn laptop_unplugged() {
        let r = root("unplugged");
        supply(&r, "AC", &[("type", "Mains"), ("online", "0")]);
        supply(
            &r,
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("capacity", "42"),
            ],
        );
        supply(
            &r,
            "hidpp_battery_0",
            &[("type", "Battery"), ("scope", "Device"), ("capacity", "5")],
        );
        assert_eq!(status(&r), (false, 42));
    }

    #[test]
    fn laptop_plugged_in() {
        let r = root("plugged");
        supply(&r, "AC", &[("type", "Mains"), ("online", "1")]);
        supply(
            &r,
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Charging"),
                ("capacity", "80"),
            ],
        );
        assert_eq!(status(&r), (true, 80));
    }
}
