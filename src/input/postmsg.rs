//! Message-level (background) input backend: actions posted into a
//! window's message queue instead of synthesized through `SendInput`.
//!
//! The physical cursor never moves and focus never changes, so the agent
//! can act on windows that stay in the background - occluded, unfocused
//! or on another monitor - while the user keeps working. The trade-offs
//! are inherent to synthesized messages and are reported honestly:
//!
//! * Applications choose whether to honor posted input. Classic Win32
//!   controls and many toolkits do; some (Chromium-family windows,
//!   games, apps that read `GetAsyncKeyState`) ignore them.
//! * UIPI still applies: messages into an elevated process are filtered
//!   by the OS, and `PostMessageW` cannot report that.
//! * Success means "posted", not "the app reacted" - verify the effect
//!   with a screenshot afterwards.
//!
//! Targeting: [`Target::Window`] takes an id from [`super::windows`]
//! (client-relative coordinates, the same identity re-validation as the
//! `SendInput` path) and [`Target::Point`] takes a virtual-screen point
//! and resolves the window under it with `WindowFromPoint`. Pointer
//! actions resolve the deepest visible child under the point; keyboard
//! actions go to the control that holds the focus *inside the target
//! thread* (`GetGUIThreadInfo`), falling back to the top window.
//!
//! `PixPilot` consent surfaces can never be targeted: the eligibility
//! rules reject them by class, and resolved children are checked again
//! through the owner-chain walk shared with the desktop backend.
//!
//! Every step re-checks a fresh `authorized()` grant and the liveness of
//! the target window. Foreground state and user-held keys/buttons are
//! deliberately *not* checked here: running while the user works is the
//! entire point of this backend.

use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC, MapVirtualKeyW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, ChildWindowFromPointEx, GA_ROOT, GUITHREADINFO,
    GetAncestor, GetGUIThreadInfo, GetWindowThreadProcessId, PostMessageW, WHEEL_DELTA, WM_CHAR,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WindowFromPoint,
};

use super::desktop::{TextEvent, desktop_text_events, parse_desktop_key, window_is_consent};
use super::{
    ACTION_BUDGET, Action, DRAG_BUDGET, DRAG_STEP_MS, drag_steps, eligibility, lerp_i32, resolve,
};

/// Maximum detents per posted `WM_MOUSEWHEEL` (mirrors the desktop cap).
const SCROLL_CHUNK: i32 = 120;
/// Streaming budget for a background text dispatch.
const TEXT_BUDGET: Duration = Duration::from_secs(30);
/// Delay between the two halves of a posted double click.
const DOUBLE_CLICK_GAP_MS: u64 = 10;
/// Bound on the child-window descent when resolving a point.
const CHILD_WALK: usize = 8;
/// `MK_*` held-button flags for mouse-message `wParam` (windows-sys
/// does not export them).
const MK_LBUTTON: WPARAM = 0x0001;
const MK_RBUTTON: WPARAM = 0x0002;
const MK_MBUTTON: WPARAM = 0x0010;

/// Which window a background action targets.
pub enum Target {
    /// A window id produced by [`super::windows`]; pointer coordinates
    /// are relative to its client area.
    Window(String),
    /// Whatever window sits under this virtual-screen point.
    Point(i32, i32),
    /// An exact element from an `elements` snapshot: `id` is the dump's
    /// window id when it had one (point/screen dumps leave it `None`
    /// and the root is found through the element's native handle),
    /// `scope_hwnd` the HWND the dump was built from (`0` = desktop
    /// root) and `path` the child-index chain down to the element.
    /// Pointer coordinates stay screen-space for the message fallback.
    /// `label` is the element's printed `elements` line, echoed back in
    /// the action result so the caller can verify what was activated.
    Element {
        id: Option<String>,
        scope_hwnd: isize,
        path: Box<[i32]>,
        label: String,
    },
}

/// Perform one background action against `target`.
///
/// Clicks first offer the hit element to UI Automation
/// (`uia::activate_at`): a semantic `Invoke` or `Toggle` on the control
/// is more reliable than a synthesized `WM_LBUTTONDOWN/UP` pair when the
/// application exposes it. When UIA has no actionable pattern the call
/// falls back to posting messages. The returned [`super::Outcome`]
/// carries the backend that ran (`"uia"` or `"message"`), the title of
/// the window the action resolved to, and the snapshot label of an
/// `element` target, for the action result.
///
/// # Errors
/// Returns a description when authorization is missing or revoked, the
/// window id is stale, the target resolved to a `PixPilot` consent
/// surface or an ineligible window, a coordinate lies outside the client
/// area, the content fails the allowlists, the action budget elapses, or
/// posting a message fails.
pub fn perform(
    target: &Target,
    action: &Action,
    authorized: &dyn Fn() -> bool,
) -> Result<super::Outcome, String> {
    let element_label = match target {
        Target::Element { label, .. } => Some(label.clone()),
        _ => None,
    };
    let resolved = resolve_target(target, action)?;
    let window = Some(super::window_text(resolved.root));
    let done = |backend: &'static str, element: Option<String>| super::Outcome {
        backend,
        window: window.clone(),
        element,
    };
    match action {
        Action::Click(x, y, button) => {
            let screen = resolved.screen_point(*x, *y)?;
            // An `element` target already knows its label; a coordinate
            // click reports the control under the point instead (issue
            // #23: a stale coordinate must be visible in the result).
            let hit_label = element_label.or_else(|| super::uia::name_at(screen, resolved.root));
            // An `element` target activates that exact element - no
            // hit-test at all, so nothing under or over the pointer can
            // redirect it. A `window` target resolves the element inside
            // that window's own tree: a screen hit-test would find
            // whatever covers the point (including this app's armed
            // indicator), issue #15. A `point` target keeps screen
            // semantics.
            let activated = button == "left"
                && match &resolved.element {
                    Some(el) => super::uia::activate_element(el, resolved.root),
                    None if resolved.by_screen_point => {
                        super::uia::activate_at(screen, resolved.root)
                    }
                    None => super::uia::activate_in(screen, resolved.root),
                };
            if activated {
                return Ok(done("uia", hit_label));
            }
            let pt = resolved.hit_client(screen)?;
            click(&resolved, pt, button, authorized).map(|()| done("message", hit_label))
        }
        Action::Scroll(x, y, detents) => {
            let screen = resolved.screen_point(*x, *y)?;
            scroll(&resolved, screen, *detents, authorized).map(|()| done("message", element_label))
        }
        Action::Move(x, y) => {
            let screen = resolved.screen_point(*x, *y)?;
            let pt = resolved.hit_client(screen)?;
            move_pointer(&resolved, pt, authorized).map(|()| done("message", element_label))
        }
        Action::Drag(x1, y1, x2, y2) => {
            resolved.screen_point(*x1, *y1)?;
            resolved.screen_point(*x2, *y2)?;
            drag(&resolved, *x1, *y1, *x2, *y2, authorized).map(|()| done("message", element_label))
        }
        Action::Text(text) => {
            type_text(&resolved, text, authorized).map(|()| done("message", element_label))
        }
        Action::Key(spec) => {
            chord(&resolved, spec, authorized).map(|()| done("message", element_label))
        }
    }
}

// ---------------------------------------------------------------------------
// Target resolution
// ---------------------------------------------------------------------------

/// A resolved target: the top-level window plus the specific child a
/// pointer or keyboard action should post to.
struct Resolved {
    /// Top-level window; guarded for liveness and keyboard fallback.
    root: HWND,
    /// Deepest child under the action point for pointer actions, or the
    /// control with the target thread's focus for keyboard actions.
    hit: HWND,
    /// Client area size of `root` (bounds for client-relative coords).
    client: (i32, i32),
    /// Whether the caller passed virtual-screen coordinates already
    /// (`Target::Point`) instead of `root`-client-relative ones.
    by_screen_point: bool,
    /// The re-resolved element for `Target::Element` clicks.
    element: Option<windows::Win32::UI::Accessibility::IUIAutomationElement>,
}

impl Resolved {
    /// Action coordinates mapped to a virtual-screen point, with the
    /// client-area bounds check for `Target::Window`.
    fn screen_point(&self, x: i32, y: i32) -> Result<POINT, String> {
        if self.by_screen_point {
            Ok(POINT { x, y })
        } else {
            let (w, h) = self.client;
            if w <= 0 || h <= 0 {
                return Err(String::from("target has no client area"));
            }
            if !(0..w).contains(&x) || !(0..h).contains(&y) {
                return Err(format!(
                    "point ({x}, {y}) is outside the client area ({w}x{h})"
                ));
            }
            super::client_to_screen(self.root, x, y)
        }
    }

    /// A virtual-screen point mapped into `self.hit` client space.
    fn hit_client(&self, screen: POINT) -> Result<POINT, String> {
        screen_to_client(self.hit, screen)
    }
}

/// Resolve `target` to a live, eligible, consent-free window pair.
/// Pointer actions hit-test once at resolution; later steps reuse the
/// same child (the point does not move while posting). Keyboard
/// actions aim at the control that holds the focus in the target
/// thread, or at the window a `Target::Point` resolved to.
fn resolve_target(target: &Target, action: &Action) -> Result<Resolved, String> {
    match target {
        Target::Window(id) => {
            let (root, window) = resolve(id)?;
            let client = (window.width, window.height);
            let hit = match action {
                Action::Click(x, y, _) | Action::Scroll(x, y, _) | Action::Move(x, y) => {
                    let hit = deepest_child_at(root, client_screen(root, *x, *y, client)?);
                    if hit.is_null() { root } else { hit }
                }
                Action::Drag(x1, y1, _, _) => {
                    let hit = deepest_child_at(root, client_screen(root, *x1, *y1, client)?);
                    if hit.is_null() { root } else { hit }
                }
                Action::Text(_) | Action::Key(_) => focus_window(root).unwrap_or(root),
            };
            ensure_consent_free(root, hit)?;
            Ok(Resolved {
                root,
                hit,
                client,
                by_screen_point: false,
                element: None,
            })
        }
        Target::Point(x, y) => {
            let hit = hit_window(*x, *y)?;
            let root = root_window(hit);
            eligibility(root).map_err(|e| format!("target window: {e}"))?;
            crate::integrity::check_window(root)?;
            let client = super::client_size(root);
            ensure_consent_free(root, hit)?;
            Ok(Resolved {
                root,
                hit,
                client,
                by_screen_point: true,
                element: None,
            })
        }
        Target::Element {
            id,
            scope_hwnd,
            path,
            ..
        } => {
            // Re-walk the dump's child-index path: the element itself
            // answers whether it still exists (COM objects cannot be
            // held across the request boundary, issue #15).
            let el = super::uia::element_at_path(*scope_hwnd as HWND, path)
                .ok_or_else(|| String::from("element moved or vanished; call `elements` again"))?;
            let root = match id {
                Some(id) => resolve(id)?.0,
                None => super::uia::native_root(&el)
                    .ok_or_else(|| String::from("element has no top-level window"))?,
            };
            eligibility(root).map_err(|e| format!("target window: {e}"))?;
            crate::integrity::check_window(root)?;
            let client = super::client_size(root);
            // The element's live centre drives the message fallback.
            let pt = match action {
                Action::Click(x, y, _) | Action::Move(x, y) | Action::Scroll(x, y, _) => {
                    POINT { x: *x, y: *y }
                }
                Action::Drag(x1, y1, _, _) => POINT { x: *x1, y: *y1 },
                Action::Text(_) | Action::Key(_) => POINT { x: 0, y: 0 },
            };
            let hit = match action {
                Action::Click(..) | Action::Move(..) | Action::Scroll(..) | Action::Drag(..) => {
                    let hit = deepest_child_at(root, pt);
                    if hit.is_null() { root } else { hit }
                }
                Action::Text(_) | Action::Key(_) => focus_window(root).unwrap_or(root),
            };
            ensure_consent_free(root, hit)?;
            Ok(Resolved {
                root,
                hit,
                client,
                by_screen_point: true,
                element: Some(el),
            })
        }
    }
}

/// Bounds-check a client point and map it to a screen point.
fn client_screen(root: HWND, x: i32, y: i32, (w, h): (i32, i32)) -> Result<POINT, String> {
    if w <= 0 || h <= 0 {
        return Err(String::from("target has no client area"));
    }
    if !(0..w).contains(&x) || !(0..h).contains(&y) {
        return Err(format!(
            "point ({x}, {y}) is outside the client area ({w}x{h})"
        ));
    }
    super::client_to_screen(root, x, y)
}

/// `hit` (and its top-level root) must not be a `PixPilot` surface.
fn ensure_consent_free(root: HWND, hit: HWND) -> Result<(), String> {
    if window_is_consent(root) || window_is_consent(hit) {
        return Err(String::from("the point targets a PixPilot consent surface"));
    }
    Ok(())
}

/// Deepest visible, enabled descendant of `root` under the screen
/// point, or `root` itself. `WindowFromPoint` cannot be used here: an
/// occluded `Target::Window` would resolve to the wrong window.
#[allow(unsafe_code)]
fn deepest_child_at(root: HWND, screen: POINT) -> HWND {
    let mut current = root;
    for _ in 0..CHILD_WALK {
        // SAFETY: `pt` is converted into `current`'s client space before
        // each descent; all calls are read-only hit-tests.
        unsafe {
            let mut pt = screen;
            if ScreenToClient(current, &raw mut pt) == 0 {
                break;
            }
            let child = ChildWindowFromPointEx(current, pt, CWP_SKIPINVISIBLE | CWP_SKIPDISABLED);
            if child.is_null() || child == current {
                break;
            }
            current = child;
        }
    }
    current
}

/// Window under a virtual-screen point (deepest hit).
#[allow(unsafe_code)]
fn hit_window(x: i32, y: i32) -> Result<HWND, String> {
    // SAFETY: read-only query; WindowFromPoint never returns hidden or
    // disabled windows.
    let hit = unsafe { WindowFromPoint(POINT { x, y }) };
    if hit.is_null() {
        Err(format!("no window at ({x}, {y})"))
    } else {
        Ok(hit)
    }
}

/// Top-level root of `hwnd`.
#[allow(unsafe_code)]
fn root_window(hwnd: HWND) -> HWND {
    // SAFETY: read-only query on a live handle.
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    if root.is_null() { hwnd } else { root }
}

/// The control that currently holds the focus inside `root`'s GUI
/// thread - where a real user typing would land.
#[allow(unsafe_code)]
fn focus_window(root: HWND) -> Option<HWND> {
    // SAFETY: `info` is a valid out struct we own; the thread id lookup
    // is read-only.
    unsafe {
        let tid = GetWindowThreadProcessId(root, std::ptr::null_mut());
        if tid == 0 {
            return None;
        }
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..std::mem::zeroed()
        };
        if GetGUIThreadInfo(tid, &raw mut info) == 0 || info.hwndFocus.is_null() {
            return None;
        }
        (GetAncestor(info.hwndFocus, GA_ROOT) == root).then_some(info.hwndFocus)
    }
}

/// `pt` expressed in `hwnd` client coordinates.
#[allow(unsafe_code)]
fn screen_to_client(hwnd: HWND, pt: POINT) -> Result<POINT, String> {
    let mut out = pt;
    // SAFETY: `out` is a valid in/out pointer to a POINT we own.
    unsafe {
        if ScreenToClient(hwnd, &raw mut out) == 0 {
            return Err(String::from("ScreenToClient failed"));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Guard
// ---------------------------------------------------------------------------

/// Per-step gate for posted actions: fresh grant, live window, in
/// budget. Unlike `ActionGuard`, foreground and user input state are
/// not part of the contract - posting to a background window is the
/// entire point of this backend.
struct MsgGuard<'a> {
    hwnd: HWND,
    authorized: &'a dyn Fn() -> bool,
    deadline: Instant,
}

impl<'a> MsgGuard<'a> {
    fn begin(
        hwnd: HWND,
        authorized: &'a dyn Fn() -> bool,
        budget: Duration,
    ) -> Result<Self, String> {
        let guard = Self {
            hwnd,
            authorized,
            deadline: Instant::now() + budget,
        };
        guard.check()?;
        Ok(guard)
    }

    fn check(&self) -> Result<(), String> {
        if !(self.authorized)() {
            return Err(String::from("authorization was revoked"));
        }
        if Instant::now() >= self.deadline {
            return Err(String::from("action budget elapsed"));
        }
        if !super::is_window(self.hwnd) {
            return Err(String::from("target window is gone"));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

fn click(
    resolved: &Resolved,
    pt: POINT,
    button: &str,
    authorized: &dyn Fn() -> bool,
) -> Result<(), String> {
    let (down, up, dbl, mk) = button_messages(button)?;
    let guard = MsgGuard::begin(resolved.root, authorized, ACTION_BUDGET)?;
    let lp = lparam_point(pt);
    for index in 0..=u8::from(dbl) {
        if index != 0 {
            std::thread::sleep(Duration::from_millis(DOUBLE_CLICK_GAP_MS));
        }
        guard.check()?;
        let first = if dbl && index != 0 {
            // Second half of a double click is the dedicated message.
            WM_LBUTTONDBLCLK
        } else {
            down
        };
        post(resolved.hit, first, mk, lp)?;
        post(resolved.hit, up, 0, lp)?;
    }
    Ok(())
}

fn move_pointer(
    resolved: &Resolved,
    pt: POINT,
    authorized: &dyn Fn() -> bool,
) -> Result<(), String> {
    let _guard = MsgGuard::begin(resolved.root, authorized, ACTION_BUDGET)?;
    post(resolved.hit, WM_MOUSEMOVE, 0, lparam_point(pt))
}

fn scroll(
    resolved: &Resolved,
    screen: POINT,
    detents: i32,
    authorized: &dyn Fn() -> bool,
) -> Result<(), String> {
    if detents == 0 {
        return Err(String::from("scroll needs a nonzero number of steps"));
    }
    let guard = MsgGuard::begin(resolved.root, authorized, ACTION_BUDGET)?;
    // WM_MOUSEWHEEL lParam is in *screen* coordinates, unlike every
    // other mouse message.
    let lp = lparam_point(screen);
    let mut rest = detents;
    while rest != 0 {
        let chunk = rest.clamp(-SCROLL_CHUNK, SCROLL_CHUNK);
        rest -= chunk;
        guard.check()?;
        let wp = ((chunk.saturating_mul(WHEEL_DELTA as i32) as u32) << 16) as WPARAM;
        post(resolved.hit, WM_MOUSEWHEEL, wp, lp)?;
    }
    Ok(())
}

fn drag(
    resolved: &Resolved,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    authorized: &dyn Fn() -> bool,
) -> Result<(), String> {
    let guard = MsgGuard::begin(resolved.root, authorized, DRAG_BUDGET)?;
    let steps = drag_steps(x1, y1, x2, y2);
    let hit_pt = |x: i32, y: i32| -> Result<POINT, String> {
        resolved.hit_client(resolved.screen_point(x, y)?)
    };
    let start = hit_pt(x1, y1)?;
    post(
        resolved.hit,
        WM_LBUTTONDOWN,
        MK_LBUTTON,
        lparam_point(start),
    )?;
    for step in 1..=steps {
        std::thread::sleep(Duration::from_millis(DRAG_STEP_MS));
        guard.check()?;
        let pt = hit_pt(lerp_i32(x1, x2, step, steps), lerp_i32(y1, y2, step, steps))?;
        post(resolved.hit, WM_MOUSEMOVE, MK_LBUTTON, lparam_point(pt))?;
    }
    let end = hit_pt(x2, y2)?;
    post(resolved.hit, WM_LBUTTONUP, 0, lparam_point(end))
}

fn type_text(resolved: &Resolved, text: &str, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    let events = desktop_text_events(text)?;
    let guard = MsgGuard::begin(resolved.root, authorized, TEXT_BUDGET)?;
    for event in events {
        guard.check()?;
        match event {
            TextEvent::Unit(unit) => post(resolved.hit, WM_CHAR, WPARAM::from(unit), 0)?,
            TextEvent::Press(vk) => {
                post(
                    resolved.hit,
                    WM_KEYDOWN,
                    WPARAM::from(vk),
                    keydown_lparam(vk),
                )?;
                post(resolved.hit, WM_KEYUP, WPARAM::from(vk), keyup_lparam(vk))?;
            }
        }
    }
    Ok(())
}

/// Posted chord: modifiers down, key down/up, modifiers up in reverse.
/// Applications that read key state with `GetAsyncKeyState` will not
/// see these; apps driven by their message queue will.
fn chord(resolved: &Resolved, spec: &str, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    let chord = parse_desktop_key(spec)?;
    let guard = MsgGuard::begin(resolved.root, authorized, ACTION_BUDGET)?;
    for &vk in &chord.modifiers {
        guard.check()?;
        post(
            resolved.hit,
            WM_KEYDOWN,
            WPARAM::from(vk),
            keydown_lparam(vk),
        )?;
    }
    guard.check()?;
    post(
        resolved.hit,
        WM_KEYDOWN,
        WPARAM::from(chord.key),
        keydown_lparam(chord.key),
    )?;
    post(
        resolved.hit,
        WM_KEYUP,
        WPARAM::from(chord.key),
        keyup_lparam(chord.key),
    )?;
    for &vk in chord.modifiers.iter().rev() {
        post(resolved.hit, WM_KEYUP, WPARAM::from(vk), keyup_lparam(vk))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Message construction
// ---------------------------------------------------------------------------

/// Button name to (down, up, double) message ids plus the `MK_*` flag
/// carried in `wParam` while the button is held.
fn button_messages(name: &str) -> Result<(u32, u32, bool, WPARAM), String> {
    match name {
        "left" => Ok((WM_LBUTTONDOWN, WM_LBUTTONUP, false, MK_LBUTTON)),
        "right" => Ok((WM_RBUTTONDOWN, WM_RBUTTONUP, false, MK_RBUTTON)),
        "middle" => Ok((WM_MBUTTONDOWN, WM_MBUTTONUP, false, MK_MBUTTON)),
        "double" => Ok((WM_LBUTTONDOWN, WM_LBUTTONUP, true, MK_LBUTTON)),
        _ => Err(format!("button is not allowed: {name}")),
    }
}

/// `WM_KEYDOWN` lParam: repeat 1, scan code, extended-key bit, context
/// and previous-state bits clear.
fn keydown_lparam(vk: u16) -> LPARAM {
    (1u32 | (scan_code(vk) << 16) | extended_bit(vk)) as LPARAM
}

/// `WM_KEYUP` lParam: same as down plus previous-state and transition.
fn keyup_lparam(vk: u16) -> LPARAM {
    (1u32 | (scan_code(vk) << 16) | extended_bit(vk) | (1u32 << 30) | (1u32 << 31)) as LPARAM
}

#[allow(unsafe_code)]
fn scan_code(vk: u16) -> u32 {
    // SAFETY: read-only key mapping query.
    unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) }
}

/// Bit 24 of key lParams marks extended keys (right-side modifiers,
/// arrows, navigation, numpad divide).
fn extended_bit(vk: u16) -> u32 {
    // VK_PRIOR..VK_DOWN, VK_INSERT, VK_DELETE, VK_APPS, VK_DIVIDE,
    // VK_RCONTROL, VK_RMENU.
    u32::from(matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5D | 0x6F | 0xA3 | 0xA5
    )) * (1 << 24)
}

fn lparam_point(pt: POINT) -> LPARAM {
    (((pt.y as u32) << 16) | (pt.x as u32 & 0xFFFF)) as LPARAM
}

/// Post `msg` to `hwnd`; a false return means the message queue
/// rejected it (window dying, queue full).
#[allow(unsafe_code)]
fn post(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Result<(), String> {
    // SAFETY: `hwnd` was revalidated this call; PostMessageW is
    // non-blocking and copies its arguments by value.
    unsafe {
        if PostMessageW(hwnd, msg, wparam, lparam) == 0 {
            Err(format!("PostMessage to {:#x} failed", hwnd as usize))
        } else {
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::LRESULT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetWindowTextLengthW, GetWindowTextW, MSG, PM_REMOVE, PeekMessageW, RegisterClassW,
        SW_SHOW, ShowWindow, TranslateMessage, WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW,
        WS_VISIBLE,
    };

    use crate::input::{class_name, current_pid, encode_id, query_process, register_test_window};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// A temporary window owned by the test process.
    struct TestWindow(HWND);

    impl TestWindow {
        #[allow(unsafe_code)]
        fn create(
            class: &str,
            style: u32,
            parent: HWND,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
        ) -> Result<Self, String> {
            // SAFETY: creates one window owned by this test process on
            // the test thread; nothing outside it is touched.
            unsafe {
                let class = wide(class);
                let title = wide("PixPilot postmsg test");
                let hwnd = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    title.as_ptr(),
                    style,
                    x,
                    y,
                    w,
                    h,
                    parent,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                if hwnd.is_null() {
                    return Err(String::from("CreateWindowExW failed"));
                }
                ShowWindow(hwnd, SW_SHOW);
                Ok(Self(hwnd))
            }
        }

        /// Window id in the same opaque format `windows()` produces.
        fn id(&self) -> String {
            let pid = current_pid();
            let created = query_process(pid).expect("own process").created;
            encode_id(self.0, pid, created, &class_name(self.0))
        }

        #[allow(unsafe_code)]
        fn text(&self) -> String {
            // SAFETY: buffers sized from the live window's own length.
            unsafe {
                let len = GetWindowTextLengthW(self.0);
                let mut buf = vec![0u16; len as usize + 1];
                let n = GetWindowTextW(self.0, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
                String::from_utf16_lossy(&buf[..n.min(buf.len())])
            }
        }
    }

    impl Drop for TestWindow {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            crate::input::unregister_test_window(self.0);
            // SAFETY: destroys only the window this test created.
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }

    /// Drain the test thread's queue so posted messages reach wndprocs.
    #[allow(unsafe_code)]
    fn pump() {
        // SAFETY: standard message pump bounded to the current queue.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }
    }

    /// Live test: `type_text` posts `WM_CHAR` into an `EDIT` window's queue
    /// and the real control text changes - end-to-end proof of the
    /// message backend, including the `resolve`/eligibility path.
    /// `cargo test -- --ignored postmsg_text_lands`
    #[test]
    #[ignore = "live desktop test: creates real temporary windows"]
    #[allow(unsafe_code)]
    fn postmsg_text_lands() -> Result<(), String> {
        let parent = TestWindow::create(
            "STATIC",
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            std::ptr::null_mut(),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            360,
            240,
        )?;
        register_test_window(parent.0);
        // A real EDIT child holding the thread focus - where typing
        // must land (the focus resolution path, not the fallback).
        let edit = TestWindow::create("EDIT", WS_CHILD | WS_VISIBLE, parent.0, 10, 10, 200, 24)?;
        // SAFETY: clears the creation title and focuses only the
        // test-owned edit control.
        unsafe {
            SetWindowTextW(edit.0, wide("").as_ptr());
            SetFocus(edit.0);
        }
        let grant = || true;
        let deny = || false;

        // Denied grant refuses before anything posts.
        let res = perform(
            &Target::Window(parent.id()),
            &Action::Text(String::from("nope")),
            &deny,
        );
        assert!(res.is_err());
        pump();
        assert!(edit.text().is_empty(), "denied text must not land");

        // Granted text lands in the real focused control.
        let backend = perform(
            &Target::Window(parent.id()),
            &Action::Text(String::from("Hi")),
            &grant,
        )?;
        assert_eq!(backend.backend, "message");
        pump();
        assert_eq!(edit.text(), "Hi", "posted text must reach the control");

        // A stale id is rejected by the shared identity checks.
        assert!(
            perform(
                &Target::Window(String::from("zz.0.0.00000000")),
                &Action::Text(String::from("x")),
                &grant,
            )
            .is_err()
        );
        Ok(())
    }

    /// Messages recorded by the custom child-class wndproc.
    static RECEIVED: Mutex<Vec<(u32, usize, isize)>> = Mutex::new(Vec::new());

    #[allow(unsafe_code)]
    unsafe extern "system" fn record_wndproc(
        hwnd: HWND,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        // SAFETY: forwards to DefWindowProcW after recording; the static
        // Vec is mutex-guarded.
        unsafe {
            if matches!(
                msg,
                WM_LBUTTONDOWN
                    | WM_LBUTTONUP
                    | WM_MOUSEMOVE
                    | WM_LBUTTONDBLCLK
                    | WM_MBUTTONDOWN
                    | WM_MBUTTONUP
                    | WM_RBUTTONDOWN
                    | WM_RBUTTONUP
            ) && let Ok(mut got) = RECEIVED.lock()
            {
                got.push((msg, w, l));
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
    }

    /// Live test: a click aimed at client coordinates lands on the
    /// deepest child, translated into that child's client space.
    /// `cargo test -- --ignored postmsg_click_child`
    #[test]
    #[ignore = "live desktop test: creates real temporary windows"]
    #[allow(unsafe_code)]
    fn postmsg_click_child() -> Result<(), String> {
        // SAFETY: registers one test-owned window class; failure means
        // the class already exists in this process, which is fine.
        unsafe {
            let class = wide("PixPilotTestRec");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(record_wndproc),
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&raw const wc);
        }
        let parent = TestWindow::create(
            "STATIC",
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            std::ptr::null_mut(),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            400,
            300,
        )?;
        register_test_window(parent.0);
        // Child at client (20, 30), 40x40. A click at client (40, 50)
        // must reach the child as (20, 20).
        let _child = TestWindow::create(
            "PixPilotTestRec",
            WS_CHILD | WS_VISIBLE,
            parent.0,
            20,
            30,
            40,
            40,
        )?;
        let grant = || true;
        RECEIVED.lock().expect("log").clear();

        let backend = perform(
            &Target::Window(parent.id()),
            &Action::Click(40, 50, String::from("middle")),
            &grant,
        )?;
        assert_eq!(backend.backend, "message");
        pump();
        let got = RECEIVED.lock().expect("log");
        let down = got.iter().find(|(m, _, _)| *m == WM_MBUTTONDOWN);
        let down = down.expect("child must receive WM_MBUTTONDOWN");
        let (lx, ly) = (i32::from(down.2 as i16), i32::from((down.2 >> 16) as i16));
        assert_eq!((lx, ly), (20, 20), "coords must be child-client");
        assert!(
            got.iter().any(|(m, _, _)| *m == WM_MBUTTONUP),
            "child must receive WM_MBUTTONUP"
        );
        Ok(())
    }
}
