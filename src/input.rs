//! Windows input action backend for `PixPilot`.
//!
//! This module enumerates eligible top-level windows, re-validates window
//! identities, and performs strictly guarded input through `SendInput`.
//!
//! Safety model:
//!
//! * [`windows`] only lists visible, top-level application windows: `PixPilot`
//!   itself, shell windows (taskbar, desktop, tray overflow), minimized or
//!   hidden windows, owned tool windows and windows whose process cannot be
//!   inspected (elevated or otherwise inaccessible targets) are excluded.
//! * [`lookup`] re-validates the full identity (window handle, process id,
//!   process creation time and window class) to detect stale handles.
//! * [`focus`] is a best-effort `SetForegroundWindow`: it never attaches
//!   input queues or steals focus, so it only succeeds when the OS grants
//!   the request. Call it only for a window the local user has granted.
//! * [`perform`] requires a fresh `authorized()` grant plus the live
//!   foreground identity of the target, bounds-checks every coordinate against the client area,
//!   hit-tests pointer targets with `WindowFromPoint` (occlusion by another
//!   top-level window is rejected), refuses to run while a modifier key or
//!   mouse button is held, blocks everything outside the [`Action`]
//!   allowlist, and never moves focus. Held buttons and keys are released
//!   even on cancellation or partial `SendInput` failure.
//! * [`perform_desktop`] is the separate, explicit full-desktop mode:
//!   physical screen coordinates over every monitor (negative origins and
//!   inter-monitor gaps included), key chords, middle clicks and chunked
//!   scrolls - with the same grant discipline plus a hard refusal to
//!   target `PixPilot` consent surfaces. [`desktop_bounds`] reports the
//!   geometry that mode accepts and [`validate_desktop_key`] shares its
//!   key-chord grammar with the MCP argument parser.
//!
//! Coordinates are physical pixels relative to the client area of the
//! authorized window. Call [`init_dpi`] once before creating any UI so the
//! process is per-monitor DPI aware and client coordinates are physical.
//!
//! This module is Windows-only.

// Win32 FFI needs numeric casts throughout; the cast, const-fn and length
// pedantic lints are allowed module-wide, everything else stays enabled.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_ptr_alignment,
    clippy::missing_const_for_fn,
    clippy::too_many_lines
)]

#[cfg(test)]
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, Sleep,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END,
    VK_ESCAPE, VK_HOME, VK_LBUTTON, VK_LEFT, VK_LWIN, VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_RETURN,
    VK_RIGHT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GetAncestor, GetClassNameW,
    GetClientRect, GetForegroundWindow, GetSystemMetrics, GetWindow, GetWindowLongW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SMTO_ABORTIFHUNG, SMTO_BLOCK,
    SW_RESTORE, SW_SHOW, SendMessageTimeoutW, SetForegroundWindow, SetProcessDPIAware, ShowWindow,
    WHEEL_DELTA, WM_GETTEXT, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WindowFromPoint,
};

mod desktop;
pub mod elements;
mod postmsg;
mod uia;
pub use desktop::{desktop_bounds, perform_desktop, validate_desktop_key};
pub use postmsg::{Target as MessageTarget, perform as perform_message};

/// Maximum UTF-16 code units accepted by [`Action::Text`].
const MAX_TEXT_UNITS: usize = 512;
/// Interval between interpolated drag steps.
const DRAG_STEP_MS: u64 = 12;
/// Pixel distance between interpolated drag steps.
const DRAG_STEP_PX: f64 = 6.0;
const DRAG_MIN_STEPS: i32 = 8;
const DRAG_MAX_STEPS: i32 = 48;
/// Hard expiry for a drag; the button is released when it elapses.
const DRAG_BUDGET: Duration = Duration::from_millis(2_500);
/// Budget for a single discrete action (move, click, scroll, key).
const ACTION_BUDGET: Duration = Duration::from_secs(5);
/// Budget for a full text dispatch.
const TEXT_BUDGET: Duration = Duration::from_secs(10);
const FOCUS_ATTEMPTS: u32 = 4;
const DOUBLE_CLICK_GAP_MS: u64 = 10;

/// Exclude shell surfaces and consent controls in other `PixPilot` instances.
const BLOCKED_CLASSES: [&str; 7] = [
    "PixPilotControl",
    "PixPilotIndicator",
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
];

/// A visible, eligible top-level application window.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Window {
    /// Opaque identity string; pass it back to [`lookup`], [`focus`] or
    /// [`perform`]. It encodes the window handle, owning process id, the
    /// process creation time and a window class fingerprint.
    pub id: String,
    /// Current window title.
    pub title: String,
    /// Full path of the executable that owns the window.
    pub app: String,
    /// Client area left edge in virtual-desktop screen pixels.
    pub x: i32,
    /// Client area top edge in virtual-desktop screen pixels.
    pub y: i32,
    /// Client area width in physical pixels.
    pub width: i32,
    /// Client area height in physical pixels.
    pub height: i32,
    /// `true` while the window (or one of its descendants) holds the
    /// foreground. Background-targeted actions work without it.
    pub focused: bool,
}

/// One guarded input action against an authorized window.
///
/// `Click` accepts `left`, `right` or `double` (a left double click).
/// `Scroll` detents are signed: positive scrolls up, negative down.
/// `Key` accepts exactly: `enter`, `tab`, `escape`, `backspace`, `delete`,
/// `left`, `right`, `up`, `down`, `home`, `end`, `space`. `Text` refuses
/// control characters and is capped at 512 UTF-16 code units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Move the pointer to client coordinates (x, y).
    Move(i32, i32),
    /// Click at client coordinates with the named button.
    Click(i32, i32, String),
    /// Drag with the left button from (x1, y1) to (x2, y2), client coords.
    Drag(i32, i32, i32, i32),
    /// Scroll at client coordinates; signed vertical wheel detents.
    Scroll(i32, i32, i32),
    /// Type the given text via `KEYEVENTF_UNICODE`.
    Text(String),
    /// Press a single allowlisted key.
    Key(String),
}

/// What a performed action reports back: the backend that delivered it
/// plus descriptive fields so the caller can verify where it landed
/// (issue #24: a coordinate click landing on an unexpected window was
/// invisible in the result).
#[derive(Debug)]
pub struct Outcome {
    /// `input` for synthesized OS events, `message`/`uia` for background
    /// delivery into the target window.
    pub backend: &'static str,
    /// Title of the top-level window that received the action, when the
    /// backend could determine it.
    pub window: Option<String>,
    /// The `elements` line of the element an `element` click resolved,
    /// when one was targeted.
    pub element: Option<String>,
}

/// Set the process to per-monitor v2 DPI awareness, best effort.
///
/// Call once, before any UI is created. Falls back to system DPI aware on
/// older systems; if DPI awareness was already set (or the call fails for
/// another reason) the current mode is kept.
#[allow(unsafe_code)]
pub fn init_dpi() {
    // SAFETY: both calls only change this process's own DPI mode; failure
    // is reported by the return value and simply keeps the previous mode.
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            SetProcessDPIAware();
        }
    }
}

/// Enumerate eligible visible top-level application windows.
///
/// Excludes `PixPilot`'s own windows, shell windows, minimized or hidden
/// windows, owned tool windows, and windows whose process cannot be opened
/// with `PROCESS_QUERY_INFORMATION` (elevated or otherwise inaccessible
/// targets).
#[must_use]
#[allow(unsafe_code)]
pub fn windows() -> Vec<Window> {
    let mut out: Vec<Window> = Vec::new();
    // SAFETY: `out` is a valid &mut Vec<Window> passed as the LPARAM payload;
    // EnumWindows invokes the callback synchronously on this thread, so the
    // pointer stays valid for the whole call and cannot outlive it.
    unsafe {
        EnumWindows(Some(enum_top_windows), &raw mut out as LPARAM);
    }
    out
}

/// Re-validate a window identity produced by [`windows`].
///
/// Confirms the handle is still a live, eligible window belonging to the
/// same process (matching id, creation time and class fingerprint) and
/// returns a fresh [`Window`] snapshot.
///
/// # Errors
/// Returns a description when the id is malformed, the window is gone, its
/// identity no longer matches, or it stopped being eligible.
pub fn lookup(id: &str) -> Result<Window, String> {
    revalidate(&identity_for(id)?)
}

/// Best-effort foreground activation of a granted window.
///
/// Only call this for a window the local user has granted control of. The
/// function relies on the standard OS foreground grant rules (restore a
/// minimized window, `SetForegroundWindow`, `BringWindowToTop`) and reports
/// failure instead of forcing focus.
///
/// # Errors
/// Returns a description when the id is invalid, the window is no longer
/// eligible, or the OS does not grant the foreground request.
pub fn focus(id: &str) -> Result<(), String> {
    let (hwnd, _) = resolve(id)?;
    activate(hwnd)
}

/// Foreground-activate a raw `HWND`, bypassing the eligibility rules:
/// `launch_app` reuse wants to raise windows that are hidden, minimized
/// to tray or elevated (issue #34). `ShowWindow`/`SetForegroundWindow`
/// are not input injection, so an elevated window can still be brought
/// up even though input to it will answer `ELEVATED_TARGET`.
///
/// The handle is passed as `usize`: the callers carry it across the
/// agent-desktop executor, whose jobs must be `Send`.
///
/// # Errors
/// `window no longer exists` for a stale handle; the OS foreground
/// denial otherwise.
#[allow(unsafe_code)]
pub fn focus_hwnd(hwnd: usize) -> Result<(), String> {
    let hwnd = hwnd as HWND;
    if !is_window(hwnd) {
        return Err(String::from("window no longer exists"));
    }
    // SAFETY: SW_SHOW only un-hides the window; the OS foreground policy
    // still decides whether the request is granted.
    unsafe {
        if IsWindowVisible(hwnd) == 0 {
            ShowWindow(hwnd, SW_SHOW);
        }
    }
    activate(hwnd)
}

/// A [`Window`] snapshot without the eligibility rules - the title,
/// bounds and identity of `hwnd` as it stands. `launch_app` uses it to
/// report the window it focused for `reuse` even when `windows` would
/// not list it (hidden, minimized to tray or elevated; issue #34). The
/// reported id is descriptive only: an elevated process reads `created`
/// as 0, and the id still cannot drive `focus`/`perform` past the
/// eligibility rules. The handle is passed as `usize` so the call can
/// cross the agent-desktop executor.
pub fn describe_any(hwnd: usize) -> Option<Window> {
    let hwnd = hwnd as HWND;
    if !is_window(hwnd) {
        return None;
    }
    let pid = window_pid(hwnd)?;
    let proc = query_process(pid).or_else(|| query_process_limited(pid))?;
    let class = class_name(hwnd);
    let (width, height) = client_size(hwnd);
    let (x, y) = client_origin(hwnd);
    Some(Window {
        id: encode_id(hwnd, pid, proc.created, &class),
        title: window_text(hwnd),
        app: proc.image,
        x,
        y,
        width,
        height,
        focused: foreground_is(hwnd),
    })
}

/// Perform one guarded input action against an authorized window.
///
/// Every call requires `authorized()` to return `true` *now* and the target
/// to be the live foreground window. Pointer
/// coordinates are client-area physical pixels; they must stay in bounds
/// and hit-test onto the target's own top-level window. The action is
/// refused while a modifier key (or, for pointer actions, a mouse button)
/// is held. `Text` and `Drag` re-check the grant periodically, and any
/// pressed button or key is released on cancellation, expiry or partial
/// `SendInput` failure. Focus is never moved.
///
/// # Errors
/// Returns a description when authorization is missing or revoked, the
/// identity is stale, the window is not foreground, a coordinate is outside
/// the client area or occluded, a modifier is held, the action content is
/// outside the allowlist, the action budget elapses, or `SendInput` fails.
#[allow(clippy::needless_pass_by_value)] // signature is part of the public contract
pub fn perform(id: &str, action: Action, authorized: &dyn Fn() -> bool) -> Result<Outcome, String> {
    let (hwnd, window) = resolve(id)?;
    let title = window.title;
    match &action {
        Action::Move(x, y) => {
            let guard = ActionGuard::begin(hwnd, authorized, true, ACTION_BUDGET)?;
            let pt = guard.point(*x, *y)?;
            send_inputs(&mut [abs_move_input(pt)])
        }
        Action::Click(x, y, button) => {
            let (down, up, double) = button_inputs(button)?;
            let mut guard = ActionGuard::begin(hwnd, authorized, true, ACTION_BUDGET)?;
            for index in 0..=u8::from(double) {
                if index != 0 {
                    std::thread::sleep(Duration::from_millis(DOUBLE_CLICK_GAP_MS));
                }
                guard.check()?;
                let pt = guard.point(*x, *y)?;
                // Keep the move and button press in one input batch.
                send_inputs(&mut [abs_move_input(pt), down])?;
                guard.releases.push(up);
                release_held(&mut guard)?;
            }
            Ok(())
        }
        Action::Drag(x1, y1, x2, y2) => drag(hwnd, *x1, *y1, *x2, *y2, authorized),
        Action::Scroll(x, y, detents) => {
            if *detents == 0 || detents.unsigned_abs() > 120 {
                return Err(String::from(
                    "scroll needs 1 to 120 steps in either direction",
                ));
            }
            let guard = ActionGuard::begin(hwnd, authorized, true, ACTION_BUDGET)?;
            let pt = guard.point(*x, *y)?;
            let wheel = mouse_input(
                MOUSEEVENTF_WHEEL,
                detents.saturating_mul(WHEEL_DELTA as i32) as u32,
            );
            send_inputs(&mut [abs_move_input(pt), wheel])
        }
        Action::Text(text) => {
            let units = validated_text(text)?;
            let mut guard = ActionGuard::begin(hwnd, authorized, false, TEXT_BUDGET)?;
            for unit in &units {
                guard.check()?;
                press(
                    &mut guard,
                    unicode_input(*unit, false),
                    unicode_input(*unit, true),
                )?;
            }
            Ok(())
        }
        Action::Key(name) => {
            let vk = key_vk(name)?;
            let mut guard = ActionGuard::begin(hwnd, authorized, false, ACTION_BUDGET)?;
            press(&mut guard, vk_input(vk, false), vk_input(vk, true))
        }
    }
    .map(|()| Outcome {
        backend: "input",
        window: Some(title),
        element: match &action {
            Action::Click(x, y, _) => click_target_label(hwnd, *x, *y),
            _ => None,
        },
    })
}

/// The `elements`-style label of the control a client-space click at
/// (`x`, `y`) inside `hwnd` lands on, or `None` when UIA cannot say
/// (issue #23: the hit control is part of the click result).
#[allow(unsafe_code)]
fn click_target_label(hwnd: HWND, x: i32, y: i32) -> Option<String> {
    let mut pt = POINT { x, y };
    // SAFETY: read-only coordinate conversion on a live window handle.
    if unsafe { ClientToScreen(hwnd, &raw mut pt) } == 0 {
        return None;
    }
    uia::name_at(pt, hwnd)
}

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// Decoded form of [`Window::id`].
struct Identity {
    hwnd: HWND,
    pid: u32,
    /// Process creation time as a `FILETIME` value; guards against pid reuse.
    created: u64,
    /// FNV-1a fingerprint of the window class; guards against HWND reuse.
    tag: u32,
}

/// FNV-1a (32 bit) over the UTF-16 units of `class`.
fn class_tag(class: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for unit in class.encode_utf16() {
        hash = (hash ^ u32::from(unit)).wrapping_mul(0x0100_0193);
    }
    hash
}

fn encode_id(hwnd: HWND, pid: u32, created: u64, class: &str) -> String {
    format!(
        "{:x}.{:x}.{:x}.{:08x}",
        hwnd as usize,
        pid,
        created,
        class_tag(class)
    )
}

fn parse_id(id: &str) -> Result<Identity, String> {
    let malformed = || String::from("malformed window id");
    let fields: Vec<&str> = id.split('.').collect();
    if fields.len() != 4 {
        return Err(malformed());
    }
    let hwnd = usize::from_str_radix(fields[0], 16).map_err(|_| malformed())? as HWND;
    let pid = u32::from_str_radix(fields[1], 16).map_err(|_| malformed())?;
    let created = u64::from_str_radix(fields[2], 16).map_err(|_| malformed())?;
    let tag = u32::from_str_radix(fields[3], 16).map_err(|_| malformed())?;
    Ok(Identity {
        hwnd,
        pid,
        created,
        tag,
    })
}

/// Validate an id and return the live window plus its snapshot.
fn resolve(id: &str) -> Result<(HWND, Window), String> {
    let ident = identity_for(id)?;
    let window = revalidate(&ident)?;
    Ok((ident.hwnd, window))
}

/// Decode an id into an [`Identity`]. Besides the four-field format
/// [`encode_id`] produces, a bare window handle in hexadecimal is
/// accepted - `0x1a2b3c` or `1a2b3c` - which is what sibling tools such
/// as `PixTray`'s `list_windows` reports (issue #24). The live process and
/// class are queried at resolve time, so the recycled-handle checks in
/// [`revalidate`] still apply unchanged.
fn identity_for(id: &str) -> Result<Identity, String> {
    let err = match parse_id(id) {
        Ok(ident) => return Ok(ident),
        Err(e) => e,
    };
    let hex = id
        .strip_prefix("0x")
        .or_else(|| id.strip_prefix("0X"))
        .unwrap_or(id);
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(err);
    }
    let hwnd = usize::from_str_radix(hex, 16).map_err(|_| err.clone())? as HWND;
    if hwnd.is_null() {
        return Err(err);
    }
    eligibility(hwnd)?;
    let pid = window_pid(hwnd).ok_or_else(|| err.clone())?;
    let created = query_process(pid)
        .ok_or_else(|| crate::integrity::describe_inaccessible(hwnd))?
        .created;
    let tag = class_tag(&class_name(hwnd));
    Ok(Identity {
        hwnd,
        pid,
        created,
        tag,
    })
}

/// Re-check identity and eligibility of a decoded id.
fn revalidate(ident: &Identity) -> Result<Window, String> {
    eligibility(ident.hwnd)?;
    let pid =
        window_pid(ident.hwnd).ok_or_else(|| String::from("cannot query the window process"))?;
    if pid != ident.pid {
        return Err(String::from("window identity mismatch (recycled handle)"));
    }
    let proc =
        query_process(pid).ok_or_else(|| crate::integrity::describe_inaccessible(ident.hwnd))?;
    if proc.created != ident.created {
        return Err(String::from("window identity mismatch (process restarted)"));
    }
    let class = class_name(ident.hwnd);
    if class_tag(&class) != ident.tag {
        return Err(String::from("window identity mismatch (reused handle)"));
    }
    let (width, height) = client_size(ident.hwnd);
    let (x, y) = client_origin(ident.hwnd);
    Ok(Window {
        id: encode_id(ident.hwnd, pid, proc.created, &class),
        title: window_text(ident.hwnd),
        app: proc.image,
        x,
        y,
        width,
        height,
        focused: foreground_is(ident.hwnd),
    })
}

// ---------------------------------------------------------------------------
// Enumeration and eligibility
// ---------------------------------------------------------------------------

/// `EnumWindows` callback; appends every eligible window to the `Vec`.
#[allow(unsafe_code)]
unsafe extern "system" fn enum_top_windows(hwnd: HWND, payload: LPARAM) -> i32 {
    // SAFETY: `payload` is a *mut Vec<Window> that stays valid for the
    // duration of the synchronous EnumWindows call. The panic guard keeps a
    // panic from escaping an extern "system" boundary (which would abort).
    unsafe {
        let out = &mut *(payload as *mut Vec<Window>);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(window) = describe_window(hwnd) {
                out.push(window);
            }
        }));
    }
    1
}

/// Build a [`Window`] for `hwnd` if it is eligible, else `None`.
fn describe_window(hwnd: HWND) -> Option<Window> {
    eligibility(hwnd).ok()?;
    let pid = window_pid(hwnd)?;
    let proc = query_process(pid)?;
    let class = class_name(hwnd);
    let (width, height) = client_size(hwnd);
    let (x, y) = client_origin(hwnd);
    Some(Window {
        id: encode_id(hwnd, pid, proc.created, &class),
        title: window_text(hwnd),
        app: proc.image,
        x,
        y,
        width,
        height,
        focused: foreground_is(hwnd),
    })
}

/// Shared eligibility rules for listing and re-validation.
fn eligibility(hwnd: HWND) -> Result<(), String> {
    if !is_window(hwnd) {
        return Err(String::from("window no longer exists"));
    }
    if !is_visible(hwnd) {
        return Err(String::from("window is hidden"));
    }
    if is_minimized(hwnd) {
        return Err(String::from("window is minimized"));
    }
    let (ex_style, owned) = window_flags(hwnd);
    let app_window = ex_style & WS_EX_APPWINDOW != 0;
    if !app_window && (owned || ex_style & WS_EX_TOOLWINDOW != 0) {
        return Err(String::from("not a top-level application window"));
    }
    if window_text(hwnd).trim().is_empty() {
        return Err(String::from("window has no title"));
    }
    let class = class_name(hwnd);
    if BLOCKED_CLASSES.contains(&class.as_str()) {
        return Err(String::from("excluded system or consent window"));
    }
    match window_pid(hwnd) {
        None => Err(String::from("cannot query the window process")),
        Some(pid) if pid == current_pid() && !test_allowed(hwnd) => {
            Err(String::from("window belongs to PixPilot itself"))
        }
        Some(_) => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Process query
// ---------------------------------------------------------------------------

struct ProcessInfo {
    /// Process creation time as a `FILETIME` value.
    created: u64,
    /// Full executable image path.
    image: String,
}

/// Open `pid` and read its creation time and executable image path.
///
/// `PROCESS_QUERY_INFORMATION` doubles as the accessibility probe: opening
/// an elevated or protected process with it fails, so such targets are
/// excluded from both listing and actions.
#[allow(unsafe_code)]
fn query_process(pid: u32) -> Option<ProcessInfo> {
    // SAFETY: `handle` is closed on every path. All out buffers are valid
    // and exclusively owned by this call.
    unsafe {
        let handle: HANDLE = OpenProcess(PROCESS_QUERY_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut created = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let times_ok = GetProcessTimes(
            handle,
            &raw mut created,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        );
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let name_ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &raw mut len);
        CloseHandle(handle);
        if times_ok == 0 || name_ok == 0 || len == 0 {
            return None;
        }
        let n = (len as usize).min(buf.len());
        Some(ProcessInfo {
            created: u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime),
            image: String::from_utf16_lossy(&buf[..n]),
        })
    }
}

/// Like [`query_process`] but with `PROCESS_QUERY_LIMITED_INFORMATION`:
/// enough to read the image path of an elevated process, whose creation
/// time stays unreadable (reported as 0). Used only to describe a window
/// `launch_app` focused for `reuse` (issue #34); never for eligibility.
#[allow(unsafe_code)]
fn query_process_limited(pid: u32) -> Option<ProcessInfo> {
    // SAFETY: `handle` is closed on every path; `buf`/`len` are a valid
    // writable buffer owned by this call.
    unsafe {
        let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let name_ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &raw mut len);
        CloseHandle(handle);
        if name_ok == 0 || len == 0 {
            return None;
        }
        let n = (len as usize).min(buf.len());
        Some(ProcessInfo {
            created: 0,
            image: String::from_utf16_lossy(&buf[..n]),
        })
    }
}

// ---------------------------------------------------------------------------
// Action guard: grant + foreground + input-state checks, release on drop
// ---------------------------------------------------------------------------

/// RAII context for one action. `check()` is the per-step gate; anything
/// pushed into `releases` is sent (best effort) when the guard drops.
struct ActionGuard<'a> {
    hwnd: HWND,
    authorized: &'a dyn Fn() -> bool,
    releases: Vec<INPUT>,
    deadline: Instant,
}

impl<'a> ActionGuard<'a> {
    /// Verify the grant, foreground identity and input state; build a guard
    /// whose checks must keep passing for the rest of the action.
    fn begin(
        hwnd: HWND,
        authorized: &'a dyn Fn() -> bool,
        pointer: bool,
        budget: Duration,
    ) -> Result<Self, String> {
        let guard = Self {
            hwnd,
            authorized,
            releases: Vec::new(),
            deadline: Instant::now() + budget,
        };
        guard.check()?;
        if pointer && buttons_held() {
            return Err(String::from("a mouse button is currently held"));
        }
        Ok(guard)
    }

    /// Fresh grant, live foreground identity, no held modifiers, in budget.
    fn check(&self) -> Result<(), String> {
        if !(self.authorized)() {
            return Err(String::from("authorization was revoked"));
        }
        if Instant::now() >= self.deadline {
            return Err(String::from("action budget elapsed"));
        }
        if !foreground_is(self.hwnd) {
            return Err(String::from("target is not the foreground window"));
        }
        if modifiers_held() {
            return Err(String::from("a modifier key is currently held"));
        }
        Ok(())
    }

    /// Bounds-check a client-space point and hit-test it on the target.
    fn point(&self, x: i32, y: i32) -> Result<POINT, String> {
        let pt = client_to_screen(self.hwnd, x, y)?;
        if !hit_is_target(self.hwnd, pt) {
            return Err(String::from(
                "point is occluded by another window or outside the target",
            ));
        }
        Ok(pt)
    }
}

impl Drop for ActionGuard<'_> {
    fn drop(&mut self) {
        if !self.releases.is_empty() {
            // Best effort release; failure is silent by design because a
            // retry here is all that can still be done.
            let _ = send_inputs(&mut self.releases);
        }
    }
}

/// Send `down`, register `up` for guaranteed release, then send `up`.
fn press(guard: &mut ActionGuard<'_>, down: INPUT, up: INPUT) -> Result<(), String> {
    send_inputs(&mut [down])?;
    guard.releases.push(up);
    release_held(guard)
}

/// Send the most recently registered release now; on failure the guard
/// keeps it for a final best-effort attempt in `Drop`.
fn release_held(guard: &mut ActionGuard<'_>) -> Result<(), String> {
    let res = match guard.releases.last_mut() {
        Some(top) => send_inputs(std::slice::from_mut(top)),
        None => Ok(()),
    };
    if res.is_ok() {
        guard.releases.pop();
    }
    res
}

/// Smooth short drag: interpolate client space, re-check every step.
fn drag(
    hwnd: HWND,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    authorized: &dyn Fn() -> bool,
) -> Result<(), String> {
    let mut guard = ActionGuard::begin(hwnd, authorized, true, DRAG_BUDGET)?;
    let start = guard.point(x1, y1)?;
    guard.point(x2, y2)?;
    send_inputs(&mut [abs_move_input(start), mouse_input(MOUSEEVENTF_LEFTDOWN, 0)])?;
    guard.releases.push(mouse_input(MOUSEEVENTF_LEFTUP, 0));
    let steps = drag_steps(x1, y1, x2, y2);
    for step in 1..=steps {
        std::thread::sleep(Duration::from_millis(DRAG_STEP_MS));
        guard.check()?;
        let pt = guard.point(lerp_i32(x1, x2, step, steps), lerp_i32(y1, y2, step, steps))?;
        send_inputs(&mut [abs_move_input(pt)])?;
    }
    release_held(&mut guard)
}

fn drag_steps(x1: i32, y1: i32, x2: i32, y2: i32) -> i32 {
    let dx = f64::from(x2 - x1);
    let dy = f64::from(y2 - y1);
    let px = (dx * dx + dy * dy).sqrt();
    ((px / DRAG_STEP_PX).round() as i32).clamp(DRAG_MIN_STEPS, DRAG_MAX_STEPS)
}

fn lerp_i32(from: i32, to: i32, step: i32, steps: i32) -> i32 {
    from + ((i64::from(to) - i64::from(from)) * i64::from(step) / i64::from(steps)) as i32
}

// ---------------------------------------------------------------------------
// Content validation (allowlists)
// ---------------------------------------------------------------------------

/// UTF-16 units for [`Action::Text`], or an error: no control characters,
/// at most [`MAX_TEXT_UNITS`] code units, non-empty. The text is streamed
/// to `SendInput` and never stored beyond this call.
fn validated_text(text: &str) -> Result<Vec<u16>, String> {
    if text.is_empty() {
        return Err(String::from("text is empty"));
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() > MAX_TEXT_UNITS {
        return Err(format!("text exceeds {MAX_TEXT_UNITS} UTF-16 code units"));
    }
    if text.chars().any(char::is_control) {
        return Err(String::from("text contains control characters"));
    }
    Ok(units)
}

/// Map a key name to its virtual-key code; the allowlist is closed.
fn key_vk(name: &str) -> Result<u16, String> {
    match name {
        "enter" => Ok(VK_RETURN),
        "tab" => Ok(VK_TAB),
        "escape" => Ok(VK_ESCAPE),
        "backspace" => Ok(VK_BACK),
        "delete" => Ok(VK_DELETE),
        "left" => Ok(VK_LEFT),
        "right" => Ok(VK_RIGHT),
        "up" => Ok(VK_UP),
        "down" => Ok(VK_DOWN),
        "home" => Ok(VK_HOME),
        "end" => Ok(VK_END),
        "space" => Ok(VK_SPACE),
        _ => Err(format!("key is not allowed: {name}")),
    }
}

/// Map a button name to down/up inputs plus a double-click flag.
fn button_inputs(name: &str) -> Result<(INPUT, INPUT, bool), String> {
    let (down_flag, up_flag, double) = match name {
        "left" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, false),
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, false),
        "double" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, true),
        _ => return Err(format!("button is not allowed: {name}")),
    };
    Ok((mouse_input(down_flag, 0), mouse_input(up_flag, 0), double))
}

// ---------------------------------------------------------------------------
// INPUT constructors
// ---------------------------------------------------------------------------

fn mouse_input(flags: u32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Absolute pointer move, normalized over the whole virtual desktop.
fn abs_move_input(pt: POINT) -> INPUT {
    let (nx, ny) = norm_abs(pt);
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: nx,
                dy: ny,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn vk_input(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn unicode_input(unit: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: unit,
                dwFlags: if up {
                    KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                } else {
                    KEYEVENTF_UNICODE
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

#[allow(unsafe_code)]
fn send_inputs(inputs: &mut [INPUT]) -> Result<(), String> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: `inputs` is a valid slice; SendInput copies it synchronously
    // and does not retain the pointer.
    unsafe {
        let sent = SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        );
        if sent as usize == inputs.len() {
            Ok(())
        } else {
            Err(format!(
                "SendInput delivered {sent} of {} events",
                inputs.len()
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Thin Win32 wrappers (each is a small, audited unsafe island)
// ---------------------------------------------------------------------------

#[allow(unsafe_code)]
fn is_window(hwnd: HWND) -> bool {
    // SAFETY: IsWindow accepts any handle value, including null and stale.
    unsafe { IsWindow(hwnd) != 0 }
}

#[allow(unsafe_code)]
fn is_visible(hwnd: HWND) -> bool {
    // SAFETY: read-only query on `hwnd`.
    unsafe { IsWindowVisible(hwnd) != 0 }
}

#[allow(unsafe_code)]
fn is_minimized(hwnd: HWND) -> bool {
    // SAFETY: read-only query on `hwnd`.
    unsafe { IsIconic(hwnd) != 0 }
}

#[allow(unsafe_code)]
fn current_pid() -> u32 {
    // SAFETY: no parameters, cannot fail.
    unsafe { GetCurrentProcessId() }
}

#[allow(unsafe_code)]
fn window_pid(hwnd: HWND) -> Option<u32> {
    // SAFETY: `pid` is a valid out pointer we own.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &raw mut pid);
        (pid != 0).then_some(pid)
    }
}

#[allow(unsafe_code)]
fn window_flags(hwnd: HWND) -> (u32, bool) {
    // SAFETY: read-only queries on `hwnd`.
    unsafe {
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let owned = !GetWindow(hwnd, GW_OWNER).is_null();
        (ex_style, owned)
    }
}

/// Milliseconds a cross-process window-text read may block before it
/// gives up. `GetWindowTextW` is a synchronous `SendMessage` and waits
/// forever on a window that stopped pumping - that hung `launch_app`
/// for good on an elevated app minimized to tray (issue #34).
const TEXT_QUERY_MS: u32 = 200;
/// UTF-16 units a title read returns at most.
const TITLE_CAP: usize = 512;

#[allow(unsafe_code)]
pub(super) fn window_text(hwnd: HWND) -> String {
    // SAFETY: `buf` is a writable TITLE_CAP UTF-16 buffer; `result`
    // receives the number of units WM_GETTEXT copied. The timeout keeps
    // an unresponsive window from blocking the caller.
    unsafe {
        let mut buf = [0u16; TITLE_CAP];
        let mut result: usize = 0;
        let sent = SendMessageTimeoutW(
            hwnd,
            WM_GETTEXT,
            TITLE_CAP,
            buf.as_mut_ptr() as LPARAM,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            TEXT_QUERY_MS,
            &raw mut result,
        );
        if sent == 0 || result == 0 {
            return String::new();
        }
        let n = result.min(TITLE_CAP - 1);
        String::from_utf16_lossy(&buf[..n])
    }
}

#[allow(unsafe_code)]
fn class_name(hwnd: HWND) -> String {
    // SAFETY: `buf` is valid for 256 UTF-16 units; the call returns the
    // number of units actually written.
    unsafe {
        let mut buf = [0u16; 256];
        let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
        String::from_utf16_lossy(&buf[..len.min(buf.len())])
    }
}

#[allow(unsafe_code)]
fn client_size(hwnd: HWND) -> (i32, i32) {
    // SAFETY: `rc` is a valid out pointer to a RECT we own.
    unsafe {
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetClientRect(hwnd, &raw mut rc) == 0 {
            (0, 0)
        } else {
            (rc.right - rc.left, rc.bottom - rc.top)
        }
    }
}

/// Screen position of the client area's top-left corner, or (0, 0)
/// when the mapping fails; callers only use it for reporting.
#[allow(unsafe_code)]
fn client_origin(hwnd: HWND) -> (i32, i32) {
    let mut pt = POINT { x: 0, y: 0 };
    // SAFETY: `pt` is a valid in/out pointer to a POINT we own.
    unsafe {
        if ClientToScreen(hwnd, &raw mut pt) == 0 {
            (0, 0)
        } else {
            (pt.x, pt.y)
        }
    }
}

#[allow(unsafe_code)]
fn client_to_screen(hwnd: HWND, x: i32, y: i32) -> Result<POINT, String> {
    let (w, h) = client_size(hwnd);
    if w <= 0 || h <= 0 {
        return Err(String::from("target has no client area"));
    }
    if !(0..w).contains(&x) || !(0..h).contains(&y) {
        return Err(format!(
            "point ({x}, {y}) is outside the client area ({w}x{h})"
        ));
    }
    let mut pt = POINT { x, y };
    // SAFETY: `pt` is a valid in/out pointer to a POINT we own.
    unsafe {
        if ClientToScreen(hwnd, &raw mut pt) == 0 {
            return Err(String::from("ClientToScreen failed"));
        }
    }
    Ok(pt)
}

#[allow(unsafe_code)]
fn hit_is_target(hwnd: HWND, pt: POINT) -> bool {
    // SAFETY: read-only queries; WindowFromPoint never returns hidden or
    // disabled windows, so an occluded point resolves to another root.
    unsafe {
        let hit = WindowFromPoint(pt);
        !hit.is_null() && GetAncestor(hit, GA_ROOT) == GetAncestor(hwnd, GA_ROOT)
    }
}

#[allow(unsafe_code)]
fn foreground_is(hwnd: HWND) -> bool {
    // SAFETY: read-only queries on live window handles.
    unsafe {
        let fg = GetForegroundWindow();
        !fg.is_null() && GetAncestor(fg, GA_ROOT) == GetAncestor(hwnd, GA_ROOT)
    }
}

#[allow(unsafe_code)]
fn modifiers_held() -> bool {
    // SAFETY: GetAsyncKeyState is a read-only query; a negative result means
    // the key is currently down.
    unsafe {
        [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
            .iter()
            .any(|&vk| GetAsyncKeyState(i32::from(vk)) < 0)
    }
}

#[allow(unsafe_code)]
fn buttons_held() -> bool {
    // SAFETY: GetAsyncKeyState is a read-only query; a negative result means
    // the button is currently down.
    unsafe {
        [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
            .iter()
            .any(|&vk| GetAsyncKeyState(i32::from(vk)) < 0)
    }
}

#[allow(unsafe_code)]
fn virtual_desktop() -> (i32, i32, i32, i32) {
    // SAFETY: read-only metrics queries.
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

// Target the middle of each pixel's interval in the 16-bit input space.
// Rounding down at the left edge can land one pixel outside the window.
fn axis_abs(pixel: i32, origin: i32, extent: i32) -> i32 {
    let offset = i64::from(pixel) - i64::from(origin);
    ((2 * offset + 1) * 32768 / i64::from(extent.max(1))).clamp(0, 65535) as i32
}

/// Normalize a physical screen point into `SendInput` absolute coordinates.
fn norm_abs(pt: POINT) -> (i32, i32) {
    let (vx, vy, vw, vh) = virtual_desktop();
    (axis_abs(pt.x, vx, vw), axis_abs(pt.y, vy, vh))
}

/// Best-effort foreground activation within the OS grant rules.
#[allow(unsafe_code)]
fn activate(hwnd: HWND) -> Result<(), String> {
    // SAFETY: all calls only request foreground for `hwnd`; none of them
    // force input attachment or bypass the OS foreground policy.
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
            Sleep(50);
        }
        for _ in 0..FOCUS_ATTEMPTS {
            SetForegroundWindow(hwnd);
            BringWindowToTop(hwnd);
            Sleep(30);
            if GetForegroundWindow() == hwnd {
                return Ok(());
            }
        }
    }
    Err(String::from("the OS did not grant the foreground request"))
}

// ---------------------------------------------------------------------------
// cfg(test) support: allow a test-owned window through the self exclusion
// ---------------------------------------------------------------------------

#[cfg(test)]
static TEST_WINDOWS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

#[cfg(test)]
fn register_test_window(hwnd: HWND) {
    if let Ok(mut list) = TEST_WINDOWS.lock() {
        list.push(hwnd as usize);
    }
}

#[cfg(test)]
fn unregister_test_window(hwnd: HWND) {
    if let Ok(mut list) = TEST_WINDOWS.lock() {
        list.retain(|&h| h != hwnd as usize);
    }
}

#[cfg(test)]
fn test_allowed(hwnd: HWND) -> bool {
    TEST_WINDOWS
        .lock()
        .is_ok_and(|list| list.contains(&(hwnd as usize)))
}

#[cfg(not(test))]
fn test_allowed(_hwnd: HWND) -> bool {
    false
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CW_USEDEFAULT, CreateWindowExW, DestroyWindow, SW_SHOW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    fn hwnd(bits: usize) -> HWND {
        bits as HWND
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[test]
    fn window_id_roundtrip() {
        let class = "Chrome_WidgetWin_1";
        let id = encode_id(hwnd(0x0012_3456), 4242, 0x01DA_9B0C_1122_3344, class);
        let parsed = parse_id(&id).expect("id must parse");
        assert_eq!(parsed.hwnd, hwnd(0x0012_3456));
        assert_eq!(parsed.pid, 4242);
        assert_eq!(parsed.created, 0x01DA_9B0C_1122_3344);
        assert_eq!(parsed.tag, class_tag(class));
    }

    #[test]
    fn window_id_rejects_garbage() {
        for bad in [
            "",
            "a",
            "1.2.3",
            "zz.1.2.3",
            "1.2.3.4.5",
            "1.-2.3.4",
            "1.2.3.4 ",
        ] {
            assert!(parse_id(bad).is_err(), "id {bad:?} must be rejected");
        }
    }

    #[test]
    fn absolute_coordinates_round_trip_at_negative_origins() {
        for extent in [1080, 1920, 3840, 7680] {
            for pixel in 0..extent {
                let normalized = axis_abs(pixel - 1920, -1920, extent);
                assert_eq!(normalized * extent / 65536, pixel);
            }
        }
    }

    #[test]
    fn class_tag_is_stable_and_specific() {
        assert_eq!(class_tag("STATIC"), class_tag("STATIC"));
        assert_ne!(class_tag("STATIC"), class_tag("EDIT"));
    }

    #[test]
    fn text_validation_rules() {
        assert!(validated_text("hello").is_ok());
        assert!(validated_text(&"x".repeat(512)).is_ok());
        assert!(validated_text("emoji \u{1f980} pair").is_ok());
        assert!(validated_text(&"x".repeat(513)).is_err());
        assert!(validated_text("line\nbreak").is_err());
        assert!(validated_text("tab\there").is_err());
        assert!(validated_text("ring\u{7}bell").is_err());
        assert!(validated_text("").is_err());
    }

    #[test]
    fn key_allowlist_is_closed() {
        for name in [
            "enter",
            "tab",
            "escape",
            "backspace",
            "delete",
            "left",
            "right",
            "up",
            "down",
            "home",
            "end",
            "space",
        ] {
            assert!(key_vk(name).is_ok(), "{name} must be allowed");
        }
        for name in [
            "ctrl",
            "alt",
            "shift",
            "win",
            "f4",
            "a",
            "alt+f4",
            "ctrl+alt+del",
            "ENTER",
            " space",
            "space ",
        ] {
            assert!(key_vk(name).is_err(), "{name} must be rejected");
        }
    }

    #[test]
    fn button_names() {
        let (_, _, double) = button_inputs("double").expect("double must parse");
        assert!(double);
        let (_, _, double) = button_inputs("left").expect("left must parse");
        assert!(!double);
        assert!(button_inputs("right").is_ok());
        assert!(button_inputs("middle").is_err());
        assert!(button_inputs("").is_err());
        assert!(button_inputs("LEFT").is_err());
    }

    #[test]
    fn drag_steps_are_bounded() {
        assert_eq!(drag_steps(0, 0, 0, 0), DRAG_MIN_STEPS);
        assert_eq!(drag_steps(0, 0, 10_000, 0), DRAG_MAX_STEPS);
    }

    #[test]
    fn interpolation_endpoints() {
        assert_eq!(lerp_i32(10, 20, 0, 4), 10);
        assert_eq!(lerp_i32(10, 20, 4, 4), 20);
        assert_eq!(lerp_i32(10, 20, 2, 4), 15);
    }

    /// A temporary top-level window owned by the test process.
    struct TestWindow(HWND);

    impl TestWindow {
        #[allow(unsafe_code)]
        fn create() -> Result<Self, String> {
            // SAFETY: creates one plain EDIT-class window owned by this
            // test process; no other window or process is touched.
            unsafe {
                // WindowFromPoint skips static text controls.
                let class = wide("EDIT");
                let title = wide("PixPilot live smoke test");
                let hwnd = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    title.as_ptr(),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    360,
                    240,
                    std::ptr::null_mut(),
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
    }

    impl Drop for TestWindow {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            unregister_test_window(self.0);
            // SAFETY: destroys only the window this test created.
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }

    /// Opt-in live smoke test: creates a temporary window this test owns,
    /// registers it in the cfg(test) allowlist, and drives the real action
    /// path against it. Nothing outside that window is touched. Run with:
    /// `cargo test -- --ignored live_smoke_test`
    #[test]
    #[ignore = "live desktop test: creates a real temporary window"]
    fn live_smoke_test() -> Result<(), String> {
        init_dpi();
        let window = TestWindow::create()?;
        register_test_window(window.0);

        let grant = || true;
        let deny = || false;
        let w = describe_window(window.0).ok_or("test window must be eligible")?;
        assert!(w.app.to_lowercase().ends_with(".exe"));

        // Deterministic rejections; no desktop state needed.
        assert!(perform(&w.id, Action::Move(5, 5), &deny).is_err());
        assert!(perform(&w.id, Action::Key(String::from("f4")), &grant).is_err());
        assert!(perform(&w.id, Action::Text(String::from("bad\ninput")), &grant).is_err());
        assert!(perform(&w.id, Action::Click(5, 5, String::from("middle")), &grant).is_err());
        assert!(perform(&w.id, Action::Scroll(5, 5, 0), &grant).is_err());
        assert!(lookup("zz.0.0.00000000").is_err());
        assert!(lookup("1234.0.0.00000000").is_err());

        // Foreground is granted by the OS only when this test process is
        // allowed to take it; denial is inconclusive, not a failure.
        let _ = focus(&w.id);
        if foreground_is(window.0) {
            perform(&w.id, Action::Move(8, 8), &grant)?;
            perform(&w.id, Action::Click(8, 8, String::from("left")), &grant)?;
            perform(&w.id, Action::Scroll(8, 8, -3), &grant)?;
            perform(&w.id, Action::Text(String::from("PixPilot")), &grant)?;
            perform(&w.id, Action::Key(String::from("enter")), &grant)?;
            perform(&w.id, Action::Drag(8, 8, 40, 40), &grant)?;
            assert!(perform(&w.id, Action::Move(-1, -1), &grant).is_err());
        } else {
            return Err(String::from(
                "foreground grant denied; pointer path not exercised",
            ));
        }
        Ok(())
    }
}
