//! The local consent control window: the only place a session can be
//! granted, plus the always-on-top activity indicator and the global
//! Ctrl+Alt+F10 emergency stop hotkey.
//!
//! Page <-> host contract (`window.chrome.webview.postMessage`):
//! - `{type:'state'}` (the page polls every second) -> [`post_state`]
//! - `{type:'windows'}` -> `{type:'windows',windows:[{id,title,app,width,height}]}`
//! - `{type:'grant',id,seconds}` -> grant or `{type:'error',message}`
//! - `{type:'stop'}` -> revoke + fresh state
//! - `{type:'theme',light}` is consumed inside [`crate::webhost`].
//!
//! Window lists and titles never leave this process: the agent only ever
//! learns about the single authorized window, through `status`.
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

use crate::session;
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

/// `{type:'state',connected,active,remaining,window,hotkey,exe}`.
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
        .and_then(|g| crate::input::lookup(&g.window_id).ok());
    webhost::post(&json!({
        "type": "state",
        "connected": sh.is_connected(),
        "active": grant.is_some(),
        "remaining": grant.as_ref().map_or(0, |g| g.remaining.as_secs()),
        "window": window,
        "hotkey": sh.hotkey_ok.load(Ordering::SeqCst),
        "exe": exe_path(),
    }));
    refresh_indicator(&sh);
}

fn post_error(message: &str) {
    webhost::post(&json!({"type": "error", "message": message}));
}

/// `{type:'grant',id,seconds}`: the local consent. Every rejection is a
/// visible error, never a silent no-op.
fn on_grant(v: &Value) {
    let Some(sh) = shared() else { return };
    let id = v.get("id").and_then(Value::as_str).unwrap_or_default();
    let seconds = v.get("seconds").and_then(Value::as_u64).unwrap_or_default();
    if sh.headless || !sh.is_connected() {
        post_error("PixPilot has no live MCP client handshake; it cannot grant input control");
        return;
    }
    if sh.headless || !sh.hotkey_ok.load(Ordering::SeqCst) {
        post_error("the emergency stop hotkey Ctrl+Alt+F10 is not registered; consent is refused");
        return;
    }
    if !session::ALLOWED_TTL_SECS.contains(&seconds) {
        post_error("invalid duration; allowed values are 60, 300 and 900 seconds");
        return;
    }
    if id.is_empty() || crate::input::lookup(id).is_err() {
        post_error("the selected window no longer exists");
        return;
    }
    let granted = sh
        .session
        .lock()
        .map(|mut s| s.grant(id, Duration::from_secs(seconds), Instant::now()))
        .unwrap_or(false);
    if !granted {
        post_error("could not start the session");
        return;
    }
    // Focus only ever happens after a grant (input contract).
    if let Err(e) = crate::input::focus(id) {
        eprintln!("PixPilot: cannot focus the authorized window: {e}");
    }
    post_state();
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
    let changed = sh.session.lock().map(|mut s| s.revoke()).unwrap_or(false);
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
        .is_some_and(|g| crate::input::lookup(&g.window_id).is_err());
    if gone {
        let _ = sh.session.lock().map(|mut s| s.revoke());
    }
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
/// not focused; hide it otherwise. An active agent session is never
/// invisible to the user.
fn refresh_indicator(sh: &Shared) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_TOPMOST, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
        SetWindowPos, ShowWindow,
    };
    let active = sh
        .session
        .lock()
        .ok()
        .and_then(|s| s.authorized(Instant::now()))
        .is_some();
    let show = active && !FOCUSED.get();
    if show {
        let main = sh.hwnd.load(Ordering::SeqCst);
        if main == 0 {
            return;
        }
        let ind = ensure_indicator(main);
        if ind != 0 {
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

/// Create the indicator window once (hidden), centered at the top of the
/// work area. Returns its handle, or 0 on failure.
fn ensure_indicator(main_hwnd: isize) -> isize {
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, GWLP_HINSTANCE, GetWindowLongPtrW, IsWindow, RegisterClassExW,
        SPI_GETWORKAREA, SystemParametersInfoW, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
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
            hCursor: std::ptr::null_mut(),
            // Electric pink on dark: impossible to miss.
            hbrBackground: windows_sys::Win32::Graphics::Gdi::CreateSolidBrush(0x0088_2eff),
            lpszMenuName: std::ptr::null(),
            lpszClassName: name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&raw const wc);
        let dpi = GetDpiForSystem().max(96) as i32;
        let scale = |v: i32| v * dpi / 96;
        let (w, h) = (scale(420), scale(30));
        let mut rc = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            (&raw mut rc).cast::<core::ffi::c_void>(),
            0,
        );
        let x = rc.left + (rc.right - rc.left - w).max(0) / 2;
        let y = rc.top + scale(12);
        let title = wide("PixPilot");
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            x,
            y,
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
    use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, GetClientRect, WM_PAINT};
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
                SetTextColor(hdc, 0x00ff_ffff);
                let text: Vec<u16> = "PIXPILOT INPUT ACTIVE - Ctrl+Alt+F10 stops it"
                    .encode_utf16()
                    .collect();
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
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
