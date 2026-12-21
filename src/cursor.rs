//! The agent cursor: a pointer of the agent's own, drawn on top of the
//! desktop, that glides to every target before an action lands - so
//! the user watches *where* the agent works without the agent ever
//! taking the user's own pointer.
//!
//! Each `PixPilot.exe mcp` process (one per connected agent) owns one
//! cursor with its own identity: a name tag (the MCP client's name, or
//! what the agent sets with `set_cursor`), a colour (stable per name
//! unless chosen) and a style ([`Style`]). The user's `cursor.json`
//! in the session folder pins any of these and can turn the cursor off.
//!
//! - [`motion`]: arced, Fitts-timed glides, click squish + ripple, idle
//!   float (pure).
//! - [`paint`]: tiny-skia frame painter (pure).
//! - [`anim`]: the platform-neutral animation loop.
//! - `overlay`: the click-through window and its thread (Win32 layered
//!   window, an X11 ARGB override-redirect window on Linux, or a borderless
//!   `AppKit` window on macOS).

pub mod anim;
pub mod motion;
#[cfg(target_os = "windows")]
mod overlay;
#[cfg(target_os = "linux")]
#[path = "cursor/overlay_x11.rs"]
mod overlay;
#[cfg(target_os = "macos")]
#[path = "cursor/overlay_mac.rs"]
mod overlay;
pub mod paint;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use paint::{Rgb, Style};

/// Named colours an agent or the user can pick.
pub const PALETTE: [(&str, Rgb); 8] = [
    ("pink", Rgb(255, 45, 149)),
    ("blue", Rgb(59, 130, 246)),
    ("violet", Rgb(139, 92, 246)),
    ("green", Rgb(16, 185, 129)),
    ("orange", Rgb(249, 115, 22)),
    ("teal", Rgb(20, 184, 166)),
    ("red", Rgb(239, 68, 68)),
    ("yellow", Rgb(250, 204, 21)),
];

/// Longest name tag, in characters.
pub const MAX_NAME: usize = 24;
/// Never wait longer than this for the cursor to land.
const ARRIVAL_CAP: Duration = Duration::from_millis(1400);
/// User preferences file, next to `session.json`.
pub const CONFIG_FILE: &str = "cursor.json";

/// The user's pinned preferences (`cursor.json`). Every field is
/// optional; a pinned field wins over what the agent asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// `false` turns the agent cursor off entirely.
    pub enabled: Option<bool>,
    pub style: Option<String>,
    pub color: Option<String>,
    pub show_name: Option<bool>,
    /// `false` lets full-desktop pointer actions leave the user's
    /// pointer where the action happened (the legacy behaviour).
    pub preserve_pointer: Option<bool>,
    /// `true` keeps the cursor in screenshots and recordings (demos).
    /// Off by default: the agent's own captures must show its target.
    pub show_in_captures: Option<bool>,
}

impl Prefs {
    #[must_use]
    pub fn load() -> Self {
        let path = crate::session::session_dir().join(CONFIG_FILE);
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
}

/// What the agent asked for (each field optional).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub name: Option<String>,
    pub color: Option<Rgb>,
    pub style: Option<Style>,
}

/// The cursor's resolved identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
    pub color: Rgb,
    pub style: Style,
    pub show_name: bool,
}

impl Identity {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "color": color_name(self.color),
            "style": self.style.name(),
            "show_name": self.show_name,
        })
    }
}

/// `pink`, `#rrggbb`, ... -> colour.
#[must_use]
pub fn parse_color(s: &str) -> Option<Rgb> {
    PALETTE
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(s))
        .map(|(_, c)| *c)
        .or_else(|| Rgb::parse_hex(s))
}

/// Palette name of a colour, or its `#rrggbb`.
#[must_use]
pub fn color_name(c: Rgb) -> String {
    PALETTE.iter().find(|(_, v)| *v == c).map_or_else(
        || format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2),
        |(n, _)| (*n).to_string(),
    )
}

/// A stable palette colour for a name, so two agents differ by default.
#[must_use]
pub fn color_for(name: &str) -> Rgb {
    // FNV-1a: tiny, stable across runs and platforms.
    let mut h: u32 = 0x811c_9dc5;
    for b in name.to_lowercase().bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    PALETTE[(h as usize) % PALETTE.len()].1
}

/// A readable tag from an MCP client name: `claude-code` -> `Claude Code`.
#[must_use]
pub fn friendly_name(client: &str) -> String {
    let words: Vec<String> = client
        .split(['-', '_', ' ', '.'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next().map_or_else(String::new, |f| {
                f.to_uppercase().chain(c).collect::<String>()
            })
        })
        .collect();
    clean_name(&words.join(" ")).unwrap_or_else(|| String::from("Agent"))
}

/// Trim, drop control characters and cap the length. `None` if empty.
#[must_use]
pub fn clean_name(raw: &str) -> Option<String> {
    let s: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Combine the client name, the agent's request and the user's pins.
#[must_use]
pub fn resolve(client: &str, req: &Request, prefs: &Prefs) -> Identity {
    let name = req.name.clone().unwrap_or_else(|| friendly_name(client));
    let color = prefs
        .color
        .as_deref()
        .and_then(parse_color)
        .or(req.color)
        .unwrap_or_else(|| color_for(&name));
    let style = prefs
        .style
        .as_deref()
        .and_then(Style::parse)
        .or(req.style)
        .unwrap_or_default();
    Identity {
        name,
        color,
        style,
        show_name: prefs.show_name.unwrap_or(true),
    }
}

// ---- process-wide cursor ----------------------------------------------------

struct Inner {
    client: String,
    request: Request,
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    tx: Option<std::sync::mpsc::Sender<anim::Cmd>>,
}

static INNER: Mutex<Option<Inner>> = Mutex::new(None);
/// Off for `mcp --headless` and for the resident (no agent there).
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Allow this process to draw an agent cursor (the `mcp` child only).
pub fn enable() {
    ENABLED.store(true, Ordering::SeqCst);
}

/// While the agent works on the hidden agent desktop its cursor is not
/// drawn over the user's screen: actions update this pose and the
/// viewer draws it into the agent desktop's picture.
static VIRTUAL: AtomicBool = AtomicBool::new(false);
/// Last point, last click, last activity.
type Pose = (i32, i32, Option<Instant>, Instant);
static POSE: Mutex<Option<Pose>> = Mutex::new(None);

/// The agent cursor's pose on the agent desktop, for the viewer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VirtualPose {
    pub x: i32,
    pub y: i32,
    /// Seconds since the last click, while its feedback still plays.
    pub since_click: Option<f32>,
    /// Seconds since the last action of any kind.
    pub since_activity: f32,
}

/// Switch between the on-screen overlay (`false`) and the virtual pose
/// drawn by the viewer (`true`).
pub fn set_virtual(on: bool) {
    VIRTUAL.store(on, Ordering::SeqCst);
    if on {
        hide();
    }
}

fn is_virtual() -> bool {
    VIRTUAL.load(Ordering::SeqCst)
}

fn record(at: Option<(i32, i32)>, click: bool) {
    if let Ok(mut pose) = POSE.lock() {
        let now = Instant::now();
        let (x, y, clicked, _) = pose.unwrap_or((0, 0, None, now));
        let (x, y) = at.unwrap_or((x, y));
        *pose = Some((x, y, if click { Some(now) } else { clicked }, now));
    }
}

/// The current virtual pose, if the agent acted on the agent desktop.
#[must_use]
pub fn virtual_pose() -> Option<VirtualPose> {
    let pose = (*POSE.lock().ok()?)?;
    let (x, y, clicked, activity) = pose;
    let since_click = clicked
        .map(|t| t.elapsed().as_secs_f32())
        .filter(|s| *s < 0.6);
    Some(VirtualPose {
        x,
        y,
        since_click,
        since_activity: activity.elapsed().as_secs_f32(),
    })
}

/// The tinted name-tag label for `id` at `scale` (for the viewer).
#[must_use]
pub fn label_pixmap(id: &Identity, scale: f32) -> Option<tiny_skia::Pixmap> {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    {
        overlay::label(&id.name, scale).and_then(|l| paint::tint_label(&l, id.color.on()))
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        let _ = (id, scale);
        None
    }
}

fn active() -> bool {
    ENABLED.load(Ordering::SeqCst) && Prefs::load().enabled != Some(false)
}

fn with_inner<T>(f: impl FnOnce(&mut Inner) -> T) -> Option<T> {
    let mut guard = INNER.lock().ok()?;
    let inner = guard.get_or_insert_with(|| Inner {
        client: String::new(),
        request: Request::default(),
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        tx: None,
    });
    Some(f(inner))
}

/// The identity as it stands now.
#[must_use]
pub fn identity() -> Identity {
    let prefs = Prefs::load();
    with_inner(|i| resolve(&i.client, &i.request, &prefs))
        .unwrap_or_else(|| resolve("", &Request::default(), &prefs))
}

/// Remember the MCP client's name (first call wins; harmless repeats).
pub fn adopt_client(name: &str) {
    let changed = with_inner(|i| {
        if i.client.is_empty() && !name.is_empty() {
            i.client = name.to_string();
            true
        } else {
            false
        }
    });
    if changed == Some(true) {
        push_look();
    }
}

/// Apply an agent's `set_cursor` request; returns the new identity.
pub fn configure(req: Request) -> Identity {
    with_inner(|i| {
        if req.name.is_some() {
            i.request.name = req.name;
        }
        if req.color.is_some() {
            i.request.color = req.color;
        }
        if req.style.is_some() {
            i.request.style = req.style;
        }
    });
    push_look();
    identity()
}

/// Show the latest agent cursor frame. macOS windows belong to the main
/// thread: its control loop calls this every turn.
#[cfg(target_os = "macos")]
pub fn main_thread_tick(mtm: objc2::MainThreadMarker) {
    overlay::main_thread_tick(mtm);
}

/// Run `f` (a screen capture) with the agent cursor out of the picture.
/// Windows excludes it from captures already; X11 unmaps it briefly.
#[cfg(target_os = "linux")]
pub fn hidden_for_capture<T>(f: impl FnOnce() -> T) -> T {
    overlay::hidden_for_capture(f)
}

/// Whether full-desktop pointer actions put the user's pointer back.
#[must_use]
pub fn preserve_pointer() -> bool {
    Prefs::load().preserve_pointer.unwrap_or(true)
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn look() -> anim::Look {
    let id = identity();
    anim::Look {
        name: id.name,
        color: id.color,
        style: id.style,
        show_name: id.show_name,
        in_captures: Prefs::load().show_in_captures.unwrap_or(false),
    }
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn send(cmd: anim::Cmd) {
    if !active() {
        return;
    }
    let initial = look();
    let _ = with_inner(move |i| {
        let tx = i.tx.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            overlay::spawn(initial, rx);
            tx
        });
        let _ = tx.send(cmd);
    });
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn push_look() {
    let running = with_inner(|i| i.tx.is_some()).unwrap_or(false);
    if running {
        send(anim::Cmd::Look(look()));
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn push_look() {}

/// Glide to a screen point and return once it has landed (bounded).
/// Returns at once when the cursor is off.
pub fn glide_to(x: i32, y: i32) {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    {
        if is_virtual() {
            record(Some((x, y)), false);
            return;
        }
        if !active() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        // Pixel coordinates are far inside f32's exact integer range.
        #[allow(clippy::cast_precision_loss)]
        send(anim::Cmd::Glide((x as f32, y as f32), Some(tx)));
        let _ = rx.recv_timeout(ARRIVAL_CAP);
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    let _ = (x, y);
}

/// Start a glide without waiting (the drag follows its own path).
pub fn glide_async(x: i32, y: i32) {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    {
        if is_virtual() {
            record(Some((x, y)), false);
            return;
        }
        #[allow(clippy::cast_precision_loss)]
        send(anim::Cmd::Glide((x as f32, y as f32), None));
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    let _ = (x, y);
}

/// Click feedback (squish + ripple) where the cursor is.
pub fn click() {
    if is_virtual() {
        record(None, true);
        return;
    }
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    send(anim::Cmd::Click);
}

/// Typing feedback: a soft pulse and the name tag.
pub fn typing() {
    if is_virtual() {
        record(None, false);
        return;
    }
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    send(anim::Cmd::Type);
}

/// The grant ended: fade the cursor out (the thread stays for reuse).
pub fn hide() {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    {
        let running = with_inner(|i| i.tx.is_some()).unwrap_or(false);
        if running {
            let _ = with_inner(|i| i.tx.as_ref().map(|tx| tx.send(anim::Cmd::Hide)));
        }
    }
}

/// Stop the overlay thread (process exit).
pub fn shutdown() {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    {
        let _ = with_inner(|i| {
            if let Some(tx) = i.tx.take() {
                let _ = tx.send(anim::Cmd::Quit);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_names_become_readable_tags() {
        assert_eq!(friendly_name("claude-code"), "Claude Code");
        assert_eq!(friendly_name("cursor_agent"), "Cursor Agent");
        assert_eq!(friendly_name(""), "Agent");
        assert_eq!(
            friendly_name("x".repeat(80).as_str()).chars().count(),
            MAX_NAME
        );
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  Grok\u{7}  "), Some(String::from("Grok")));
        assert_eq!(clean_name(" \n "), None);
    }

    #[test]
    fn colours_parse_by_name_or_hex() {
        assert_eq!(parse_color("Pink"), Some(Rgb(255, 45, 149)));
        assert_eq!(parse_color("#102030"), Some(Rgb(16, 32, 48)));
        assert_eq!(parse_color("mauve"), None);
        assert_eq!(color_name(Rgb(59, 130, 246)), "blue");
        assert_eq!(color_name(Rgb(1, 2, 3)), "#010203");
    }

    #[test]
    fn default_colour_is_stable_per_name() {
        assert_eq!(color_for("Claude Code"), color_for("claude code"));
        let distinct: std::collections::HashSet<_> =
            ["Claude Code", "Codex", "Grok", "Cursor", "Devin"]
                .iter()
                .map(|n| color_for(n))
                .collect();
        assert!(distinct.len() >= 2);
    }

    #[test]
    fn user_pins_win_over_the_agent() {
        let req = Request {
            name: Some(String::from("Scout")),
            color: Some(Rgb(1, 2, 3)),
            style: Some(Style::Dot),
        };
        let free = resolve("claude-code", &req, &Prefs::default());
        assert_eq!(free.name, "Scout");
        assert_eq!(free.color, Rgb(1, 2, 3));
        assert_eq!(free.style, Style::Dot);
        let pinned = Prefs {
            color: Some(String::from("green")),
            style: Some(String::from("pointer")),
            show_name: Some(false),
            ..Prefs::default()
        };
        let id = resolve("claude-code", &req, &pinned);
        assert_eq!(id.name, "Scout");
        assert_eq!(id.color, Rgb(16, 185, 129));
        assert_eq!(id.style, Style::Pointer);
        assert!(!id.show_name);
    }

    #[test]
    fn client_name_is_the_default_tag() {
        let id = resolve("claude-code", &Request::default(), &Prefs::default());
        assert_eq!(id.name, "Claude Code");
        assert_eq!(id.color, color_for("Claude Code"));
        assert_eq!(id.style, Style::Arrow);
    }
}
