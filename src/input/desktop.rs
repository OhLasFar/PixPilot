//! Full-desktop input backend: the explicit local mode where consent
//! covers the whole screen instead of a single window.
//!
//! Differences from the single-window path in [`super`]:
//!
//! * Coordinates are physical pixels in virtual-desktop space. Monitor
//!   origins may be negative and the bounding rectangle can contain
//!   gaps, so every point is validated against the union of the real
//!   monitor rectangles reported by `EnumDisplayMonitors`, not just
//!   against the bounding box.
//! * There is no target window and no foreground requirement: clicks may
//!   land on background applications, the taskbar or the desktop itself,
//!   and a drag may cross any number of windows.
//! * `Action::Click` additionally accepts `middle`; `Action::Scroll`
//!   accepts any nonzero signed step count, delivered in bounded chunks;
//!   `Action::Text` streams arbitrary Unicode with no per-window length
//!   cap (CRLF/LF and tab become real key presses); `Action::Key` takes
//!   chord notation such as `ctrl+shift+s`, `win+e` or `alt+f4`. The
//!   `ctrl+alt+f10` combination is always refused: it is reserved for
//!   the emergency stop.
//! * The consent surfaces of every `PixPilot` instance (window classes
//!   `PixPilotControl` and `PixPilotIndicator`, plus popups they own)
//!   can never be pointed at or typed into, and keyboard actions are
//!   refused while `PixPilot` holds the foreground. Pointer actions
//!   carry no such check: a click into another application is allowed
//!   to pull the focus away.
//!
//! Every step re-checks a fresh `authorized()` grant; held buttons and
//! keys are released on cancellation, expiry or a partial `SendInput`
//! failure. Nothing here bypasses normal Windows security: events aimed
//! at an elevated surface are dropped by the OS like any other injected
//! input, and no attempt is made to detect or evade that.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, VK_ADD, VK_APPS, VK_BACK,
    VK_CAPITAL, VK_CONTROL, VK_DECIMAL, VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1,
    VK_F10, VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU,
    VK_MULTIPLY, VK_NEXT, VK_NUMLOCK, VK_NUMPAD0, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5,
    VK_OEM_6, VK_OEM_7, VK_OEM_102, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS,
    VK_PAUSE, VK_PRIOR, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SCROLL,
    VK_SEPARATOR, VK_SHIFT, VK_SNAPSHOT, VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GW_OWNER, GetAncestor, GetCursorPos, GetForegroundWindow, GetWindow, WHEEL_DELTA,
    WindowFromPoint,
};

use super::{
    ACTION_BUDGET, Action, DOUBLE_CLICK_GAP_MS, DRAG_BUDGET, DRAG_STEP_MS, abs_move_input,
    buttons_held, class_name, drag_steps, lerp_i32, modifiers_held, mouse_input, send_inputs,
    unicode_input, virtual_desktop,
};

/// Wheel detents per injected event; larger requests are split into
/// chunks of at most this size (the single-window per-action cap).
const SCROLL_CHUNK: i32 = 120;
/// Streaming budget for a desktop `Action::Text`; the text itself has no
/// length cap, so wall-clock time is the bound.
const TEXT_BUDGET: Duration = Duration::from_secs(60);
/// Characters per `SendInput` batch while streaming text.
const TEXT_BATCH: usize = 16;
/// Consent and indicator classes of every `PixPilot` instance; desktop
/// input never targets them.
const PROTECTED_CLASSES: [&str; 2] = ["PixPilotControl", "PixPilotIndicator"];
/// Bound on the owner-chain walk used to find a hit window's consent root.
const OWNER_WALK: usize = 8;
/// Maximum length of an `Action::Key` chord specification.
const MAX_CHORD_LEN: usize = 64;

/// Virtual-desktop rectangle and per-monitor rectangles, as JSON.
///
/// `x`/`y` are the virtual-desktop origin in physical pixels (negative
/// when a monitor sits left of or above the primary), `width`/`height`
/// its bounding extent, and `monitors` lists every display's real
/// rectangle, including negative origins. Holes between the monitor
/// rectangles are the gaps [`perform_desktop`] refuses to target.
#[must_use]
pub fn desktop_bounds() -> Value {
    let (vx, vy, vw, vh) = virtual_desktop();
    let monitors: Vec<Value> = monitor_rects()
        .iter()
        .map(|r| {
            json!({
                "x": r.left,
                "y": r.top,
                "width": r.right - r.left,
                "height": r.bottom - r.top,
            })
        })
        .collect();
    json!({
        "x": vx,
        "y": vy,
        "width": vw,
        "height": vh,
        "monitors": monitors,
    })
}

/// Validate a desktop `Action::Key` chord specification without running
/// it; intended for the MCP argument parser. The exact same grammar is
/// enforced again inside [`perform_desktop`].
///
/// # Errors
/// Returns a description when the chord is empty, malformed, names an
/// unknown key, holds more than one non-modifier key, puts a modifier
/// after the key, or is the reserved `ctrl+alt+f10` emergency stop.
pub fn validate_desktop_key(key: &str) -> Result<(), String> {
    parse_desktop_key(key).map(|_| ())
}

/// Perform one guarded input action anywhere on the desktop.
///
/// `authorized()` must return `true` *now* and keep returning `true` for
/// the action to continue: it is re-checked at every step, so a stop or
/// expiry interrupts a drag, a scroll or a text stream mid-flight and
/// the guard releases whatever it is holding. Coordinates are physical
/// pixels in virtual-desktop space (monitor origins may be negative) and
/// every point must land on a real monitor, including drag steps.
///
/// There is no foreground requirement: pointer actions may target
/// background applications, the taskbar or secondary monitors, and a
/// drag may cross windows. Actions are refused while the user holds a
/// modifier (or, for pointer actions, a mouse button), when a point
/// resolves to a `PixPilot` consent surface (its own or another
/// instance's, popups included), and - for keyboard actions - while
/// `PixPilot` is the foreground window. `ctrl+alt+f10` can never be
/// injected.
///
/// # Errors
/// Returns a description when authorization is missing or revoked, a
/// coordinate is off every monitor or hits a consent surface, a user
/// held modifier or button is detected, the action content is invalid,
/// the reserved chord is requested, the action budget elapses, or
/// `SendInput` fails.
#[allow(clippy::needless_pass_by_value)] // signature is part of the public contract
pub fn perform_desktop(
    action: Action,
    authorized: &dyn Fn() -> bool,
) -> Result<super::Outcome, String> {
    match &action {
        Action::Move(x, y) => move_pointer(*x, *y, authorized),
        Action::Click(x, y, button) => click(*x, *y, button, authorized),
        Action::Drag(x1, y1, x2, y2) => drag(*x1, *y1, *x2, *y2, authorized),
        Action::Scroll(x, y, detents) => scroll(*x, *y, *detents, authorized),
        Action::Text(text) => type_text(text, authorized),
        Action::Key(spec) => chord(spec, authorized),
    }
    .map(|()| {
        let (window, element) = receiving(&action);
        super::Outcome {
            backend: "input",
            window,
            element,
        }
    })
}

/// What a desktop action most plausibly reached: the title of the
/// window under the pointer point (or the foreground window for text
/// and chords), plus the `elements`-style label of the control at that
/// point for pointer actions. Reported in the result so an agent can
/// detect input landing on a window or control other than the one it
/// meant (issues #23 and #24); `None` when a lookup fails.
#[allow(unsafe_code)]
fn receiving(action: &Action) -> (Option<String>, Option<String>) {
    let pt = match action {
        Action::Click(x, y, _)
        | Action::Move(x, y)
        | Action::Scroll(x, y, _)
        | Action::Drag(x, y, ..) => Some(POINT { x: *x, y: *y }),
        Action::Text(_) | Action::Key(_) => None,
    };
    // SAFETY: read-only hit-test / foreground queries on live handles.
    let hwnd = unsafe {
        match pt {
            Some(pt) => {
                let hit = WindowFromPoint(pt);
                if hit.is_null() {
                    return (None, None);
                }
                let root = GetAncestor(hit, GA_ROOT);
                if root.is_null() { hit } else { root }
            }
            None => GetForegroundWindow(),
        }
    };
    if hwnd.is_null() {
        return (None, None);
    }
    let title = super::window_text(hwnd);
    let title = if title.is_empty() { None } else { Some(title) };
    let element = pt.and_then(|pt| super::uia::name_at(pt, hwnd));
    (title, element)
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

fn move_pointer(x: i32, y: i32, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    let guard = DesktopGuard::begin(authorized, true, false, ACTION_BUDGET)?;
    let pt = desktop_point(x, y)?;
    guard.check()?;
    send_inputs(&mut [abs_move_input(pt)])
}

/// The user's pointer, captured before a full-desktop pointer action
/// and put back right after it (the agent shows its own cursor), unless
/// the user turned `preserve_pointer` off in `cursor.json`.
struct PointerHome(Option<POINT>);

impl PointerHome {
    fn capture() -> Self {
        if !crate::cursor::preserve_pointer() {
            return Self(None);
        }
        let mut pt = POINT { x: 0, y: 0 };
        // SAFETY: `pt` is a valid out pointer for the call.
        #[allow(unsafe_code)]
        let ok = unsafe { GetCursorPos(&raw mut pt) } != 0;
        Self(ok.then_some(pt))
    }
}

impl Drop for PointerHome {
    fn drop(&mut self) {
        if let Some(pt) = self.0.take() {
            let _ = send_inputs(&mut [abs_move_input(pt)]);
        }
    }
}

fn click(x: i32, y: i32, button: &str, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    let (down, up, double) = desktop_button_inputs(button)?;
    // Declared before the guard: the button is released first, then
    // the pointer goes home.
    let _home = PointerHome::capture();
    let mut guard = DesktopGuard::begin(authorized, true, false, ACTION_BUDGET)?;
    for index in 0..=u8::from(double) {
        if index != 0 {
            std::thread::sleep(Duration::from_millis(DOUBLE_CLICK_GAP_MS));
        }
        guard.check_clean()?;
        let pt = consent_free_point(x, y)?;
        // Keep the move and button press in one input batch.
        send_inputs(&mut [abs_move_input(pt), down])?;
        guard.releases.push(up);
        release_held(&mut guard)?;
    }
    Ok(())
}

fn drag(x1: i32, y1: i32, x2: i32, y2: i32, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    let _home = PointerHome::capture();
    let mut guard = DesktopGuard::begin(authorized, true, false, DRAG_BUDGET)?;
    let start = consent_free_point(x1, y1)?;
    // The drop point is validated before the button ever goes down.
    consent_free_point(x2, y2)?;
    send_inputs(&mut [abs_move_input(start), mouse_input(MOUSEEVENTF_LEFTDOWN, 0)])?;
    guard.releases.push(mouse_input(MOUSEEVENTF_LEFTUP, 0));
    let steps = drag_steps(x1, y1, x2, y2);
    for step in 1..=steps {
        std::thread::sleep(Duration::from_millis(DRAG_STEP_MS));
        guard.check_clean()?;
        // An angled path between offset monitors can cross empty space.
        // Skip those intermediate samples instead of dropping at the edge.
        let x = lerp_i32(x1, x2, step, steps);
        let y = lerp_i32(y1, y2, step, steps);
        let pt = if step == steps {
            consent_free_point(x, y)?
        } else if point_on_desktop(x, y) {
            POINT { x, y }
        } else {
            continue;
        };
        send_inputs(&mut [abs_move_input(pt)])?;
    }
    release_held(&mut guard)
}

fn scroll(x: i32, y: i32, detents: i32, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    let chunks = scroll_chunks(detents)?;
    let _home = PointerHome::capture();
    let guard = DesktopGuard::begin(authorized, true, false, ACTION_BUDGET)?;
    let pt = consent_free_point(x, y)?;
    send_inputs(&mut [abs_move_input(pt)])?;
    for chunk in chunks {
        guard.check_clean()?;
        let wheel = mouse_input(
            MOUSEEVENTF_WHEEL,
            chunk.saturating_mul(WHEEL_DELTA as i32) as u32,
        );
        send_inputs(&mut [wheel])?;
    }
    Ok(())
}

fn type_text(text: &str, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    let events = desktop_text_events(text)?;
    let guard = DesktopGuard::begin(authorized, false, true, TEXT_BUDGET)?;
    let mut batch: Vec<INPUT> = Vec::with_capacity(TEXT_BATCH * 2);
    for event in events {
        match event {
            TextEvent::Unit(unit) => {
                batch.push(unicode_input(unit, false));
                batch.push(unicode_input(unit, true));
            }
            TextEvent::Press(vk) => {
                batch.push(key_input(vk, false));
                batch.push(key_input(vk, true));
            }
        }
        if batch.len() >= TEXT_BATCH * 2 {
            guard.check_clean()?;
            send_inputs(&mut batch)?;
            batch.clear();
        }
    }
    guard.check_clean()?;
    send_inputs(&mut batch)
}

/// Press a validated chord: modifiers in written order, the key down and
/// up, then the modifiers released in reverse order. A failure anywhere
/// leaves the held set to `Drop`, which sends the remaining releases in
/// the same reverse order.
fn chord(spec: &str, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    let chord = parse_desktop_key(spec)?;
    let mut guard = DesktopGuard::begin(authorized, false, true, ACTION_BUDGET)?;
    for &vk in &chord.modifiers {
        guard.check()?;
        hold(&mut guard, key_input(vk, false), key_input(vk, true))?;
    }
    guard.check()?;
    hold(
        &mut guard,
        key_input(chord.key, false),
        key_input(chord.key, true),
    )?;
    release_all(&mut guard)
}

// ---------------------------------------------------------------------------
// Desktop guard: grant + consent-surface checks, release on drop
// ---------------------------------------------------------------------------

/// RAII context for one desktop action. `check()` is the per-step gate;
/// anything pushed into `releases` is sent (best effort, reverse order)
/// when the guard drops.
struct DesktopGuard<'a> {
    authorized: &'a dyn Fn() -> bool,
    releases: Vec<INPUT>,
    deadline: Instant,
    /// Keyboard actions additionally refuse to run while `PixPilot`
    /// holds the foreground.
    keyboard: bool,
}

impl<'a> DesktopGuard<'a> {
    /// Verify the grant, the user-held input state and the budget; build
    /// a guard whose checks must keep passing for the rest of the action.
    fn begin(
        authorized: &'a dyn Fn() -> bool,
        pointer: bool,
        keyboard: bool,
        budget: Duration,
    ) -> Result<Self, String> {
        let guard = Self {
            authorized,
            releases: Vec::new(),
            deadline: Instant::now() + budget,
            keyboard,
        };
        guard.check()?;
        if modifiers_held() {
            return Err(String::from("a modifier key is currently held"));
        }
        if pointer && buttons_held() {
            return Err(String::from("a mouse button is currently held"));
        }
        if keyboard {
            // Text and chords go to the foreground window; naming an
            // elevated one here beats SendInput being silently dropped
            // by UIPI (issue #33).
            crate::integrity::check_foreground()?;
        }
        Ok(guard)
    }

    /// Fresh grant, inside the budget; keyboard actions also require
    /// that `PixPilot` is not the foreground window.
    fn check(&self) -> Result<(), String> {
        if !(self.authorized)() {
            return Err(String::from("authorization was revoked"));
        }
        if Instant::now() >= self.deadline {
            return Err(String::from("action budget elapsed"));
        }
        if self.keyboard && foreground_is_pixpilot() {
            return Err(String::from(
                "refusing to send keys while PixPilot is foreground",
            ));
        }
        Ok(())
    }

    /// `check()` plus a fresh user-held-modifier probe. Used between
    /// coarse steps where no key of ours is held, so `GetAsyncKeyState`
    /// only ever reports the user's own modifiers.
    fn check_clean(&self) -> Result<(), String> {
        self.check()?;
        if modifiers_held() {
            return Err(String::from("a modifier key is currently held"));
        }
        Ok(())
    }
}

impl Drop for DesktopGuard<'_> {
    fn drop(&mut self) {
        if !self.releases.is_empty() {
            // Reverse press order mirrors a natural release; failure is
            // silent by design because this best-effort send is all that
            // can still be done.
            self.releases.reverse();
            let _ = send_inputs(&mut self.releases);
        }
    }
}

/// Send `down` and register `up` so it is released even on failure.
fn hold(guard: &mut DesktopGuard<'_>, down: INPUT, up: INPUT) -> Result<(), String> {
    send_inputs(&mut [down])?;
    guard.releases.push(up);
    Ok(())
}

/// Send the most recently registered release now; on failure the guard
/// keeps it for a final best-effort attempt in `Drop`.
fn release_held(guard: &mut DesktopGuard<'_>) -> Result<(), String> {
    let res = match guard.releases.last_mut() {
        Some(top) => send_inputs(std::slice::from_mut(top)),
        None => Ok(()),
    };
    if res.is_ok() {
        guard.releases.pop();
    }
    res
}

/// Release everything still held, most recent first (reverse press
/// order). A failure leaves the rest registered for `Drop`.
fn release_all(guard: &mut DesktopGuard<'_>) -> Result<(), String> {
    let mut res = Ok(());
    while !guard.releases.is_empty() {
        if let Err(e) = release_held(guard) {
            res = Err(e);
            break;
        }
    }
    res
}

// ---------------------------------------------------------------------------
// Points, monitors and consent surfaces
// ---------------------------------------------------------------------------

/// Physical screen point checked against the real monitor rectangles.
fn desktop_point(x: i32, y: i32) -> Result<POINT, String> {
    if point_on_desktop(x, y) {
        Ok(POINT { x, y })
    } else {
        Err(format!("point ({x}, {y}) is not on any monitor"))
    }
}

/// `desktop_point` plus the consent-surface hit test: pointer actions
/// use this so a click, a scroll or a drag endpoint can never target
/// `PixPilot`.
fn consent_free_point(x: i32, y: i32) -> Result<POINT, String> {
    let pt = desktop_point(x, y)?;
    if hit_is_protected(pt) {
        return Err(String::from("the point targets a PixPilot consent surface"));
    }
    crate::integrity::check_point(x, y)?;
    Ok(pt)
}

/// `true` when (x, y) lies on a real monitor rectangle. With no monitor
/// list (enumeration failed) the bounding virtual rectangle is used, so
/// the check never becomes stricter than the geometry it reports.
fn point_on_desktop(x: i32, y: i32) -> bool {
    let monitors = monitor_rects();
    if monitors.is_empty() {
        let (vx, vy, vw, vh) = virtual_desktop();
        return i64::from(x) >= i64::from(vx)
            && i64::from(x) < i64::from(vx) + i64::from(vw)
            && i64::from(y) >= i64::from(vy)
            && i64::from(y) < i64::from(vy) + i64::from(vh);
    }
    point_in_monitors(x, y, &monitors)
}

/// `true` when (x, y) lies inside at least one monitor rectangle.
/// Points in the bounding box but between monitors (gaps) are excluded.
fn point_in_monitors(x: i32, y: i32, monitors: &[RECT]) -> bool {
    monitors
        .iter()
        .any(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
}

/// `true` when the window under `pt` belongs to a `PixPilot` consent
/// surface.
#[allow(unsafe_code)]
fn hit_is_protected(pt: POINT) -> bool {
    // SAFETY: read-only query; WindowFromPoint never returns hidden or
    // disabled windows.
    unsafe { window_is_consent(WindowFromPoint(pt)) }
}

/// Walk `hwnd` -> top-level root -> owner chain looking for one of the
/// protected classes. Owned popup roots carry their own class, so the
/// owner walk is what keeps a `PixPilot` popup out of reach, and the
/// class check covers windows owned by other `PixPilot` instances.
#[allow(unsafe_code)]
pub(super) fn window_is_consent(mut hwnd: HWND) -> bool {
    // SAFETY: every call is a read-only query on a live handle and the
    // owner walk is bounded by OWNER_WALK.
    unsafe {
        for _ in 0..OWNER_WALK {
            if hwnd.is_null() {
                return false;
            }
            if PROTECTED_CLASSES.contains(&class_name(hwnd).as_str()) {
                return true;
            }
            let root = GetAncestor(hwnd, GA_ROOT);
            if !root.is_null() && root != hwnd {
                if PROTECTED_CLASSES.contains(&class_name(root).as_str()) {
                    return true;
                }
                hwnd = root;
            }
            hwnd = GetWindow(hwnd, GW_OWNER);
        }
        false
    }
}

/// `true` while a `PixPilot` consent surface holds the foreground.
#[allow(unsafe_code)]
fn foreground_is_pixpilot() -> bool {
    // SAFETY: read-only query on the live foreground handle.
    unsafe {
        let fg = GetForegroundWindow();
        !fg.is_null() && window_is_consent(fg)
    }
}

/// `EnumDisplayMonitors` callback; appends each monitor's `rcMonitor`.
#[allow(unsafe_code)]
unsafe extern "system" fn enum_monitors(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    payload: LPARAM,
) -> i32 {
    // SAFETY: `payload` is the *mut Vec<RECT> passed to the synchronous
    // EnumDisplayMonitors call; it stays valid for the whole call. The
    // panic guard keeps a panic from escaping an extern "system"
    // boundary (which would abort).
    unsafe {
        let out = &mut *(payload as *mut Vec<RECT>);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                rcMonitor: RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                rcWork: RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                dwFlags: 0,
            };
            if GetMonitorInfoW(hmonitor, &raw mut info) != 0 {
                out.push(info.rcMonitor);
            }
        }));
    }
    1
}

/// Physical rectangles of every connected monitor, or an empty list if
/// the enumeration failed.
#[allow(unsafe_code)]
fn monitor_rects() -> Vec<RECT> {
    let mut out: Vec<RECT> = Vec::new();
    // SAFETY: `out` is a valid &mut Vec<RECT> passed as the LPARAM
    // payload; EnumDisplayMonitors invokes the callback synchronously on
    // this thread, so the pointer stays valid for the whole call.
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_monitors),
            &raw mut out as LPARAM,
        );
    }
    out
}

// ---------------------------------------------------------------------------
// Content validation
// ---------------------------------------------------------------------------

/// Stream signed wheel steps without preallocating for a large request.
fn scroll_chunks(mut detents: i32) -> Result<impl Iterator<Item = i32>, String> {
    if detents == 0 {
        return Err(String::from("scroll needs a nonzero number of steps"));
    }
    Ok(std::iter::from_fn(move || {
        let chunk = detents.clamp(-SCROLL_CHUNK, SCROLL_CHUNK);
        detents -= chunk;
        (chunk != 0).then_some(chunk)
    }))
}

/// One entry in a validated desktop text stream: either a single UTF-16
/// code unit for `KEYEVENTF_UNICODE` or a real key press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TextEvent {
    /// One UTF-16 code unit (a surrogate pair is two entries).
    Unit(u16),
    /// A real key press: `Return` for newlines, `Tab` for tabs.
    Press(u16),
}

/// Expand desktop text into the stream of [`TextEvent`]s to send.
///
/// Arbitrary length (no 512-unit cap): the stream is sent in bounded
/// batches with a grant check between them. `\r\n`, `\r` and `\n` all
/// become a single `Return` press and `\t` becomes `Tab`; every other
/// control character is rejected because `KEYEVENTF_UNICODE` cannot
/// deliver it reliably.
pub(super) fn desktop_text_events(text: &str) -> Result<Vec<TextEvent>, String> {
    if text.is_empty() {
        return Err(String::from("text is empty"));
    }
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(TextEvent::Press(VK_RETURN));
            }
            '\n' => out.push(TextEvent::Press(VK_RETURN)),
            '\t' => out.push(TextEvent::Press(VK_TAB)),
            c if c.is_control() => {
                return Err(format!(
                    "unsupported control character U+{:04X} in text",
                    u32::from(c)
                ));
            }
            c => {
                let mut buf = [0u16; 2];
                for &unit in c.encode_utf16(&mut buf).iter() {
                    out.push(TextEvent::Unit(unit));
                }
            }
        }
    }
    Ok(out)
}

/// Map a desktop button name to down/up inputs plus a double-click flag.
/// `middle` is a desktop-only addition; the single-window allowlist in
/// `super::button_inputs` is unchanged.
fn desktop_button_inputs(name: &str) -> Result<(INPUT, INPUT, bool), String> {
    let (down_flag, up_flag, double) = match name {
        "left" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, false),
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, false),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, false),
        "double" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, true),
        _ => return Err(format!("button is not allowed: {name}")),
    };
    Ok((mouse_input(down_flag, 0), mouse_input(up_flag, 0), double))
}

// ---------------------------------------------------------------------------
// Key chords
// ---------------------------------------------------------------------------

/// A validated chord: modifiers to hold, in the order written, plus the
/// one key to press and release under them.
pub(super) struct Chord {
    pub(super) modifiers: Vec<u16>,
    pub(super) key: u16,
}

impl Chord {
    /// Recognize Ctrl+Alt with any aliases and either modifier order.
    fn ctrl_alt_only(&self) -> bool {
        let (mut ctrl, mut alt) = (false, false);
        for &vk in &self.modifiers {
            match modifier_class(vk) {
                Some(ModClass::Ctrl) => ctrl = true,
                Some(ModClass::Alt) => alt = true,
                _ => return false,
            }
        }
        ctrl && alt
    }
}

/// Canonical modifier class of a virtual-key code, for the
/// reserved-combination check; left and right variants fold together.
#[derive(Clone, Copy)]
enum ModClass {
    Ctrl,
    Alt,
    Shift,
    Win,
}

fn modifier_class(vk: u16) -> Option<ModClass> {
    Some(match vk {
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => ModClass::Ctrl,
        VK_MENU | VK_LMENU | VK_RMENU => ModClass::Alt,
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT => ModClass::Shift,
        VK_LWIN | VK_RWIN => ModClass::Win,
        _ => return None,
    })
}

/// Parse chord notation: `modifier+modifier+key`, case-insensitive.
/// Examples: `ctrl+shift+s`, `win+e`, `alt+tab`, `ctrl+c`, `alt+f4`.
/// A lone modifier (`win`, `ctrl`, ...) is a press of that key itself.
pub(super) fn parse_desktop_key(spec: &str) -> Result<Chord, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(String::from("key is empty"));
    }
    if spec.len() > MAX_CHORD_LEN {
        return Err(String::from("key specification is too long"));
    }
    let mut modifiers: Vec<u16> = Vec::new();
    let mut key: Option<u16> = None;
    for token in spec.to_ascii_lowercase().split('+') {
        let token = token.trim();
        if token.is_empty() {
            return Err(String::from(
                "empty key name in chord; the `+` key is spelled `plus`",
            ));
        }
        if let Some(vk) = modifier_vk(token) {
            if key.is_some() {
                return Err(String::from("modifiers must come before the key"));
            }
            if !modifiers.contains(&vk) {
                modifiers.push(vk);
            }
        } else if let Some(vk) = named_key_vk(token) {
            if key.replace(vk).is_some() {
                return Err(format!("a chord holds exactly one key: `{spec}`"));
            }
        } else {
            return Err(format!("unknown key name `{token}`"));
        }
    }
    // An all-modifier chord taps its last modifier under the rest.
    let key = match key {
        Some(vk) => vk,
        None => modifiers
            .pop()
            .ok_or_else(|| String::from("key is empty"))?,
    };
    let chord = Chord { modifiers, key };
    if chord.key == VK_DELETE && chord.ctrl_alt_only() {
        return Err(String::from("Windows requires physical Ctrl+Alt+Delete"));
    }
    if chord.key == VK_F10 && chord.ctrl_alt_only() {
        return Err(String::from(
            "ctrl+alt+f10 is reserved for the PixPilot emergency stop",
        ));
    }
    Ok(chord)
}

/// Virtual-key code for a modifier name, including common aliases.
fn modifier_vk(name: &str) -> Option<u16> {
    Some(match name {
        "ctrl" | "control" | "ctl" => VK_CONTROL,
        "lctrl" | "lcontrol" => VK_LCONTROL,
        "rctrl" | "rcontrol" => VK_RCONTROL,
        "alt" | "option" => VK_MENU,
        "lalt" => VK_LMENU,
        "ralt" | "altgr" => VK_RMENU,
        "shift" => VK_SHIFT,
        "lshift" => VK_LSHIFT,
        "rshift" => VK_RSHIFT,
        "win" | "meta" | "super" | "cmd" | "command" | "lwin" => VK_LWIN,
        "rwin" => VK_RWIN,
        _ => return None,
    })
}

/// Virtual-key code for a non-modifier key name.
///
/// Single characters take their US-layout key (`a`, `5`, `;`, `[`, ...);
/// the shifted characters are not implied (`shift+=` for `+`). Names
/// cover function keys `f1`-`f24`, navigation, editing, lock and
/// multimedia-free named keys, `numpad0`-`numpad9` and the numpad
/// operators.
fn named_key_vk(name: &str) -> Option<u16> {
    if name.len() == 1 {
        return single_char_vk(name.as_bytes()[0]);
    }
    if let Some(vk) = function_key(name) {
        return Some(vk);
    }
    if let Some(vk) = numpad_digit(name) {
        return Some(vk);
    }
    Some(match name {
        "enter" | "return" => VK_RETURN,
        "escape" | "esc" => VK_ESCAPE,
        "backspace" => VK_BACK,
        "tab" => VK_TAB,
        "space" | "spacebar" => VK_SPACE,
        "insert" | "ins" => VK_INSERT,
        "delete" | "del" => VK_DELETE,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" | "prior" => VK_PRIOR,
        "pagedown" | "pagedn" | "pgdn" | "next" => VK_NEXT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "capslock" | "caps" => VK_CAPITAL,
        "numlock" => VK_NUMLOCK,
        "scrolllock" => VK_SCROLL,
        "pause" | "break" => VK_PAUSE,
        "printscreen" | "prtsc" | "snapshot" => VK_SNAPSHOT,
        "apps" | "contextmenu" => VK_APPS,
        "multiply" | "nummult" => VK_MULTIPLY,
        "add" | "numadd" => VK_ADD,
        "subtract" | "numsub" => VK_SUBTRACT,
        "separator" => VK_SEPARATOR,
        "decimal" | "numdec" => VK_DECIMAL,
        "divide" | "numdiv" => VK_DIVIDE,
        "plus" | "equal" | "equals" => VK_OEM_PLUS,
        "minus" | "hyphen" => VK_OEM_MINUS,
        "comma" => VK_OEM_COMMA,
        "period" | "dot" => VK_OEM_PERIOD,
        "slash" => VK_OEM_2,
        "backslash" => VK_OEM_5,
        "semicolon" => VK_OEM_1,
        "quote" | "apostrophe" => VK_OEM_7,
        "backquote" | "backtick" | "grave" => VK_OEM_3,
        "lbracket" | "openbracket" => VK_OEM_4,
        "rbracket" | "closebracket" => VK_OEM_6,
        "oem102" => VK_OEM_102,
        _ => return None,
    })
}

/// `f1`-`f24`.
fn function_key(name: &str) -> Option<u16> {
    let n: u16 = name.strip_prefix('f')?.parse().ok()?;
    (1..=24).contains(&n).then(|| VK_F1 + (n - 1))
}

/// `numpad0`-`numpad9`.
fn numpad_digit(name: &str) -> Option<u16> {
    let n: u16 = name.strip_prefix("numpad")?.parse().ok()?;
    (n <= 9).then(|| VK_NUMPAD0 + n)
}

/// US-layout virtual-key code of a single character.
fn single_char_vk(c: u8) -> Option<u16> {
    Some(match c {
        b'a'..=b'z' | b'A'..=b'Z' => u16::from(c.to_ascii_uppercase()),
        b'0'..=b'9' => u16::from(c),
        b'-' => VK_OEM_MINUS,
        b'=' | b'+' => VK_OEM_PLUS,
        b'[' => VK_OEM_4,
        b']' => VK_OEM_6,
        b';' => VK_OEM_1,
        b'\'' => VK_OEM_7,
        b'`' => VK_OEM_3,
        b',' => VK_OEM_COMMA,
        b'.' => VK_OEM_PERIOD,
        b'/' => VK_OEM_2,
        b'\\' => VK_OEM_5,
        _ => return None,
    })
}

/// Virtual keys that need `KEYEVENTF_EXTENDEDKEY` to reach applications
/// as their extended (non-numpad or right-side) variants.
fn is_extended(vk: u16) -> bool {
    matches!(
        vk,
        VK_LWIN
            | VK_RWIN
            | VK_APPS
            | VK_RCONTROL
            | VK_RMENU
            | VK_SNAPSHOT
            | VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_NUMLOCK
            | VK_PAUSE
            | VK_DIVIDE
    )
}

/// Keyboard input with the extended-key flag derived from the VK.
fn key_input(vk: u16, up: bool) -> INPUT {
    let mut flags = if up { KEYEVENTF_KEYUP } else { 0 };
    if is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::{button_inputs, key_vk, validated_text};
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn monitor_points_cover_gaps_and_negative_origins() {
        let side_by_side = [rect(0, 0, 1920, 1080), rect(1920, 0, 3840, 1080)];
        assert!(point_in_monitors(0, 0, &side_by_side));
        assert!(point_in_monitors(3839, 1079, &side_by_side));
        assert!(!point_in_monitors(3840, 0, &side_by_side));
        assert!(!point_in_monitors(-1, 500, &side_by_side));

        // Different heights: the bounding box contains real gaps.
        let stacked = [rect(0, 0, 1920, 1080), rect(1920, 200, 3840, 1280)];
        assert!(point_in_monitors(1920, 200, &stacked));
        assert!(point_in_monitors(3839, 1279, &stacked));
        assert!(!point_in_monitors(1920, 0, &stacked));
        assert!(!point_in_monitors(3000, 1280, &stacked));

        // A monitor left of and above the primary: negative origins.
        let negative = [rect(-1920, -1080, 0, 0), rect(0, 0, 1920, 1080)];
        assert!(point_in_monitors(-1, -1, &negative));
        assert!(point_in_monitors(-1920, -1080, &negative));
        assert!(!point_in_monitors(-1921, 0, &negative));
        assert!(!point_in_monitors(0, -1, &negative));
    }

    #[test]
    fn bounds_report_physical_geometry() {
        let v = desktop_bounds();
        for k in ["x", "y", "width", "height"] {
            assert!(v[k].is_i64(), "missing integer `{k}`");
        }
        let Some(monitors) = v["monitors"].as_array() else {
            panic!("monitors must be an array");
        };
        let (vx, vy) = (v["x"].as_i64().unwrap_or(0), v["y"].as_i64().unwrap_or(0));
        let (vw, vh) = (
            v["width"].as_i64().unwrap_or(0),
            v["height"].as_i64().unwrap_or(0),
        );
        assert!(vw >= 0 && vh >= 0);
        for m in monitors {
            for k in ["x", "y", "width", "height"] {
                assert!(m[k].is_i64(), "monitor missing integer `{k}`");
            }
            let (mx, my) = (m["x"].as_i64().unwrap_or(0), m["y"].as_i64().unwrap_or(0));
            let (mw, mh) = (
                m["width"].as_i64().unwrap_or(0),
                m["height"].as_i64().unwrap_or(0),
            );
            assert!(mw > 0 && mh > 0);
            if vw > 0 && vh > 0 {
                assert!(
                    mx >= vx && mx + mw <= vx + vw && my >= vy && my + mh <= vy + vh,
                    "monitor {mx},{my} {mw}x{mh} outside the virtual rect {vx},{vy} {vw}x{vh}"
                );
            }
        }
    }

    #[test]
    fn scroll_chunks_split_beyond_the_cap() {
        let chunks = |steps| scroll_chunks(steps).unwrap().collect::<Vec<_>>();
        assert_eq!(chunks(1), vec![1]);
        assert_eq!(chunks(-7), vec![-7]);
        assert_eq!(chunks(SCROLL_CHUNK), vec![SCROLL_CHUNK]);
        assert_eq!(
            chunks(SCROLL_CHUNK * 2 + 10),
            vec![SCROLL_CHUNK, SCROLL_CHUNK, 10]
        );
        assert_eq!(
            chunks(-(SCROLL_CHUNK * 2 + 10)),
            vec![-SCROLL_CHUNK, -SCROLL_CHUNK, -10]
        );
        assert_eq!(chunks(1201).iter().sum::<i32>(), 1201);
        assert!(scroll_chunks(0).is_err());
        assert_eq!(scroll_chunks(i32::MIN).unwrap().next(), Some(-SCROLL_CHUNK));
    }

    #[test]
    fn text_events_normalize_newlines_and_tabs() {
        use TextEvent::{Press, Unit};
        assert_eq!(
            desktop_text_events("ab").unwrap(),
            vec![Unit(u16::from(b'a')), Unit(u16::from(b'b'))]
        );
        for newline in ["a\r\nb", "a\nb", "a\rb"] {
            assert_eq!(
                desktop_text_events(newline).unwrap(),
                vec![
                    Unit(u16::from(b'a')),
                    Press(VK_RETURN),
                    Unit(u16::from(b'b'))
                ],
                "{newline:?} must normalize to one Return"
            );
        }
        assert_eq!(desktop_text_events("\t").unwrap(), vec![Press(VK_TAB)]);
        assert_eq!(
            desktop_text_events("\u{1f980}").unwrap(),
            vec![Unit(0xD83E), Unit(0xDD80)]
        );
        assert!(desktop_text_events("bell\u{7}").is_err());
        assert!(desktop_text_events("nul\u{0}").is_err());
        assert!(desktop_text_events("").is_err());
        // No per-window 512-unit cutoff in desktop mode.
        assert!(desktop_text_events(&"x".repeat(5000)).is_ok());
    }

    #[test]
    fn chord_parsing_is_naturally_ordered() {
        let c = parse_desktop_key("ctrl+shift+s").expect("parses");
        assert_eq!(c.modifiers, [VK_CONTROL, VK_SHIFT]);
        assert_eq!(c.key, u16::from(b'S'));
        let c = parse_desktop_key("shift+ctrl+s").expect("parses");
        assert_eq!(c.modifiers, [VK_SHIFT, VK_CONTROL]);
        let c = parse_desktop_key("win+e").expect("parses");
        assert_eq!(c.modifiers, [VK_LWIN]);
        assert_eq!(c.key, u16::from(b'E'));
        let c = parse_desktop_key("alt+tab").expect("parses");
        assert_eq!(c.modifiers, [VK_MENU]);
        assert_eq!(c.key, VK_TAB);
        let c = parse_desktop_key("ctrl+c").expect("parses");
        assert_eq!(c.modifiers, [VK_CONTROL]);
        assert_eq!(c.key, u16::from(b'C'));
    }

    #[test]
    fn modifier_aliases_and_case_parse() {
        for spec in [
            "control+c",
            "ctl+c",
            "CTRL+C",
            "Alt+F4",
            "meta+e",
            "super+e",
            "cmd+e",
            "command+e",
            "option+tab",
            "lctrl+rshift+x",
            "altgr+b",
            " win + e ",
        ] {
            assert!(parse_desktop_key(spec).is_ok(), "{spec:?} must parse");
        }
    }

    #[test]
    fn lone_modifier_is_a_key_press() {
        let c = parse_desktop_key("win").expect("parses");
        assert_eq!(c.modifiers, [0u16; 0]);
        assert_eq!(c.key, VK_LWIN);
        let c = parse_desktop_key("ctrl").expect("parses");
        assert_eq!(c.modifiers, [0u16; 0]);
        assert_eq!(c.key, VK_CONTROL);
        let c = parse_desktop_key("ctrl+shift").expect("parses");
        assert_eq!(c.modifiers, [VK_CONTROL]);
        assert_eq!(c.key, VK_SHIFT);
    }

    #[test]
    fn punctuation_function_and_named_keys_parse() {
        for (name, vk) in [
            ("f1", VK_F1),
            ("f24", VK_F1 + 23),
            ("escape", VK_ESCAPE),
            ("esc", VK_ESCAPE),
            ("enter", VK_RETURN),
            ("return", VK_RETURN),
            ("backspace", VK_BACK),
            ("space", VK_SPACE),
            ("pageup", VK_PRIOR),
            ("pgup", VK_PRIOR),
            ("pagedown", VK_NEXT),
            ("insert", VK_INSERT),
            ("delete", VK_DELETE),
            ("del", VK_DELETE),
            ("home", VK_HOME),
            ("end", VK_END),
            ("up", VK_UP),
            ("down", VK_DOWN),
            ("left", VK_LEFT),
            ("right", VK_RIGHT),
            ("-", VK_OEM_MINUS),
            ("=", VK_OEM_PLUS),
            ("plus", VK_OEM_PLUS),
            ("[", VK_OEM_4),
            ("]", VK_OEM_6),
            (";", VK_OEM_1),
            ("'", VK_OEM_7),
            ("`", VK_OEM_3),
            (",", VK_OEM_COMMA),
            (".", VK_OEM_PERIOD),
            ("/", VK_OEM_2),
            ("\\", VK_OEM_5),
            ("numpad0", VK_NUMPAD0),
            ("numpad9", VK_NUMPAD0 + 9),
            ("capslock", VK_CAPITAL),
            ("numlock", VK_NUMLOCK),
            ("scrolllock", VK_SCROLL),
            ("pause", VK_PAUSE),
            ("printscreen", VK_SNAPSHOT),
            ("apps", VK_APPS),
            ("multiply", VK_MULTIPLY),
            ("add", VK_ADD),
            ("subtract", VK_SUBTRACT),
            ("decimal", VK_DECIMAL),
            ("divide", VK_DIVIDE),
        ] {
            let c = parse_desktop_key(name).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(c.key, vk, "{name}");
            assert!(c.modifiers.is_empty(), "{name}");
        }
    }

    #[test]
    fn reserved_emergency_stop_is_refused() {
        for spec in [
            "ctrl+alt+f10",
            "alt+ctrl+f10",
            "control+alt+f10",
            "CTRL+ALT+F10",
            "lctrl+ralt+f10",
            "ctrl+alt+f10+f10",
            "ctrl+alt+delete",
        ] {
            assert!(parse_desktop_key(spec).is_err(), "{spec:?} must be refused");
        }
        for spec in [
            "ctrl+alt+f9",
            "ctrl+alt+shift+f10",
            "ctrl+shift+alt+f10",
            "ctrl+alt",
            "f10",
            "shift+f10",
        ] {
            assert!(parse_desktop_key(spec).is_ok(), "{spec:?} must parse");
        }
    }

    #[test]
    fn malformed_chords_are_refused() {
        for spec in [
            "", "+", "ctrl+", "+ctrl", "ctrl++s", "ctrl++", "hyper+x", "f25", "f0", "ctrl s",
            "numpad10", "bogus", "s+ctrl", "ctrl+s+x",
        ] {
            assert!(parse_desktop_key(spec).is_err(), "{spec:?} must be refused");
        }
        assert!(parse_desktop_key(&"ctrl+".repeat(30)).is_err());
    }

    #[test]
    fn validator_shares_the_chord_rules() {
        assert!(validate_desktop_key("ctrl+shift+s").is_ok());
        assert!(validate_desktop_key("alt+f4").is_ok());
        assert!(validate_desktop_key("win").is_ok());
        assert!(validate_desktop_key("numpad5").is_ok());
        assert!(validate_desktop_key("ctrl+alt+f10").is_err());
        assert!(validate_desktop_key("").is_err());
        assert!(validate_desktop_key("ctrl++").is_err());
    }

    #[test]
    fn extended_flags_match_the_os_layout() {
        for vk in [
            VK_LEFT,
            VK_RIGHT,
            VK_UP,
            VK_DOWN,
            VK_HOME,
            VK_END,
            VK_PRIOR,
            VK_NEXT,
            VK_INSERT,
            VK_DELETE,
            VK_RCONTROL,
            VK_RMENU,
            VK_LWIN,
            VK_RWIN,
            VK_APPS,
            VK_SNAPSHOT,
            VK_NUMLOCK,
            VK_DIVIDE,
        ] {
            assert!(is_extended(vk), "VK {vk:#04x} must be extended");
        }
        for vk in [
            VK_RETURN,
            VK_TAB,
            VK_ESCAPE,
            VK_BACK,
            VK_SPACE,
            VK_CONTROL,
            VK_MENU,
            VK_SHIFT,
            VK_LMENU,
            VK_LCONTROL,
            VK_LSHIFT,
            u16::from(b'A'),
            u16::from(b'5'),
            VK_F1,
            VK_F10,
            VK_OEM_MINUS,
            VK_NUMPAD0,
        ] {
            assert!(!is_extended(vk), "VK {vk:#04x} must not be extended");
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn key_inputs_carry_extended_flags() {
        let down = key_input(VK_RIGHT, false);
        assert_eq!(down.r#type, INPUT_KEYBOARD);
        // SAFETY: reads the union field the constructor just wrote.
        unsafe {
            assert_eq!(down.Anonymous.ki.dwFlags, KEYEVENTF_EXTENDEDKEY);
        }
        let up = key_input(VK_RIGHT, true);
        // SAFETY: same as above.
        unsafe {
            assert_eq!(
                up.Anonymous.ki.dwFlags,
                KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
            );
        }
        let plain = key_input(u16::from(b'A'), false);
        // SAFETY: same as above.
        unsafe {
            assert_eq!(plain.Anonymous.ki.dwFlags, 0);
        }
    }

    #[test]
    fn every_action_denies_without_a_grant() {
        let deny = || false;
        assert!(perform_desktop(Action::Move(0, 0), &deny).is_err());
        assert!(perform_desktop(Action::Click(0, 0, String::from("left")), &deny).is_err());
        assert!(perform_desktop(Action::Click(0, 0, String::from("middle")), &deny).is_err());
        assert!(perform_desktop(Action::Click(0, 0, String::from("double")), &deny).is_err());
        assert!(perform_desktop(Action::Drag(0, 0, 5, 5), &deny).is_err());
        assert!(perform_desktop(Action::Scroll(0, 0, 3), &deny).is_err());
        assert!(perform_desktop(Action::Scroll(0, 0, -300), &deny).is_err());
        assert!(perform_desktop(Action::Text(String::from("x")), &deny).is_err());
        assert!(perform_desktop(Action::Key(String::from("ctrl+c")), &deny).is_err());
        assert!(perform_desktop(Action::Key(String::from("alt+f4")), &deny).is_err());
    }

    #[test]
    fn invalid_input_fails_before_any_injection() {
        // These reject before the guard is even built, so a live grant
        // still sends nothing.
        let grant = || true;
        assert!(perform_desktop(Action::Scroll(0, 0, 0), &grant).is_err());
        assert!(perform_desktop(Action::Key(String::from("ctrl+alt+f10")), &grant).is_err());
        assert!(perform_desktop(Action::Key(String::from("bogus")), &grant).is_err());
        assert!(perform_desktop(Action::Click(0, 0, String::from("bogus")), &grant).is_err());
        assert!(perform_desktop(Action::Text(String::new()), &grant).is_err());
        assert!(perform_desktop(Action::Text(String::from("bell\u{7}")), &grant).is_err());
    }

    #[test]
    fn revoked_grant_stops_the_guard() {
        let live = std::cell::Cell::new(true);
        let auth = || live.get();
        let guard =
            DesktopGuard::begin(&auth, false, false, ACTION_BUDGET).expect("grant accepted");
        assert!(guard.check().is_ok());
        live.set(false);
        assert!(guard.check().is_err());
    }

    #[test]
    fn the_per_window_path_is_not_widened() {
        // The single-window allowlists stay narrow: chords, function
        // keys, the middle button, newlines and long text all remain
        // rejected there.
        for name in ["ctrl+s", "f1", "win", "middle", "ENTER"] {
            assert!(key_vk(name).is_err(), "{name} must stay rejected");
        }
        assert!(button_inputs("middle").is_err());
        assert!(button_inputs("left").is_ok());
        assert!(validated_text(&"x".repeat(513)).is_err());
        assert!(validated_text("line\nbreak").is_err());
        assert!(validated_text("tab\there").is_err());
    }
}
