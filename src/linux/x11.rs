//! Shared X11 plumbing for the Linux backend: connection, atoms, window
//! properties, monitors, keysyms and the name-tag font.
//!
//! Everything speaks the X11 protocol directly through `x11rb` (pure
//! Rust, no libX11): XTest for input, RandR for monitors, Shape for the
//! click-through cursor. Wayland sessions are reached only through
//! XWayland, which confines input and capture to X11 clients.

#![allow(
    clippy::doc_markdown,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::case_sensitive_file_extension_comparisons
)]

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

use crate::cursor::paint::Label;

/// A fresh connection to `$DISPLAY` plus its root window.
pub fn connect() -> Result<(RustConnection, Window), String> {
    let (conn, screen) = x11rb::connect(None).map_err(|e| {
        format!("cannot reach the X11 display (is DISPLAY set? Wayland-only sessions are not supported): {e}")
    })?;
    let root = conn
        .setup()
        .roots
        .get(screen)
        .map(|s| s.root)
        .ok_or_else(|| String::from("the X11 display has no screen"))?;
    Ok((conn, root))
}

pub fn atom(conn: &RustConnection, name: &str) -> Result<Atom, String> {
    conn.intern_atom(false, name.as_bytes())
        .map_err(|e| e.to_string())?
        .reply()
        .map(|r| r.atom)
        .map_err(|e| e.to_string())
}

/// 32-bit values of a property (`WINDOW`, `CARDINAL`, `ATOM` lists).
pub fn prop_u32(conn: &RustConnection, win: Window, name: &str, kind: AtomEnum) -> Vec<u32> {
    let Ok(prop) = atom(conn, name) else {
        return Vec::new();
    };
    conn.get_property(false, win, prop, kind, 0, 4096)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(Iterator::collect))
        .unwrap_or_default()
}

/// A window title: `_NET_WM_NAME` (UTF-8), else `WM_NAME`.
pub fn title(conn: &RustConnection, win: Window) -> String {
    let utf8 = atom(conn, "UTF8_STRING").unwrap_or(0);
    for (name, kind) in [("_NET_WM_NAME", utf8), ("WM_NAME", AtomEnum::STRING.into())] {
        let Ok(prop) = atom(conn, name) else { continue };
        if let Some(r) = conn
            .get_property(false, win, prop, kind, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
            && !r.value.is_empty()
        {
            return String::from_utf8_lossy(&r.value).into_owned();
        }
    }
    String::new()
}

/// One rectangle per monitor (RandR), or the whole root as a fallback.
pub fn monitors(conn: &RustConnection, root: Window) -> Vec<(i32, i32, i32, i32)> {
    let from_randr: Vec<_> = conn
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| {
            r.monitors
                .iter()
                .map(|m| {
                    (
                        i32::from(m.x),
                        i32::from(m.y),
                        i32::from(m.width),
                        i32::from(m.height),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if !from_randr.is_empty() {
        return from_randr;
    }
    conn.get_geometry(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|g| vec![(0, 0, i32::from(g.width), i32::from(g.height))])
        .unwrap_or_default()
}

/// The keysym typed by a character (X11 Unicode keysym convention).
#[must_use]
pub fn char_keysym(c: char) -> u32 {
    match c {
        '\n' => 0xff0d, // Return
        '\t' => 0xff09, // Tab
        c if (' '..='~').contains(&c) || ('\u{a0}'..='\u{ff}').contains(&c) => c as u32,
        c => 0x0100_0000 | c as u32,
    }
}

/// Grayscale coverage of `text` at `px` pixels (shared rasterizer).
pub fn label(text: &str, px: f32) -> Option<Label> {
    crate::raster::label(text, px)
}

/// Display scale from the usual toolkit variables (1.0 by default).
#[must_use]
pub fn scale() -> f32 {
    ["GDK_SCALE", "QT_SCALE_FACTOR"]
        .iter()
        .find_map(|v| std::env::var(v).ok()?.parse::<f32>().ok())
        .filter(|s| (0.5..=4.0).contains(s))
        .unwrap_or(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_map_to_x11_keysyms() {
        assert_eq!(char_keysym('a'), 0x61);
        assert_eq!(char_keysym('é'), 0xe9);
        assert_eq!(char_keysym('\n'), 0xff0d);
        assert_eq!(char_keysym('€'), 0x0100_20ac);
        assert_eq!(char_keysym('日'), 0x0100_65e5);
    }
}
