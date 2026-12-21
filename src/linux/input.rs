//! Linux (X11) input backend with the same contract as the Windows one.
//!
//! * Input goes through XTest: real pointer and keyboard events, like
//!   `SendInput`. X11 has no reliable background delivery (synthetic
//!   `XSendEvent` events are flagged and refused by most toolkits), so
//!   `window` / `background` targets map to screen coordinates (and, for
//!   keys, activate the window first) and report `backend: "input"`.
//! * The user's pointer is put back after pointer actions, like on
//!   Windows (`preserve_pointer`); a hover (`move_mouse`) keeps it moved.
//! * Every step re-checks the grant; actions are refused while the user
//!   holds a modifier or a mouse button; held keys and buttons are
//!   released on every exit path.
//! * Text is typed character by character: a keysym missing from the
//!   current layout is mapped onto a spare keycode for the duration of
//!   the text, then the mapping is restored.
//! * `elements` (accessibility trees) is not available on Linux yet.

#![allow(clippy::doc_markdown)]

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ClientMessageEvent, ConnectionExt as _,
    EventMask, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, KeyButMask, MOTION_NOTIFY_EVENT, MapState,
    Window as XWindow,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::linux::x11;

const ACTION_BUDGET: Duration = Duration::from_secs(5);
const DRAG_BUDGET: Duration = Duration::from_secs(10);
const TEXT_BUDGET: Duration = Duration::from_secs(30);
const DRAG_STEP_MS: u64 = 12;
const DOUBLE_CLICK_GAP_MS: u64 = 40;
const MAX_SCROLL: i32 = 120;

/// A visible top-level application window (same shape as on Windows).
#[derive(Clone, Debug, serde::Serialize)]
pub struct Window {
    /// `x11:<window>:<pid>`.
    pub id: String,
    pub title: String,
    /// Executable of the owning process, when known.
    pub app: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub focused: bool,
}

/// One input action (same contract as on Windows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Move(i32, i32),
    Click(i32, i32, String),
    Drag(i32, i32, i32, i32),
    Scroll(i32, i32, i32),
    Text(String),
    Key(String),
}

/// Where a targeted action goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageTarget {
    /// A window id from [`windows`]; pointer coordinates are relative.
    Window(String),
    /// A screen point.
    Point(i32, i32),
}

/// What a performed action reports back: the delivery backend plus
/// descriptive fields so the caller can verify where it landed. Only
/// the window title of a `window` target is known on Linux; the field
/// set matches the Windows backend (issue #24).
#[derive(Debug)]
pub struct Outcome {
    /// `input` for synthesized events.
    pub backend: &'static str,
    /// Title of the window the action targeted, when known.
    pub window: Option<String>,
    /// Unused on Linux (no element trees yet).
    pub element: Option<String>,
}

/// The [`Outcome`] every synthesized action reports on this backend:
/// `input`, with no receiving-window or element detail.
fn input_outcome() -> Outcome {
    Outcome {
        backend: "input",
        window: None,
        element: None,
    }
}

/// Accessibility trees are not available on Linux yet.
pub mod elements {
    use super::MessageTarget;

    pub enum ElementRoot {
        Window(String),
        Point(i32, i32),
        Screen,
    }

    #[must_use]
    pub fn key(window: Option<&str>, x: Option<i64>, y: Option<i64>) -> String {
        match (window, x, y) {
            (Some(w), _, _) => w.to_owned(),
            (None, Some(x), Some(y)) => format!("point:{x},{y}"),
            _ => "screen".to_owned(),
        }
    }

    const UNSUPPORTED: &str = "UNSUPPORTED_ON_PLATFORM: element trees are not available on Linux yet; use screenshot and coordinates";

    /// Same selector type as the Windows backend (`click` accepts a #N
    /// index or a name substring); never reaches a real dump here.
    #[derive(Clone, Copy)]
    pub enum Selector<'a> {
        Index(u64),
        Name(&'a str),
    }

    pub fn dump(_root: &ElementRoot, _key: &str) -> Result<String, String> {
        Err(UNSUPPORTED.to_owned())
    }

    pub fn resolve_item(
        _key: &str,
        _sel: Selector<'_>,
    ) -> Result<(MessageTarget, i32, i32), String> {
        Err(UNSUPPORTED.to_owned())
    }
}

/// No-op on Linux (X11 coordinates are already physical pixels).
pub fn init_dpi() {}

// ---- windows ------------------------------------------------------------

fn pid_of(conn: &RustConnection, win: XWindow) -> Option<u32> {
    x11::prop_u32(conn, win, "_NET_WM_PID", AtomEnum::CARDINAL)
        .first()
        .copied()
}

fn describe(conn: &RustConnection, root: XWindow, win: XWindow, active: XWindow) -> Option<Window> {
    let attrs = conn.get_window_attributes(win).ok()?.reply().ok()?;
    if attrs.map_state != MapState::VIEWABLE {
        return None;
    }
    let title = x11::title(conn, win);
    if title.trim().is_empty() {
        return None;
    }
    let pid = pid_of(conn, win).unwrap_or(0);
    if pid == std::process::id() {
        return None;
    }
    let geo = conn.get_geometry(win).ok()?.reply().ok()?;
    let origin = conn
        .translate_coordinates(win, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    let app = std::fs::read_link(format!("/proc/{pid}/exe"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    Some(Window {
        id: format!("x11:{win:#x}:{pid}"),
        title,
        app,
        x: i32::from(origin.dst_x),
        y: i32::from(origin.dst_y),
        width: i32::from(geo.width),
        height: i32::from(geo.height),
        focused: win == active,
    })
}

/// Visible application windows, from the window manager's client list.
#[must_use]
pub fn windows() -> Vec<Window> {
    let Ok((conn, root)) = x11::connect() else {
        return Vec::new();
    };
    let active = x11::prop_u32(&conn, root, "_NET_ACTIVE_WINDOW", AtomEnum::WINDOW)
        .first()
        .copied()
        .unwrap_or(0);
    let mut list: Vec<XWindow> =
        x11::prop_u32(&conn, root, "_NET_CLIENT_LIST_STACKING", AtomEnum::WINDOW);
    if list.is_empty() {
        list = x11::prop_u32(&conn, root, "_NET_CLIENT_LIST", AtomEnum::WINDOW);
    } else {
        // Stacking order is bottom-to-top; report topmost first.
        list.reverse();
    }
    list.into_iter()
        .filter_map(|w| describe(&conn, root, w, active))
        .collect()
}

fn parse_id(id: &str) -> Result<(XWindow, u32), String> {
    let rest = id
        .strip_prefix("x11:0x")
        .ok_or_else(|| format!("`{id}` is not a window id from `windows`"))?;
    let (win, pid) = rest
        .split_once(':')
        .ok_or_else(|| format!("`{id}` is not a window id from `windows`"))?;
    let win = u32::from_str_radix(win, 16).map_err(|_| format!("bad window id `{id}`"))?;
    let pid = pid.parse().map_err(|_| format!("bad window id `{id}`"))?;
    Ok((win, pid))
}

/// Re-validate a window id and return a fresh snapshot.
pub fn lookup(id: &str) -> Result<Window, String> {
    let (win, pid) = parse_id(id)?;
    windows()
        .into_iter()
        .find(|w| parse_id(&w.id).is_ok_and(|(w2, p2)| w2 == win && p2 == pid))
        .ok_or_else(|| String::from("window no longer exists or is not eligible"))
}

/// The virtual screen and its monitors (same shape as on Windows).
#[must_use]
pub fn desktop_bounds() -> Value {
    let Ok((conn, root)) = x11::connect() else {
        return json!({"x": 0, "y": 0, "width": 0, "height": 0, "monitors": []});
    };
    let mons = x11::monitors(&conn, root);
    let left = mons.iter().map(|m| m.0).min().unwrap_or(0);
    let top = mons.iter().map(|m| m.1).min().unwrap_or(0);
    let right = mons.iter().map(|m| m.0 + m.2).max().unwrap_or(0);
    let bottom = mons.iter().map(|m| m.1 + m.3).max().unwrap_or(0);
    json!({
        "x": left, "y": top, "width": right - left, "height": bottom - top,
        "monitors": mons.iter().map(|m| json!({"x": m.0, "y": m.1, "width": m.2, "height": m.3})).collect::<Vec<_>>(),
    })
}

// ---- keys -----------------------------------------------------------------

/// A parsed chord: modifier keysyms then the key's keysym.
#[derive(Debug, PartialEq, Eq)]
pub struct Chord {
    pub modifiers: Vec<u32>,
    pub key: u32,
}

fn modifier_keysym(name: &str) -> Option<u32> {
    Some(match name {
        "ctrl" | "control" => 0xffe3,
        "shift" => 0xffe1,
        "alt" | "option" => 0xffe9,
        "win" | "super" | "meta" | "cmd" | "windows" => 0xffeb,
        _ => return None,
    })
}

fn named_keysym(name: &str) -> Option<u32> {
    Some(match name {
        "enter" | "return" => 0xff0d,
        "tab" => 0xff09,
        "escape" | "esc" => 0xff1b,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "insert" | "ins" => 0xff63,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" | "pgup" => 0xff55,
        "pagedown" | "pgdn" => 0xff56,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "space" => 0x20,
        "menu" | "apps" => 0xff67,
        "printscreen" | "prtsc" => 0xff61,
        "capslock" => 0xffe5,
        "numlock" => 0xff7f,
        "scrolllock" => 0xff14,
        "pause" => 0xff13,
        "plus" => 0x2b,
        "minus" => 0x2d,
        _ => {
            if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u32>().ok())
                && (1..=24).contains(&n)
            {
                return Some(0xffbe + n - 1);
            }
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_graphic() => c.to_ascii_lowercase() as u32,
                _ => return None,
            }
        }
    })
}

/// Parse `ctrl+shift+s`-style chords (same grammar as on Windows).
pub fn parse_key(spec: &str) -> Result<Chord, String> {
    let spec = spec.trim().to_ascii_lowercase();
    if spec.is_empty() {
        return Err(String::from("empty key"));
    }
    // `ctrl++` means ctrl and the plus key.
    let parts: Vec<String> = if let Some(head) = spec.strip_suffix("++") {
        head.split('+')
            .map(str::to_owned)
            .chain(Some("+".into()))
            .collect()
    } else {
        spec.split('+').map(str::to_owned).collect()
    };
    let (last, mods) = parts.split_last().ok_or("empty key")?;
    let mut modifiers = Vec::new();
    for m in mods {
        let ks = modifier_keysym(m).ok_or_else(|| format!("unknown modifier `{m}`"))?;
        if modifiers.contains(&ks) {
            return Err(format!("modifier `{m}` repeated"));
        }
        modifiers.push(ks);
    }
    let key = modifier_keysym(last)
        .or_else(|| named_keysym(last))
        .ok_or_else(|| format!("unknown key `{last}`"))?;
    let reserved = key == 0xffc7 // F10
        && modifiers.contains(&0xffe3)
        && modifiers.contains(&0xffe9);
    if reserved {
        return Err(String::from(
            "ctrl+alt+f10 is reserved for the PixPilot emergency stop",
        ));
    }
    Ok(Chord { modifiers, key })
}

/// Validate a chord without sending it (shared with the MCP parser).
pub fn validate_desktop_key(key: &str) -> Result<(), String> {
    parse_key(key).map(|_| ())
}

/// The keyboard mapping, to find keycodes for keysyms.
struct Keymap {
    min: u8,
    per: usize,
    syms: Vec<u32>,
}

impl Keymap {
    fn load(conn: &RustConnection) -> Result<Self, String> {
        let setup = conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let r = conn
            .get_keyboard_mapping(min, max - min + 1)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            min,
            per: usize::from(r.keysyms_per_keycode),
            syms: r.keysyms,
        })
    }

    /// Keycode plus whether Shift is needed.
    fn find(&self, ks: u32) -> Option<(u8, bool)> {
        if self.per == 0 {
            return None;
        }
        self.syms.chunks(self.per).enumerate().find_map(|(i, row)| {
            let code = u8::try_from(usize::from(self.min) + i).ok()?;
            if row.first() == Some(&ks) {
                Some((code, false))
            } else if row.get(1) == Some(&ks) {
                Some((code, true))
            } else {
                None
            }
        })
    }

    /// A keycode with no keysym at all, safe to borrow.
    fn spare(&self) -> Option<u8> {
        if self.per == 0 {
            return None;
        }
        self.syms
            .chunks(self.per)
            .enumerate()
            .rev()
            .find(|(_, row)| row.iter().all(|&s| s == 0))
            .and_then(|(i, _)| u8::try_from(usize::from(self.min) + i).ok())
    }
}

// ---- guarded injection ---------------------------------------------------------

struct Session<'a> {
    conn: RustConnection,
    root: XWindow,
    authorized: &'a dyn Fn() -> bool,
    deadline: Instant,
    /// Keys/buttons pressed and not yet released: (event type, detail).
    held: Vec<(u8, u8)>,
    /// The user's pointer, put back on drop.
    home: Option<(i16, i16)>,
    /// A borrowed keycode to clear on drop.
    remapped: Option<(u8, usize)>,
}

impl<'a> Session<'a> {
    fn begin(
        authorized: &'a dyn Fn() -> bool,
        budget: Duration,
        pointer: bool,
    ) -> Result<Self, String> {
        let (conn, root) = x11::connect()?;
        let s = Self {
            conn,
            root,
            authorized,
            deadline: Instant::now() + budget,
            held: Vec::new(),
            home: None,
            remapped: None,
        };
        s.check()?;
        let p = s.pointer()?;
        let mods = KeyButMask::SHIFT | KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4;
        if u16::from(p.mask) & u16::from(mods) != 0 {
            return Err(String::from("a modifier key is currently held"));
        }
        let buttons = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3;
        if pointer && u16::from(p.mask) & u16::from(buttons) != 0 {
            return Err(String::from("a mouse button is currently held"));
        }
        Ok(s)
    }

    fn pointer(&self) -> Result<x11rb::protocol::xproto::QueryPointerReply, String> {
        self.conn
            .query_pointer(self.root)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())
    }

    /// Remember the user's pointer to put it back when done.
    fn keep_home(&mut self) {
        if crate::cursor::preserve_pointer()
            && let Ok(p) = self.pointer()
        {
            self.home = Some((p.root_x, p.root_y));
        }
    }

    fn check(&self) -> Result<(), String> {
        if !(self.authorized)() {
            return Err(String::from("authorization was revoked"));
        }
        if Instant::now() >= self.deadline {
            return Err(String::from("action budget elapsed"));
        }
        Ok(())
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<(), String> {
        self.conn
            .xtest_fake_input(kind, detail, 0, self.root, x, y, 0)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Wait until the server processed everything sent so far.
    fn sync(&self) -> Result<(), String> {
        self.conn
            .get_input_focus()
            .map_err(|e| e.to_string())?
            .reply()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn move_to(&self, x: i32, y: i32) -> Result<(), String> {
        let (x, y) = clamp_point(x, y)?;
        self.fake(MOTION_NOTIFY_EVENT, 0, x, y)
    }

    fn press(&mut self, kind: u8, detail: u8) -> Result<(), String> {
        self.fake(kind, detail, 0, 0)?;
        let release = if kind == KEY_PRESS_EVENT {
            KEY_RELEASE_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        self.held.push((release, detail));
        Ok(())
    }

    fn release_last(&mut self) -> Result<(), String> {
        if let Some((kind, detail)) = self.held.pop() {
            self.fake(kind, detail, 0, 0)?;
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), String> {
        while !self.held.is_empty() {
            self.release_last()?;
        }
        Ok(())
    }

    fn tap_key(&mut self, map: &Keymap, ks: u32) -> Result<(), String> {
        let (code, shift) = match map.find(ks) {
            Some(found) => found,
            None => (self.borrow_keycode(map, ks)?, false),
        };
        let shift_code = if shift {
            Some(
                map.find(0xffe1)
                    .ok_or("no Shift key in the keyboard map")?
                    .0,
            )
        } else {
            None
        };
        if let Some(sc) = shift_code {
            self.press(KEY_PRESS_EVENT, sc)?;
        }
        self.press(KEY_PRESS_EVENT, code)?;
        self.release_last()?;
        if shift_code.is_some() {
            self.release_last()?;
        }
        Ok(())
    }

    /// Map `ks` onto a spare keycode (restored on drop).
    fn borrow_keycode(&mut self, map: &Keymap, ks: u32) -> Result<u8, String> {
        let code = map
            .spare()
            .ok_or("no spare keycode to type this character")?;
        self.sync()?;
        if self.remapped.is_some() {
            // Let clients consume the previous borrowed key with its
            // mapping before it changes.
            std::thread::sleep(Duration::from_millis(40));
        }
        let per = map.per.max(1);
        self.conn
            .change_keyboard_mapping(1, code, u8::try_from(per).unwrap_or(1), &vec![ks; per])
            .map_err(|e| e.to_string())?;
        self.sync()?;
        // Clients refresh their keymap on MappingNotify.
        std::thread::sleep(Duration::from_millis(40));
        self.remapped = Some((code, per));
        Ok(code)
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let _ = self.release_all();
        if let Some((x, y)) = self.home.take() {
            let _ = self.fake(MOTION_NOTIFY_EVENT, 0, x, y);
        }
        let _ = self.sync();
        if let Some((code, per)) = self.remapped.take() {
            let _ = self.conn.change_keyboard_mapping(
                1,
                code,
                u8::try_from(per).unwrap_or(1),
                &vec![0; per],
            );
        }
        let _ = self.conn.flush();
    }
}

fn clamp_point(x: i32, y: i32) -> Result<(i16, i16), String> {
    Ok((
        i16::try_from(x).map_err(|_| format!("x {x} is off the screen"))?,
        i16::try_from(y).map_err(|_| format!("y {y} is off the screen"))?,
    ))
}

fn button_of(name: &str) -> Result<(u8, bool), String> {
    match name {
        "left" => Ok((1, false)),
        "middle" => Ok((2, false)),
        "right" => Ok((3, false)),
        "double" => Ok((1, true)),
        other => Err(format!("unknown button `{other}`")),
    }
}

fn point_on_screen(x: i32, y: i32) -> Result<(), String> {
    let (conn, root) = x11::connect()?;
    let on = x11::monitors(&conn, root)
        .iter()
        .any(|&(mx, my, mw, mh)| x >= mx && y >= my && x < mx + mw && y < my + mh);
    if on {
        Ok(())
    } else {
        Err(format!("point ({x}, {y}) is not on any monitor"))
    }
}

/// Full-desktop action with real input (the X11 equivalent of
/// `SendInput`): absolute screen coordinates.
#[allow(clippy::needless_pass_by_value)] // same signature as on Windows
pub fn perform_desktop(action: Action, authorized: &dyn Fn() -> bool) -> Result<Outcome, String> {
    if crate::linux::portal::active() {
        return perform_portal(&action, authorized).map(|()| input_outcome());
    }
    match &action {
        Action::Move(x, y) => {
            point_on_screen(*x, *y)?;
            let s = Session::begin(authorized, ACTION_BUDGET, true)?;
            s.move_to(*x, *y)?;
            s.sync()
        }
        Action::Click(x, y, button) => {
            point_on_screen(*x, *y)?;
            let (detail, double) = button_of(button)?;
            let mut s = Session::begin(authorized, ACTION_BUDGET, true)?;
            s.keep_home();
            s.move_to(*x, *y)?;
            for i in 0..=u8::from(double) {
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(DOUBLE_CLICK_GAP_MS));
                }
                s.check()?;
                s.press(BUTTON_PRESS_EVENT, detail)?;
                s.release_last()?;
            }
            s.sync()
        }
        Action::Drag(x1, y1, x2, y2) => {
            point_on_screen(*x1, *y1)?;
            point_on_screen(*x2, *y2)?;
            let mut s = Session::begin(authorized, DRAG_BUDGET, true)?;
            s.keep_home();
            s.move_to(*x1, *y1)?;
            s.press(BUTTON_PRESS_EVENT, 1)?;
            let dist = f64::from((x2 - x1).abs().max((y2 - y1).abs()));
            // Bounded step count: 2..=60.
            #[allow(clippy::cast_possible_truncation)]
            let steps = ((dist / 20.0).ceil() as i32).clamp(2, 60);
            for i in 1..=steps {
                std::thread::sleep(Duration::from_millis(DRAG_STEP_MS));
                s.check()?;
                s.move_to(x1 + (x2 - x1) * i / steps, y1 + (y2 - y1) * i / steps)?;
            }
            s.release_last()?;
            s.sync()
        }
        Action::Scroll(x, y, steps) => {
            point_on_screen(*x, *y)?;
            if *steps == 0 || steps.abs() > MAX_SCROLL * 10 {
                return Err(format!("invalid scroll step count {steps}"));
            }
            let mut s = Session::begin(authorized, ACTION_BUDGET, true)?;
            s.keep_home();
            s.move_to(*x, *y)?;
            // Buttons 4/5 are the wheel: up / down.
            let detail = if *steps > 0 { 4 } else { 5 };
            for _ in 0..steps.unsigned_abs() {
                s.check()?;
                s.press(BUTTON_PRESS_EVENT, detail)?;
                s.release_last()?;
            }
            s.sync()
        }
        Action::Text(text) => {
            if text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t' && c != '\r')
            {
                return Err(String::from("text contains control characters"));
            }
            let mut s = Session::begin(authorized, TEXT_BUDGET, false)?;
            let map = Keymap::load(&s.conn)?;
            for c in text.chars().filter(|&c| c != '\r') {
                s.check()?;
                s.tap_key(&map, x11::char_keysym(c))?;
            }
            s.sync()
        }
        Action::Key(spec) => {
            let chord = parse_key(spec)?;
            let mut s = Session::begin(authorized, ACTION_BUDGET, false)?;
            let map = Keymap::load(&s.conn)?;
            let code = |ks: u32| {
                map.find(ks)
                    .map(|f| f.0)
                    .ok_or_else(|| format!("key {ks:#x} is not on this keyboard layout"))
            };
            for &m in &chord.modifiers {
                s.check()?;
                s.press(KEY_PRESS_EVENT, code(m)?)?;
            }
            s.check()?;
            s.press(KEY_PRESS_EVENT, code(chord.key)?)?;
            s.release_all()?;
            s.sync()
        }
    }
    .map(|()| input_outcome())
}

/// Wayland: the same actions through the RemoteDesktop portal. The
/// pointer cannot be read back on Wayland, so it stays where the action
/// left it, and held modifiers cannot be detected beforehand.
fn perform_portal(action: &Action, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    use crate::linux::portal::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, Injector};
    match action {
        Action::Move(x, y) => Injector::begin(authorized, ACTION_BUDGET)?.motion(*x, *y),
        Action::Click(x, y, button) => {
            let (detail, double) = button_of(button)?;
            let code = match detail {
                1 => BTN_LEFT,
                2 => BTN_MIDDLE,
                _ => BTN_RIGHT,
            };
            let mut s = Injector::begin(authorized, ACTION_BUDGET)?;
            s.motion(*x, *y)?;
            for i in 0..=u8::from(double) {
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(DOUBLE_CLICK_GAP_MS));
                }
                s.press(Event::Button(code, true))?;
                s.release_last()?;
            }
            Ok(())
        }
        Action::Drag(x1, y1, x2, y2) => {
            let mut s = Injector::begin(authorized, DRAG_BUDGET)?;
            s.motion(*x1, *y1)?;
            s.press(Event::Button(BTN_LEFT, true))?;
            let dist = f64::from((x2 - x1).abs().max((y2 - y1).abs()));
            // Bounded step count: 2..=60.
            #[allow(clippy::cast_possible_truncation)]
            let steps = ((dist / 20.0).ceil() as i32).clamp(2, 60);
            for i in 1..=steps {
                std::thread::sleep(Duration::from_millis(DRAG_STEP_MS));
                s.motion(x1 + (x2 - x1) * i / steps, y1 + (y2 - y1) * i / steps)?;
            }
            s.release_last()
        }
        Action::Scroll(x, y, steps) => {
            if *steps == 0 || steps.abs() > MAX_SCROLL * 10 {
                return Err(format!("invalid scroll step count {steps}"));
            }
            let s = Injector::begin(authorized, ACTION_BUDGET)?;
            s.motion(*x, *y)?;
            for _ in 0..steps.unsigned_abs() {
                s.scroll(steps.signum())?;
            }
            Ok(())
        }
        Action::Text(text) => {
            if text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t' && c != '\r')
            {
                return Err(String::from("text contains control characters"));
            }
            let mut s = Injector::begin(authorized, TEXT_BUDGET)?;
            for c in text.chars().filter(|&c| c != '\r') {
                s.press(Event::Key(x11::char_keysym(c), true))?;
                s.release_last()?;
            }
            Ok(())
        }
        Action::Key(spec) => {
            let chord = parse_key(spec)?;
            let mut s = Injector::begin(authorized, ACTION_BUDGET)?;
            for &m in &chord.modifiers {
                s.press(Event::Key(m, true))?;
            }
            s.press(Event::Key(chord.key, true))?;
            s.release_all()
        }
    }
}

/// Ask the window manager to activate `win` (keyboard focus).
fn activate(win: XWindow) -> Result<(), String> {
    let (conn, root) = x11::connect()?;
    let kind = x11::atom(&conn, "_NET_ACTIVE_WINDOW")?;
    // Source 2 = pager/tool: an explicit, user-authorized request.
    let ev = ClientMessageEvent::new(32, win, kind, [2u32, 0, 0, 0, 0]);
    conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    )
    .map_err(|e| e.to_string())?;
    conn.sync().map_err(|e| e.to_string())?;
    std::thread::sleep(Duration::from_millis(60));
    Ok(())
}

/// `window` / `background` targets on X11: mapped to screen
/// coordinates and delivered with real input (see the module docs).
pub fn perform_message(
    target: &MessageTarget,
    action: &Action,
    authorized: &dyn Fn() -> bool,
) -> Result<Outcome, String> {
    let (dx, dy, win, title) = match target {
        MessageTarget::Point(..) => (0, 0, None, None),
        MessageTarget::Window(id) => {
            let w = lookup(id)?;
            (w.x, w.y, Some(parse_id(&w.id)?.0), Some(w.title))
        }
    };
    let shifted = match action.clone() {
        Action::Move(x, y) => Action::Move(x + dx, y + dy),
        Action::Click(x, y, b) => Action::Click(x + dx, y + dy, b),
        Action::Drag(a, b, c, d) => Action::Drag(a + dx, b + dy, c + dx, d + dy),
        Action::Scroll(x, y, n) => Action::Scroll(x + dx, y + dy, n),
        keys @ (Action::Text(_) | Action::Key(_)) => {
            if let Some(w) = win {
                activate(w)?;
            }
            keys
        }
    };
    perform_desktop(shifted, authorized).map(|mut o| {
        o.window = title;
        o
    })
}

/// A per-window grant: same as a `window` target.
#[allow(clippy::needless_pass_by_value)] // same signature as on Windows
pub fn perform(id: &str, action: Action, authorized: &dyn Fn() -> bool) -> Result<Outcome, String> {
    perform_message(&MessageTarget::Window(id.to_owned()), &action, authorized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords_parse_like_on_windows() {
        let c = parse_key("ctrl+shift+s").expect("chord");
        assert_eq!(c.modifiers, vec![0xffe3, 0xffe1]);
        assert_eq!(c.key, u32::from(b's'));
        assert_eq!(parse_key("Enter").expect("enter").key, 0xff0d);
        assert_eq!(parse_key("f5").expect("f5").key, 0xffc2);
        assert_eq!(parse_key("win+e").expect("win+e").modifiers, vec![0xffeb]);
        assert_eq!(parse_key("ctrl++").expect("ctrl plus").key, u32::from(b'+'));
        assert_eq!(parse_key("shift").expect("lone modifier").key, 0xffe1);
    }

    #[test]
    fn emergency_stop_and_bad_chords_are_refused() {
        assert!(parse_key("ctrl+alt+f10").is_err());
        assert!(parse_key("alt+ctrl+F10").is_err());
        assert!(parse_key("").is_err());
        assert!(parse_key("hyper+x").is_err());
        assert!(parse_key("ctrl+ctrl+x").is_err());
        assert!(parse_key("f25").is_err());
    }

    #[test]
    fn window_ids_round_trip() {
        assert_eq!(parse_id("x11:0x3a00007:4242"), Ok((0x03a0_0007, 4242)));
        assert!(parse_id("0x1").is_err());
        assert!(parse_id("x11:0xzz:1").is_err());
    }

    #[test]
    fn keymap_finds_plain_and_shifted_keysyms_and_spares() {
        let map = Keymap {
            min: 8,
            per: 2,
            syms: vec![0x61, 0x41, 0, 0, 0x31, 0x21],
        };
        assert_eq!(map.find(0x61), Some((8, false)));
        assert_eq!(map.find(0x21), Some((10, true)));
        assert_eq!(map.find(0xe9), None);
        assert_eq!(map.spare(), Some(9));
    }

    #[test]
    fn buttons_are_validated() {
        assert_eq!(button_of("double"), Ok((1, true)));
        assert!(button_of("side").is_err());
    }
}
