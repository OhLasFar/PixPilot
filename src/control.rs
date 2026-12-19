//! The local consent control window: the only place a session can be
//! granted, plus the always-on-top activity indicator and the global
//! Ctrl+Alt+F10 emergency stop hotkey.
//!
//! Page <-> host contract (`window.chrome.webview.postMessage`):
//! - `{type:'state'}` (the page polls every second) -> [`post_state`]
//! - `{type:'windows'}` -> `{type:'windows',windows:[{id,title,app,width,height}]}`
//! - `{type:'grant',scope:'window',id,seconds}` -> grant or `{type:'error',message}`
//! - `{type:'grant',scope:'desktop',seconds}` -> desktop grant or error
//! - `{type:'stop'}` -> revoke + fresh state
//! - `{type:'theme',light}` is consumed inside [`crate::webhost`].
//!
//! The picker list stays in the UI. Desktop screenshots can include
//! titles and contents of every visible application.
//!
//! SAFETY (indicator + hotkey sections): all Win32 calls run on the UI
//! thread that owns the windows; handles are ours; buffers outlive calls.

#![allow(
    unsafe_code,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::doc_markdown
)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};

use crate::session::{self, GrantScope};
use crate::state::Shared;
use crate::webhost;

/// Control window class (unique; not shared with PixTray).
const CLASS: &str = "PixPilotControl";
/// Always-on-top indicator window class.
const INDICATOR_CLASS: &str = "PixPilotIndicator";
/// `RegisterHotKey` id for the emergency stop.
const HOTKEY_ID: i32 = 1;

thread_local! {
    static SHARED: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
    /// The control window has focus (indicator only shows when it does not).
    static FOCUSED: Cell<bool> = const { Cell::new(true) };
    /// Indicator window handle, created lazily.
    static INDICATOR: Cell<isize> = const { Cell::new(0) };
    /// The indicator is showing a whole-desktop grant.
    static INDICATOR_DESKTOP: Cell<bool> = const { Cell::new(false) };
    static FRENCH: Cell<bool> = const { Cell::new(false) };
    /// Desktop indicator side: -1 left, 1 right; window grants stay centered.
    static INDICATOR_SIDE: Cell<i32> = const { Cell::new(1) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn shared() -> Option<Arc<Shared>> {
    SHARED.with(|s| s.borrow().clone())
}

/// Open the control window and run the UI loop. Returns the process exit
/// code after the window closes (the caller exits, stopping MCP too).
///
/// Fails closed: without a working `WebView2` there is no consent UI, so
/// no input can ever be authorized and we exit nonzero.
pub fn run(shared: &Arc<Shared>) -> i32 {
    crate::input::init_dpi();
    if !webhost::runtime_available() {
        eprintln!("PixPilot: WebView2 runtime not found; cannot show the control window");
        return 1;
    }
    SHARED.with(|s| *s.borrow_mut() = Some(Arc::clone(shared)));
    let spec = webhost::Spec {
        class: CLASS,
        title: "PixPilot".to_string(),
        size: (920, 680),
        min: (680, 520),
        maximized: false,
        light: false,
        page: webhost::with_fonts(include_str!("web/app.html")),
        mappings: Vec::new(),
        data_dir: profile_dir(),
        on_message: Box::new(on_message),
        on_app: Box::new(on_app),
        on_hotkey: Some(Box::new(on_hotkey)),
        on_focus: Some(Box::new(on_focus)),
        on_close: Box::new(|| true),
        on_fail: Box::new(|| std::process::exit(1)),
    };
    let hwnd = match webhost::open(spec) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("PixPilot: {e}");
            return 1;
        }
    };
    shared.hwnd.store(hwnd, Ordering::SeqCst);
    // The MCP client may have disconnected before the window existed:
    // its quit flag is set but no `WM_APP_EVENT` was ever posted, so
    // honor it now instead of entering the loop forever.
    let quitting = shared.quit.load(Ordering::SeqCst);
    // Only an interactive MCP session reserves the emergency hotkey; a
    // standalone setup window must not take Ctrl+Alt+F10 from other apps.
    // Fail closed: without the emergency stop, consent is refused.
    let hotkey_registered = shared.interactive && !quitting && register_hotkey(hwnd);
    shared.hotkey_ok.store(hotkey_registered, Ordering::SeqCst);
    if shared.interactive && !hotkey_registered {
        eprintln!("PixPilot: cannot register emergency stop Ctrl+Alt+F10; consent will be refused");
    }
    if quitting {
        webhost::destroy();
    }
    webhost::run_loop();
    // The window is gone: stop input and exit, even if stdin stays open.
    if hotkey_registered {
        unregister_hotkey(hwnd);
    }
    indicator_destroy();
    if let Ok(mut s) = shared.session.lock() {
        s.revoke();
    }
    // Let an in-flight action unwind so held buttons/keys are released
    // before the process exits (bounded).
    crate::state::drain_actions(shared);
    shared.quit.store(true, Ordering::SeqCst);
    0
}

/// Wake the UI thread so it re-reads shared state (`stop` tool, quit).
pub fn notify_ui(sh: &Shared) {
    let hwnd = sh.hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        webhost::post_app(hwnd);
    }
}

/// Ask the process to exit: the control window is destroyed, its
/// destruction ends the message loop, and `run` returns. Called when the
/// MCP client disconnects (stdin EOF).
pub fn request_quit(sh: &Shared) {
    sh.quit.store(true, Ordering::SeqCst);
    notify_ui(sh);
}

/// Dedicated WebView2 profile (isolated from PixTray and the browser).
fn profile_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("PixPilot")
        .join("webview2")
}

fn exe_path() -> String {
    std::env::current_exe().map_or_else(
        |_| "PixPilot.exe".to_string(),
        |p| p.to_string_lossy().into_owned(),
    )
}

fn on_message(raw: &str) {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    match v["type"].as_str() {
        Some("state") => post_state(),
        Some("language") => {
            FRENCH.set(v["language"] == "fr");
            let ind = INDICATOR.get();
            if ind != 0 {
                // SAFETY: only repaint the indicator owned by this UI thread.
                unsafe {
                    windows_sys::Win32::Graphics::Gdi::InvalidateRect(
                        ind as HWND,
                        std::ptr::null(),
                        1,
                    );
                }
            }
        }
        Some("windows") => {
            let windows = crate::input::windows();
            webhost::post(&json!({"type": "windows", "windows": windows}));
        }
        Some("grant") => on_grant(&v),
        Some("stop") => {
            revoke();
            post_state();
        }
        _ => {}
    }
}

/// `{type:'state',connected,active,scope,remaining,window,hotkey,exe}`.
/// `scope` is `window`, `desktop` or null; `remaining` is null for a
/// grant that lasts until stop or disconnect. `window` is null for a
/// desktop grant, which instead carries `desktop` virtual-screen bounds.
fn post_state() {
    let Some(sh) = shared() else { return };
    sweep(&sh);
    let grant = sh
        .session
        .lock()
        .ok()
        .and_then(|s| s.authorized(Instant::now()));
    let window = grant
        .as_ref()
        .and_then(|g| g.scope.window_id())
        .and_then(|id| crate::input::lookup(id).ok());
    let scope = grant.as_ref().map(|g| {
        if g.scope.is_desktop() {
            "desktop"
        } else {
            "window"
        }
    });
    let remaining = grant
        .as_ref()
        .and_then(|g| g.remaining)
        .map(|r| r.as_secs());
    let desktop = grant
        .as_ref()
        .is_some_and(|g| g.scope.is_desktop())
        .then(crate::input::desktop_bounds);
    webhost::post(&json!({
        "type": "state",
        "connected": sh.is_connected(),
        "active": grant.is_some(),
        "scope": scope,
        "remaining": remaining,
        "window": window,
        "desktop": desktop,
        "hotkey": sh.hotkey_ok.load(Ordering::SeqCst),
        "exe": exe_path(),
    }));
    refresh_indicator(&sh);
}

fn post_error(message: &str) {
    webhost::post(&json!({"type": "error", "message": message}));
}

/// `{type:'grant',scope,seconds[,id]}`: the local consent. Every rejection
/// is a visible error, never a silent no-op. `seconds` is 0, 60, 300 or
/// 900; 0 lasts until stop or disconnect.
fn on_grant(v: &Value) {
    let Some(sh) = shared() else { return };
    if sh.headless || !sh.is_connected() {
        post_error("PixPilot has no live MCP client handshake; it cannot grant input control");
        return;
    }
    if !sh.hotkey_ok.load(Ordering::SeqCst) {
        post_error("the emergency stop hotkey Ctrl+Alt+F10 is not registered; consent is refused");
        return;
    }
    let (scope, ttl) = match grant_request(v) {
        Ok(request) => request,
        Err(message) => {
            post_error(&message);
            return;
        }
    };
    if let Some(id) = scope.window_id()
        && crate::input::lookup(id).is_err()
    {
        post_error("the selected window no longer exists");
        return;
    }
    if scope.is_desktop() && ensure_indicator(sh.hwnd.load(Ordering::SeqCst)) == 0 {
        post_error("Desktop control requires a visible stop button.");
        return;
    }
    let granted = sh
        .session
        .lock()
        .is_ok_and(|mut s| sh.is_connected() && s.grant(scope.clone(), ttl, Instant::now()));
    if !granted {
        post_error("could not start the session");
        return;
    }
    match &scope {
        GrantScope::Window(id) => {
            // Focus only ever happens after a window grant (input contract).
            if let Err(e) = crate::input::focus(id) {
                eprintln!("PixPilot: cannot focus the authorized window: {e}");
            }
        }
        GrantScope::Desktop => minimize_control(&sh),
    }
    post_state();
}

/// Strictly decode one local grant request. The bridge accepts only the
/// two documented shapes; a malformed request never defaults to desktop.
fn grant_request(v: &Value) -> Result<(GrantScope, Option<Duration>), String> {
    let scope = v
        .get("scope")
        .and_then(Value::as_str)
        .ok_or_else(|| String::from("invalid grant scope; expected `window` or `desktop`"))?;
    let seconds = v
        .get("seconds")
        .and_then(Value::as_u64)
        .ok_or_else(|| String::from("missing or invalid `seconds`"))?;
    if !session::ALLOWED_TTL_SECS.contains(&seconds) {
        return Err(String::from(
            "invalid duration; allowed values are 0, 60, 300 and 900 seconds",
        ));
    }
    let ttl = (seconds != 0).then(|| Duration::from_secs(seconds));
    match scope {
        "window" => {
            let id = v
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| String::from("a window grant needs a window `id`"))?;
            if id.is_empty() {
                return Err(String::from("a window grant needs a window `id`"));
            }
            Ok((GrantScope::window(id), ttl))
        }
        "desktop" => {
            if v.get("id").is_some() {
                return Err(String::from("a desktop grant cannot include a window `id`"));
            }
            Ok((GrantScope::Desktop, ttl))
        }
        _ => Err(String::from(
            "invalid grant scope; expected `window` or `desktop`",
        )),
    }
}

/// Ctrl+Alt+F10: immediate global stop.
fn on_hotkey() {
    if revoke() {
        eprintln!("PixPilot: input control stopped by Ctrl+Alt+F10");
    }
    post_state();
}

fn on_focus(focused: bool) {
    FOCUSED.set(focused);
    if let Some(sh) = shared() {
        refresh_indicator(&sh);
    }
}

/// `WM_APP_EVENT` from the worker thread (MCP `stop`, client disconnect).
fn on_app() {
    let Some(sh) = shared() else { return };
    if sh.quit.load(Ordering::SeqCst) {
        webhost::destroy();
        return;
    }
    post_state();
}

/// Revoke the session if one is active; refreshes the indicator.
fn revoke() -> bool {
    let Some(sh) = shared() else { return false };
    let changed = sh.session.lock().is_ok_and(|mut s| s.revoke());
    refresh_indicator(&sh);
    changed
}

/// Expiry is enforced by `authorized`; also revoke when the authorized
/// window disappears (target loss).
fn sweep(sh: &Shared) {
    let gone = sh
        .session
        .lock()
        .ok()
        .and_then(|s| s.authorized(Instant::now()))
        .is_some_and(|g| {
            g.scope
                .window_id()
                .is_some_and(|id| crate::input::lookup(id).is_err())
        });
    if gone {
        let _ = sh.session.lock().map(|mut s| s.revoke());
    }
}

/// Minimize the consent window after a desktop grant so the authorized
/// agent can work in other applications. The indicator and hotkey remain
/// the visible stop controls while it is minimized.
fn minimize_control(sh: &Shared) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, ShowWindow};
    let hwnd = sh.hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        // SAFETY: `hwnd` is our own control window on the UI thread.
        unsafe {
            let _ = ShowWindow(hwnd as HWND, SW_MINIMIZE);
        }
    }
    FOCUSED.set(false);
}

fn register_hotkey(hwnd: isize) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, VK_F10,
    };
    // SAFETY: `hwnd` is our live control window on the UI thread; the id
    // is unique in this process.
    unsafe {
        RegisterHotKey(
            hwnd as HWND,
            HOTKEY_ID,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            u32::from(VK_F10),
        ) != 0
    }
}

fn unregister_hotkey(hwnd: isize) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey;
    // SAFETY: unregisters the id we registered on our own window.
    unsafe {
        UnregisterHotKey(hwnd as HWND, HOTKEY_ID);
    }
}

// ---- always-on-top activity indicator ------------------------------------

/// Show the indicator while a grant is active and the control window is
/// not focused. A desktop grant is stronger and stays visible even when
/// the consent window still has focus, including while it is minimized.
fn refresh_indicator(sh: &Shared) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_TOPMOST, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
        SetWindowPos, ShowWindow,
    };
    let grant = sh
        .session
        .lock()
        .ok()
        .and_then(|s| s.authorized(Instant::now()));
    let desktop = grant.as_ref().is_some_and(|g| g.scope.is_desktop());
    let show = grant.is_some() && (desktop || !FOCUSED.get());
    INDICATOR_DESKTOP.set(desktop);
    if show {
        let main = sh.hwnd.load(Ordering::SeqCst);
        if main == 0 {
            return;
        }
        let ind = ensure_indicator(main);
        if ind != 0 {
            position_indicator(ind);
            // SAFETY: `ind` is our own window on this thread.
            unsafe {
                ShowWindow(ind as HWND, SW_SHOWNA);
                let _ = SetWindowPos(
                    ind as HWND,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    } else {
        let ind = INDICATOR.get();
        if ind != 0 {
            // SAFETY: `ind` is our own window on this thread.
            unsafe {
                ShowWindow(ind as HWND, SW_HIDE);
            }
        }
    }
}

/// Create the indicator window once (hidden). Window grants use the
/// original top-center strip; desktop grants use a wider strip parked on a
/// top corner so it does not permanently cover top-center controls.
fn ensure_indicator(main_hwnd: isize) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, GWLP_HINSTANCE, GetWindowLongPtrW, IDC_HAND, IsWindow, LoadCursorW,
        RegisterClassExW, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    let existing = INDICATOR.get();
    if existing != 0 {
        // SAFETY: `existing` is a handle we created on this thread.
        if unsafe { IsWindow(existing as HWND) } != 0 {
            return existing;
        }
        INDICATOR.set(0);
    }
    let name = wide(INDICATOR_CLASS);
    // SAFETY: standard Win32 registration + creation on the UI thread;
    // `name` outlives both calls (the API copies the class name).
    unsafe {
        let hinst = GetWindowLongPtrW(main_hwnd as HWND, GWLP_HINSTANCE);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(indicator_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst as _,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_HAND),
            // Electric pink on dark: impossible to miss.
            hbrBackground: windows_sys::Win32::Graphics::Gdi::CreateSolidBrush(0x0088_2eff),
            lpszMenuName: std::ptr::null(),
            lpszClassName: name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&raw const wc);
        let (w, h) = indicator_size();
        let title = wide("PixPilot");
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            w,
            h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst as _,
            std::ptr::null(),
        );
        INDICATOR.set(hwnd as isize);
        hwnd as isize
    }
}

fn indicator_scale(v: i32) -> i32 {
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
    // SAFETY: read-only system DPI query.
    let dpi = unsafe { GetDpiForSystem().max(96) as i32 };
    v * dpi / 96
}

fn indicator_size() -> (i32, i32) {
    if INDICATOR_DESKTOP.get() {
        (indicator_scale(560), indicator_scale(34))
    } else {
        (indicator_scale(420), indicator_scale(30))
    }
}

/// Place and size the indicator. Desktop mode starts at the top-right and
/// moves to the opposite corner on right-click. It stays still on hover
/// so the user can always reach Stop.
fn position_indicator(hwnd: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETWORKAREA, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowPos,
        SystemParametersInfoW,
    };
    if hwnd == 0 {
        return;
    }
    let (w, h) = indicator_size();
    let mut rc = RECT::default();
    // SAFETY: `rc` is a valid stack out pointer.
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            (&raw mut rc).cast::<core::ffi::c_void>(),
            0,
        );
    }
    let margin = indicator_scale(12);
    let x = if INDICATOR_DESKTOP.get() {
        if INDICATOR_SIDE.get() < 0 {
            rc.left + margin
        } else {
            rc.right - w - margin
        }
    } else {
        rc.left + (rc.right - rc.left - w).max(0) / 2
    };
    let y = rc.top + margin;
    // SAFETY: `hwnd` is our own indicator window on the UI thread.
    unsafe {
        let _ = SetWindowPos(
            hwnd as HWND,
            std::ptr::null_mut(),
            x,
            y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

fn indicator_destroy() {
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;
    let ind = INDICATOR.get();
    if ind != 0 {
        // SAFETY: our own window on the UI thread.
        unsafe {
            DestroyWindow(ind as HWND);
        }
        INDICATOR.set(0);
    }
}

/// Paints the warning strip.
///
/// SAFETY: `lppaint`/`lprc` out pointers are stack-owned; the text buffer
/// outlives `DrawTextW`.
unsafe extern "system" fn indicator_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DrawTextW, EndPaint, GetStockObject,
        PAINTSTRUCT, SYSTEM_FONT, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, GetClientRect, WM_CLOSE, WM_LBUTTONUP, WM_PAINT, WM_RBUTTONUP,
    };
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &raw mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &raw mut rc);
                let font = GetStockObject(SYSTEM_FONT);
                SelectObject(hdc, font);
                SetBkMode(hdc, TRANSPARENT as i32);
                SetTextColor(hdc, 0x0011_001f);
                let text = match (INDICATOR_DESKTOP.get(), FRENCH.get()) {
                    (true, true) => {
                        "PixPilot Bureau | Clic pour arrêter (Ctrl+Alt+F10) | Clic droit pour déplacer"
                    }
                    (true, false) => {
                        "PixPilot Desktop | Click to stop (Ctrl+Alt+F10) | Right-click to move"
                    }
                    (false, true) => "PixPilot Fenêtre | Clic pour arrêter (Ctrl+Alt+F10)",
                    (false, false) => "PixPilot Window | Click to stop (Ctrl+Alt+F10)",
                };
                let text: Vec<u16> = text.encode_utf16().collect();
                DrawTextW(
                    hdc,
                    text.as_ptr(),
                    text.len() as i32,
                    &raw mut rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                EndPaint(hwnd, &raw const ps);
                0
            }
            WM_RBUTTONUP => {
                if INDICATOR_DESKTOP.get() {
                    let side = INDICATOR_SIDE.get();
                    INDICATOR_SIDE.set(if side < 0 { 1 } else { -1 });
                    position_indicator(hwnd as isize);
                }
                0
            }
            WM_LBUTTONUP | WM_CLOSE => {
                if revoke() {
                    eprintln!("PixPilot: input control stopped from the indicator");
                }
                post_state();
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_request_accepts_the_two_documented_shapes() {
        let (scope, ttl) = grant_request(&json!({
            "type": "grant",
            "scope": "desktop",
            "seconds": 0,
        }))
        .unwrap();
        assert_eq!(scope, GrantScope::Desktop);
        assert_eq!(ttl, None);

        let (scope, ttl) = grant_request(&json!({
            "type": "grant",
            "scope": "window",
            "id": "abc.1.2.3",
            "seconds": 60,
        }))
        .unwrap();
        assert_eq!(scope.window_id(), Some("abc.1.2.3"));
        assert_eq!(ttl, Some(Duration::from_secs(60)));
    }

    #[test]
    fn grant_request_rejects_malformed_scope_and_duration() {
        for request in [
            json!({"type": "grant", "scope": "all", "seconds": 60}),
            json!({"type": "grant", "scope": "desktop", "seconds": 30}),
            json!({"type": "grant", "scope": "desktop", "seconds": 60, "id": "x"}),
            json!({"type": "grant", "scope": "desktop", "seconds": 0, "id": null}),
            json!({"type": "grant", "scope": "window", "seconds": 60}),
            json!({"type": "grant", "scope": "window", "id": "", "seconds": 60}),
            json!({"type": "grant", "scope": "window", "id": "x", "seconds": "60"}),
        ] {
            assert!(grant_request(&request).is_err(), "accepted {request}");
        }
    }
}
