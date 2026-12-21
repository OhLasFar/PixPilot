//! macOS input backend with the same contract as the Windows one.
//!
//! * Events are posted with CoreGraphics at the HID level, like
//!   `SendInput`; macOS requires the Accessibility permission for that
//!   (the first action asks, then fails with a clear message until the
//!   user allows it in System Settings).
//! * `window` / `background` targets map to screen coordinates; key
//!   input to a window first brings its app to the front.
//! * The user's pointer is put back after pointer actions when
//!   `preserve_pointer` is on; a hover keeps it moved.
//! * Every step re-checks the grant; actions are refused while the user
//!   holds a modifier or a mouse button; held keys and buttons are
//!   released on every exit path.
//! * Text is typed as Unicode, independently of the keyboard layout.
//! * `elements` (accessibility trees) is not available on macOS yet.

#![allow(clippy::doc_markdown)]

use std::time::{Duration, Instant};

use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use objc2_core_graphics::{CGEventFlags, CGEventType, CGMouseButton};
use serde_json::{Value, json};

use crate::macos::cg;

const ACTION_BUDGET: Duration = Duration::from_secs(5);
const DRAG_BUDGET: Duration = Duration::from_secs(10);
const TEXT_BUDGET: Duration = Duration::from_secs(30);
const DRAG_STEP_MS: u64 = 12;
const DOUBLE_CLICK_GAP_MS: u64 = 40;
const MAX_SCROLL: i32 = 120;

/// A visible application window (same shape as on Windows).
#[derive(Clone, Debug, serde::Serialize)]
pub struct Window {
    /// `mac:<window number>:<pid>`.
    pub id: String,
    pub title: String,
    /// The owning application's name.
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
/// the window title of a `window` target is known on macOS; the field
/// set matches the Windows backend (issue #24).
#[derive(Debug)]
pub struct Outcome {
    /// `input` for synthesized events.
    pub backend: &'static str,
    /// Title of the window the action targeted, when known.
    pub window: Option<String>,
    /// Unused on macOS (no element trees yet).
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

/// Accessibility trees are not available on macOS yet.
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

    const UNSUPPORTED: &str = "UNSUPPORTED_ON_PLATFORM: element trees are not available on macOS yet; use screenshot and coordinates";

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

/// No-op on macOS (CoreGraphics speaks global points).
pub fn init_dpi() {}

// ---- windows ------------------------------------------------------------

/// Visible application windows, front to back. Titles need the Screen
/// Recording permission; without it they come back empty and the app
/// name is used instead.
#[must_use]
pub fn windows() -> Vec<Window> {
    let own = i32::try_from(std::process::id()).unwrap_or(-1);
    let list = cg::windows();
    let front = list.first().map(|w| w.pid);
    list.into_iter()
        .filter(|w| w.pid != own && w.bounds.2 > 1 && w.bounds.3 > 1)
        .map(|w| Window {
            id: format!("mac:{}:{}", w.number, w.pid),
            title: if w.title.is_empty() {
                w.owner.clone()
            } else {
                w.title
            },
            app: w.owner,
            x: w.bounds.0,
            y: w.bounds.1,
            width: w.bounds.2,
            height: w.bounds.3,
            focused: Some(w.pid) == front,
        })
        .collect()
}

fn parse_id(id: &str) -> Result<(u32, i32), String> {
    let bad = || format!("`{id}` is not a window id from `windows`");
    let rest = id.strip_prefix("mac:").ok_or_else(bad)?;
    let (num, pid) = rest.split_once(':').ok_or_else(bad)?;
    Ok((
        num.parse().map_err(|_| bad())?,
        pid.parse().map_err(|_| bad())?,
    ))
}

/// Re-validate a window id and return a fresh snapshot.
pub fn lookup(id: &str) -> Result<Window, String> {
    let wanted = parse_id(id)?;
    windows()
        .into_iter()
        .find(|w| parse_id(&w.id).is_ok_and(|got| got == wanted))
        .ok_or_else(|| String::from("window no longer exists or is not eligible"))
}

/// The virtual screen and its monitors (same shape as on Windows).
#[must_use]
pub fn desktop_bounds() -> Value {
    let mons: Vec<_> = cg::displays().into_iter().map(|(_, r)| r).collect();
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

/// A parsed chord: modifier keys (code + flag), then the key.
#[derive(Debug, PartialEq, Eq)]
pub struct Chord {
    pub modifiers: Vec<(u16, u64)>,
    pub key: u16,
    /// The key needs Shift (e.g. `plus` on the `=` key).
    pub shift: bool,
}

const SHIFT: (u16, u64) = (0x38, CGEventFlags::MaskShift.bits());
const CONTROL: (u16, u64) = (0x3B, CGEventFlags::MaskControl.bits());
const OPTION: (u16, u64) = (0x3A, CGEventFlags::MaskAlternate.bits());
const COMMAND: (u16, u64) = (0x37, CGEventFlags::MaskCommand.bits());

fn modifier(name: &str) -> Option<(u16, u64)> {
    Some(match name {
        "ctrl" | "control" => CONTROL,
        "shift" => SHIFT,
        "alt" | "option" => OPTION,
        // Windows-style chords map Win to Command.
        "cmd" | "command" | "win" | "super" | "meta" | "windows" => COMMAND,
        _ => return None,
    })
}

/// US ANSI virtual key codes (`kVK_*`).
fn char_code(c: char) -> Option<u16> {
    Some(match c {
        'a' => 0x00,
        's' => 0x01,
        'd' => 0x02,
        'f' => 0x03,
        'h' => 0x04,
        'g' => 0x05,
        'z' => 0x06,
        'x' => 0x07,
        'c' => 0x08,
        'v' => 0x09,
        'b' => 0x0B,
        'q' => 0x0C,
        'w' => 0x0D,
        'e' => 0x0E,
        'r' => 0x0F,
        'y' => 0x10,
        't' => 0x11,
        '1' => 0x12,
        '2' => 0x13,
        '3' => 0x14,
        '4' => 0x15,
        '6' => 0x16,
        '5' => 0x17,
        '=' => 0x18,
        '9' => 0x19,
        '7' => 0x1A,
        '-' => 0x1B,
        '8' => 0x1C,
        '0' => 0x1D,
        ']' => 0x1E,
        'o' => 0x1F,
        'u' => 0x20,
        '[' => 0x21,
        'i' => 0x22,
        'p' => 0x23,
        'l' => 0x25,
        'j' => 0x26,
        '\'' => 0x27,
        'k' => 0x28,
        ';' => 0x29,
        '\\' => 0x2A,
        ',' => 0x2B,
        '/' => 0x2C,
        'n' => 0x2D,
        'm' => 0x2E,
        '.' => 0x2F,
        '`' => 0x32,
        _ => return None,
    })
}

const F_KEYS: [u16; 20] = [
    0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F, 0x69, 0x6B, 0x71, 0x6A,
    0x40, 0x4F, 0x50, 0x5A,
];

fn named(name: &str) -> Option<(u16, bool)> {
    Some((
        match name {
            "enter" | "return" => 0x24,
            "tab" => 0x30,
            "escape" | "esc" => 0x35,
            "backspace" => 0x33,
            "delete" | "del" => 0x75,
            "insert" | "ins" | "help" => 0x72,
            "home" => 0x73,
            "end" => 0x77,
            "pageup" | "pgup" => 0x74,
            "pagedown" | "pgdn" => 0x79,
            "left" => 0x7B,
            "right" => 0x7C,
            "down" => 0x7D,
            "up" => 0x7E,
            "space" => 0x31,
            "capslock" => 0x39,
            "minus" => 0x1B,
            "plus" => return Some((0x18, true)),
            _ => {
                if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<usize>().ok())
                    && (1..=20).contains(&n)
                {
                    return Some((F_KEYS[n - 1], false));
                }
                let mut chars = name.chars();
                match (chars.next(), chars.next()) {
                    (Some('+'), None) => return Some((0x18, true)),
                    (Some(c), None) => char_code(c.to_ascii_lowercase())?,
                    _ => return None,
                }
            }
        },
        false,
    ))
}

/// Parse `ctrl+shift+s`-style chords (same grammar as on Windows).
pub fn parse_key(spec: &str) -> Result<Chord, String> {
    let spec = spec.trim().to_ascii_lowercase();
    if spec.is_empty() {
        return Err(String::from("empty key"));
    }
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
        let k = modifier(m).ok_or_else(|| format!("unknown modifier `{m}`"))?;
        if modifiers.contains(&k) {
            return Err(format!("modifier `{m}` repeated"));
        }
        modifiers.push(k);
    }
    let (key, shift) = modifier(last)
        .map(|m| (m.0, false))
        .or_else(|| named(last))
        .ok_or_else(|| format!("unknown key `{last}`"))?;
    if key == 0x6D && modifiers.contains(&CONTROL) && modifiers.contains(&OPTION) {
        return Err(String::from(
            "ctrl+alt+f10 is reserved for the PixPilot emergency stop",
        ));
    }
    Ok(Chord {
        modifiers,
        key,
        shift,
    })
}

/// Validate a chord without sending it (shared with the MCP parser).
pub fn validate_desktop_key(key: &str) -> Result<(), String> {
    parse_key(key).map(|_| ())
}

// ---- guarded injection ---------------------------------------------------------

enum Held {
    Button(CGEventType, CGMouseButton),
    Key(u16, u64),
}

struct Session<'a> {
    authorized: &'a dyn Fn() -> bool,
    deadline: Instant,
    held: Vec<Held>,
    home: Option<(f64, f64)>,
    pos: (f64, f64),
}

impl<'a> Session<'a> {
    fn begin(
        authorized: &'a dyn Fn() -> bool,
        budget: Duration,
        pointer: bool,
    ) -> Result<Self, String> {
        if !cg::accessibility(false) {
            let _ = cg::accessibility(true);
            return Err(String::from(
                "macOS has not allowed PixPilot to control the computer: enable it in System Settings > Privacy & Security > Accessibility (for the app that runs PixPilot, e.g. your terminal), then retry",
            ));
        }
        let s = Self {
            authorized,
            deadline: Instant::now() + budget,
            held: Vec::new(),
            home: None,
            pos: cg::pointer(),
        };
        s.check()?;
        if cg::modifiers_held() {
            return Err(String::from("a modifier key is currently held"));
        }
        if pointer && cg::buttons_held() {
            return Err(String::from("a mouse button is currently held"));
        }
        Ok(s)
    }

    fn keep_home(&mut self) {
        if crate::cursor::preserve_pointer() {
            self.home = Some(cg::pointer());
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

    fn move_to(&mut self, x: i32, y: i32, dragging: bool) -> Result<(), String> {
        self.check()?;
        let (x, y) = (f64::from(x), f64::from(y));
        let kind = if dragging {
            CGEventType::LeftMouseDragged
        } else {
            CGEventType::MouseMoved
        };
        cg::mouse(kind, x, y, CGMouseButton::Left, 1)?;
        self.pos = (x, y);
        Ok(())
    }

    fn button(&mut self, button: CGMouseButton, clicks: i64) -> Result<(), String> {
        self.check()?;
        let (down, up) = match button {
            CGMouseButton::Right => (CGEventType::RightMouseDown, CGEventType::RightMouseUp),
            CGMouseButton::Center => (CGEventType::OtherMouseDown, CGEventType::OtherMouseUp),
            _ => (CGEventType::LeftMouseDown, CGEventType::LeftMouseUp),
        };
        let (x, y) = self.pos;
        cg::mouse(down, x, y, button, clicks)?;
        self.held.push(Held::Button(up, button));
        Ok(())
    }

    fn key_down(&mut self, code: u16, flags: u64) -> Result<(), String> {
        self.check()?;
        cg::key(code, true, CGEventFlags::from_bits_retain(flags))?;
        self.held.push(Held::Key(code, flags));
        Ok(())
    }

    fn release_last(&mut self) -> Result<(), String> {
        match self.held.pop() {
            Some(Held::Button(up, button)) => {
                let (x, y) = self.pos;
                cg::mouse(up, x, y, button, 1)
            }
            Some(Held::Key(code, flags)) => {
                cg::key(code, false, CGEventFlags::from_bits_retain(flags))
            }
            None => Ok(()),
        }
    }

    fn release_all(&mut self) -> Result<(), String> {
        while !self.held.is_empty() {
            self.release_last()?;
        }
        Ok(())
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let _ = self.release_all();
        if let Some((x, y)) = self.home.take() {
            cg::warp(x, y);
        }
    }
}

fn button_of(name: &str) -> Result<(CGMouseButton, bool), String> {
    match name {
        "left" => Ok((CGMouseButton::Left, false)),
        "middle" => Ok((CGMouseButton::Center, false)),
        "right" => Ok((CGMouseButton::Right, false)),
        "double" => Ok((CGMouseButton::Left, true)),
        other => Err(format!("unknown button `{other}`")),
    }
}

fn point_on_screen(x: i32, y: i32) -> Result<(), String> {
    let on = cg::displays()
        .iter()
        .any(|&(_, (mx, my, mw, mh))| x >= mx && y >= my && x < mx + mw && y < my + mh);
    if on {
        Ok(())
    } else {
        Err(format!("point ({x}, {y}) is not on any display"))
    }
}

/// Full-desktop action with real input: global points.
#[allow(clippy::needless_pass_by_value)] // same signature as on Windows
pub fn perform_desktop(action: Action, authorized: &dyn Fn() -> bool) -> Result<Outcome, String> {
    match &action {
        Action::Move(x, y) => {
            point_on_screen(*x, *y)?;
            let mut s = Session::begin(authorized, ACTION_BUDGET, true)?;
            s.move_to(*x, *y, false)
        }
        Action::Click(x, y, button) => {
            point_on_screen(*x, *y)?;
            let (button, double) = button_of(button)?;
            let mut s = Session::begin(authorized, ACTION_BUDGET, true)?;
            s.keep_home();
            s.move_to(*x, *y, false)?;
            for clicks in 1..=1 + i64::from(double) {
                if clicks > 1 {
                    std::thread::sleep(Duration::from_millis(DOUBLE_CLICK_GAP_MS));
                }
                s.button(button, clicks)?;
                s.release_last()?;
            }
            Ok(())
        }
        Action::Drag(x1, y1, x2, y2) => {
            point_on_screen(*x1, *y1)?;
            point_on_screen(*x2, *y2)?;
            let mut s = Session::begin(authorized, DRAG_BUDGET, true)?;
            s.keep_home();
            s.move_to(*x1, *y1, false)?;
            s.button(CGMouseButton::Left, 1)?;
            let dist = f64::from((x2 - x1).abs().max((y2 - y1).abs()));
            #[allow(clippy::cast_possible_truncation)]
            let steps = ((dist / 20.0).ceil() as i32).clamp(2, 60);
            for i in 1..=steps {
                std::thread::sleep(Duration::from_millis(DRAG_STEP_MS));
                s.move_to(x1 + (x2 - x1) * i / steps, y1 + (y2 - y1) * i / steps, true)?;
            }
            s.release_last()
        }
        Action::Scroll(x, y, steps) => {
            point_on_screen(*x, *y)?;
            if *steps == 0 || steps.abs() > MAX_SCROLL * 10 {
                return Err(format!("invalid scroll step count {steps}"));
            }
            let mut s = Session::begin(authorized, ACTION_BUDGET, true)?;
            s.keep_home();
            s.move_to(*x, *y, false)?;
            for _ in 0..steps.unsigned_abs() {
                s.check()?;
                cg::scroll(steps.signum())?;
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
            let mut s = Session::begin(authorized, TEXT_BUDGET, false)?;
            for c in text.chars().filter(|&c| c != '\r') {
                s.check()?;
                match c {
                    '\n' => {
                        s.key_down(0x24, 0)?;
                        s.release_last()?;
                    }
                    '\t' => {
                        s.key_down(0x30, 0)?;
                        s.release_last()?;
                    }
                    c => {
                        let mut buf = [0u16; 2];
                        let units = c.encode_utf16(&mut buf);
                        cg::unicode(units, true)?;
                        cg::unicode(units, false)?;
                    }
                }
            }
            Ok(())
        }
        Action::Key(spec) => {
            let chord = parse_key(spec)?;
            let mut s = Session::begin(authorized, ACTION_BUDGET, false)?;
            let mut flags = 0u64;
            let mut mods = chord.modifiers.clone();
            if chord.shift && !mods.contains(&SHIFT) {
                mods.push(SHIFT);
            }
            for (code, flag) in mods {
                flags |= flag;
                s.key_down(code, flags)?;
            }
            s.key_down(chord.key, flags)?;
            s.release_all()
        }
    }
    .map(|()| input_outcome())
}

/// Bring the window's app to the front (keyboard focus).
fn activate(pid: i32) -> Result<(), String> {
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .ok_or("the window's application is gone")?;
    if !app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows) {
        return Err(String::from(
            "macOS refused to bring the window's app to the front",
        ));
    }
    std::thread::sleep(Duration::from_millis(150));
    Ok(())
}

/// `window` / `background` targets on macOS: mapped to screen
/// coordinates and delivered with real input (see the module docs).
pub fn perform_message(
    target: &MessageTarget,
    action: &Action,
    authorized: &dyn Fn() -> bool,
) -> Result<Outcome, String> {
    let (dx, dy, pid, title) = match target {
        MessageTarget::Point(..) => (0, 0, None, None),
        MessageTarget::Window(id) => {
            let w = lookup(id)?;
            (w.x, w.y, Some(parse_id(&w.id)?.1), Some(w.title))
        }
    };
    let shifted = match action.clone() {
        Action::Move(x, y) => Action::Move(x + dx, y + dy),
        Action::Click(x, y, b) => Action::Click(x + dx, y + dy, b),
        Action::Drag(a, b, c, d) => Action::Drag(a + dx, b + dy, c + dx, d + dy),
        Action::Scroll(x, y, n) => Action::Scroll(x + dx, y + dy, n),
        keys @ (Action::Text(_) | Action::Key(_)) => {
            if let Some(pid) = pid {
                activate(pid)?;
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
    fn chords_use_mac_key_codes() {
        let c = parse_key("ctrl+shift+s").expect("chord");
        assert_eq!(c.modifiers, vec![CONTROL, SHIFT]);
        assert_eq!(c.key, 0x01);
        assert_eq!(parse_key("cmd+v").expect("paste").modifiers, vec![COMMAND]);
        assert_eq!(
            parse_key("win+v").expect("win is cmd").modifiers,
            vec![COMMAND]
        );
        assert_eq!(parse_key("Enter").expect("enter").key, 0x24);
        assert_eq!(parse_key("f5").expect("f5").key, 0x60);
        assert_eq!(parse_key("f10").expect("f10").key, 0x6D);
        let plus = parse_key("ctrl++").expect("plus");
        assert_eq!((plus.key, plus.shift), (0x18, true));
    }

    #[test]
    fn emergency_stop_and_bad_chords_are_refused() {
        assert!(parse_key("ctrl+alt+f10").is_err());
        assert!(parse_key("option+control+F10").is_err());
        assert!(parse_key("").is_err());
        assert!(parse_key("hyper+x").is_err());
        assert!(parse_key("ctrl+ctrl+x").is_err());
        assert!(parse_key("f21").is_err());
    }

    #[test]
    fn window_ids_round_trip() {
        assert_eq!(parse_id("mac:4242:301"), Ok((4242, 301)));
        assert!(parse_id("x11:0x1:2").is_err());
        assert!(parse_id("mac:a:1").is_err());
    }
}
