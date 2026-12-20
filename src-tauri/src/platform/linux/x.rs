//! The one X11 connection the backend shares. `RustConnection` is `Sync`, so the scheduler, the
//! sampler and the input thread can all use it.

use std::sync::OnceLock;

use x11rb::connection::Connection;
use x11rb::protocol::screensaver::ConnectionExt as _;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

pub struct X {
    pub conn: RustConnection,
    pub root: Window,
}

/// The connection, or `None` on Wayland or with no display.
pub fn get() -> Option<&'static X> {
    static CONN: OnceLock<Option<X>> = OnceLock::new();
    CONN.get_or_init(connect).as_ref()
}

fn connect() -> Option<X> {
    if is_wayland() {
        // XWayland would answer, but it only sees X clients: its idle clock and its input are not
        // the session's. Better to report nothing than something wrong.
        tracing::info!("Wayland session: mouse movement and idle time are unavailable");
        return None;
    }
    match x11rb::connect(None) {
        Ok((conn, screen)) => {
            let root = conn.setup().roots[screen].root;
            Some(X { conn, root })
        }
        Err(e) => {
            tracing::warn!("no X11 display: {e}");
            None
        }
    }
}

fn is_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v.eq_ignore_ascii_case("wayland"))
}

/// Milliseconds since the last input the X server saw (MIT-SCREEN-SAVER), synthetic input
/// included, which is what the self-injection filter needs.
pub fn idle_ms() -> Option<u32> {
    let x = get()?;
    let info = x.conn.screensaver_query_info(x.root).ok()?.reply().ok()?;
    Some(info.ms_since_user_input)
}

/// An existing atom, or `None` if the server has never heard of it.
pub fn atom(x: &X, name: &str) -> Option<Atom> {
    let a = x
        .conn
        .intern_atom(true, name.as_bytes())
        .ok()?
        .reply()
        .ok()?
        .atom;
    (a != x11rb::NONE).then_some(a)
}

/// The 32-bit values of a window property.
pub fn prop32(x: &X, window: Window, prop: Atom, kind: AtomEnum, len: u32) -> Vec<u32> {
    x.conn
        .get_property(false, window, prop, kind, 0, len)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|v| v.collect()))
        .unwrap_or_default()
}
