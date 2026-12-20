//! `InputInjector` over XTEST. XTEST input goes through the server's input path, so it resets the
//! MIT-SCREEN-SAVER idle clock exactly as a real mouse does, which is what the engine verifies.

use std::collections::HashMap;
use std::sync::Mutex;

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ConnectionExt as _, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;

use super::err;
use super::x::{self, X};
use crate::platform::{InputInjector, PathOutcome, PlatformError, Result};

#[derive(Default)]
pub struct LinuxInputInjector {
    /// Keysym → keycode, including any spare keycode we mapped ourselves.
    keycodes: Mutex<HashMap<u32, u8>>,
}

impl LinuxInputInjector {
    pub fn new() -> Self {
        Self::default()
    }
}

fn display() -> Result<&'static X> {
    x::get().ok_or_else(|| {
        PlatformError("no X11 display: moving the mouse needs an X11 session, not Wayland".into())
    })
}

/// One XTEST event. `check` makes it a round trip, so a missing extension is an error, not a
/// silent no-op.
fn fake(x: &X, kind: u8, detail: u8, root: u32, px: i32, py: i32) -> Result<()> {
    x.conn
        .xtest_fake_input(
            kind,
            detail,
            x11rb::CURRENT_TIME,
            root,
            px as i16,
            py as i16,
            0,
        )
        .map_err(err)?
        .check()
        .map_err(err)
}

impl InputInjector for LinuxInputInjector {
    fn virtual_jiggle(&self) -> Result<()> {
        let x = display()?;
        // detail = 1: relative motion.
        fake(x, MOTION_NOTIFY_EVENT, 1, x11rb::NONE, 1, 0)?;
        fake(x, MOTION_NOTIFY_EVENT, 1, x11rb::NONE, -1, 0)
    }

    fn key(&self, vk: u16) -> Result<()> {
        let x = display()?;
        let keysym = vk_to_keysym(vk)
            .ok_or_else(|| PlatformError(format!("no X11 key for virtual key {vk:#x}")))?;
        let code = {
            let mut cache = self.keycodes.lock().unwrap_or_else(|e| e.into_inner());
            match cache.get(&keysym) {
                Some(&c) => c,
                None => {
                    let c = keycode_for(x, keysym)?;
                    cache.insert(keysym, c);
                    c
                }
            }
        };
        fake(x, KEY_PRESS_EVENT, code, x11rb::NONE, 0, 0)?;
        fake(x, KEY_RELEASE_EVENT, code, x11rb::NONE, 0, 0)
    }

    fn move_path(
        &self,
        steps: &[(i32, i32)],
        step_ms: u32,
        abortable: bool,
    ) -> Result<PathOutcome> {
        let x = display()?;
        let started = std::time::Instant::now();
        let origin = cursor_pos(x).ok_or_else(|| PlatformError("QueryPointer failed".into()))?;
        let screen = monitor_at(x, origin).unwrap_or_else(|| desk(x));
        let mut target = origin;
        let mut aborted = false;
        for (i, &(dx, dy)) in steps.iter().enumerate() {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(step_ms as u64));
                if abortable
                    && cursor_pos(x).is_some_and(|(cx, cy)| {
                        (cx - target.0).abs() > 2 || (cy - target.1).abs() > 2
                    })
                {
                    aborted = true;
                    break;
                }
            }
            target = screen.clamp((target.0 + dx, target.1 + dy));
            // detail = 0: absolute, in root coordinates.
            if let Err(e) = fake(x, MOTION_NOTIFY_EVENT, 0, x.root, target.0, target.1) {
                warp(x, origin);
                return Err(e);
            }
        }
        if !aborted && cursor_pos(x) != Some(origin) {
            warp(x, origin);
        }
        Ok(PathOutcome {
            elapsed_ms: started.elapsed().as_millis() as u32,
            aborted,
        })
    }
}

fn cursor_pos(x: &X) -> Option<(i32, i32)> {
    let r = x.conn.query_pointer(x.root).ok()?.reply().ok()?;
    Some((r.root_x as i32, r.root_y as i32))
}

/// Put the cursor back without generating input (like `SetCursorPos`).
fn warp(x: &X, (px, py): (i32, i32)) {
    if let Ok(c) = x
        .conn
        .warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, px as i16, py as i16)
    {
        let _ = c.check();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn contains(self, (px, py): (i32, i32)) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }

    fn clamp(self, (px, py): (i32, i32)) -> (i32, i32) {
        (
            px.clamp(self.x, self.x + self.w - 1),
            py.clamp(self.y, self.y + self.h - 1),
        )
    }
}

/// The whole root window: every monitor together.
fn desk(x: &X) -> Rect {
    let (w, h) = x
        .conn
        .get_geometry(x.root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map_or((2, 2), |g| (g.width as i32, g.height as i32));
    Rect {
        x: 0,
        y: 0,
        w: w.max(2),
        h: h.max(2),
    }
}

/// The monitor under the cursor (RandR 1.5), so a path never spills onto the next screen.
fn monitor_at(x: &X, p: (i32, i32)) -> Option<Rect> {
    let reply = x.conn.randr_get_monitors(x.root, true).ok()?.reply().ok()?;
    reply
        .monitors
        .iter()
        .map(|m| Rect {
            x: m.x as i32,
            y: m.y as i32,
            w: (m.width as i32).max(1),
            h: (m.height as i32).max(1),
        })
        .find(|r| r.contains(p))
}

/// The keycode that types `keysym`. If the layout has none (F13-F24 usually have none), map the
/// highest unused keycode to it, as xdotool does. Any keycode resets the idle clock; the mapping
/// only makes the key read as the one chosen.
fn keycode_for(x: &X, keysym: u32) -> Result<u8> {
    let setup = x.conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = x
        .conn
        .get_keyboard_mapping(min, max - min + 1)
        .map_err(err)?
        .reply()
        .map_err(err)?;
    let per = map.keysyms_per_keycode as usize;
    if per == 0 {
        return Err(PlatformError("empty keyboard mapping".into()));
    }
    let rows: Vec<&[u32]> = map.keysyms.chunks(per).collect();
    if let Some(i) = rows.iter().position(|r| r.contains(&keysym)) {
        return Ok(min + i as u8);
    }
    let i = rows
        .iter()
        .rposition(|r| r.iter().all(|&k| k == 0))
        .ok_or_else(|| PlatformError("no free keycode to map the key to".into()))?;
    let code = min + i as u8;
    x.conn
        .change_keyboard_mapping(1, code, per as u8, &vec![keysym; per])
        .map_err(err)?
        .check()
        .map_err(err)?;
    tracing::info!("mapped keysym {keysym:#x} to spare keycode {code}");
    Ok(code)
}

/// Windows virtual-key code (what the settings store) → X keysym.
fn vk_to_keysym(vk: u16) -> Option<u32> {
    Some(match vk {
        0x70..=0x87 => 0xFFBE + (vk as u32 - 0x70), // F1..F24
        0x41..=0x5A => 0x61 + (vk as u32 - 0x41),   // A..Z → a..z
        0x30..=0x39 => vk as u32,                   // 0..9
        0x20 => 0x20,                               // space
        0x10 => 0xFFE1,                             // shift
        0x11 => 0xFFE3,                             // control
        0x12 => 0xFFE9,                             // alt
        0x14 => 0xFFE5,                             // caps lock
        0x90 => 0xFF7F,                             // num lock
        0x91 => 0xFF14,                             // scroll lock
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f15_is_xk_f15() {
        assert_eq!(vk_to_keysym(0x7E), Some(0xFFCC));
        assert_eq!(vk_to_keysym(0x70), Some(0xFFBE));
        assert_eq!(vk_to_keysym(0x87), Some(0xFFD5));
    }

    #[test]
    fn letters_are_lower_case_keysyms() {
        assert_eq!(vk_to_keysym(0x41), Some(0x61));
        assert_eq!(vk_to_keysym(0x01), None);
    }

    #[test]
    fn a_path_stays_on_its_monitor() {
        let m = Rect {
            x: 1920,
            y: 0,
            w: 1280,
            h: 1024,
        };
        assert_eq!(m.clamp((1900, -5)), (1920, 0));
        assert_eq!(m.clamp((4000, 2000)), (3199, 1023));
        assert!(m.contains((1920, 0)) && !m.contains((3200, 0)));
    }
}
