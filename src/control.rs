//! The local consent shell: a tray-resident app (or an `mcp` child's
//! sidecar UI) around a hidden message window. The same three surfaces
//! always apply while the session file is armed:
//! - the tray icon (resident mode): toggle agent control, open the
//!   settings surface, quit. It is also the armed-state indicator: hot
//!   pink with a white dot and an "agent control ON" tooltip while
//!   armed, dim otherwise.
//! - the agent cursor (`crate::cursor`, `mcp` children only): the
//!   agent's own pointer with its name tag, gliding to every action
//!   while the user's pointer stays theirs; hidden when consent ends.
//! - the Ctrl+Alt+F10 global emergency stop.
//!
//! Consent is a single Desktop grant in `session.json`, armed from the
//! tray, the control window or the `PixPilot.exe arm` command (PixTray's
//! Extensions page runs it; the emergency-hotkey check still applies) -
//! or automatically at start when `config.json` sets `bypass_all`
//! ([`crate::state::auto_arm`]; the hotkey check still applies).
//! Cross-process control travels through request files in `session_dir()`
//! plus the CLI: a hidden window cannot be found reliably across
//! processes, so `arm`, `stop`, `state` and `quit` are the contract.
//! It lasts until stopped and is shared with every `mcp` child process.
//! The control window itself opens only on demand - and only when
//! PixTray is absent - and closing it never quits the app.
//!
//! Page <-> host contract (`window.chrome.webview.postMessage`):
//! - `{type:'state'}` (the page polls every second) -> [`post_state`]
//! - `{type:'grant'}` -> arm desktop control or `{type:'error',message}`
//! - `{type:'stop'}` -> revoke + fresh state
//! - `{type:'theme',light}` is consumed inside [`crate::webhost`].
//!
//! SAFETY (whole module): all Win32 calls run on the UI thread that owns
//! the windows; handles are ours; buffers outlive calls.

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
use std::time::Instant;

use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM};

use crate::session::{ActiveGrant, GrantScope, SessionManager, session_dir};
use crate::state::Shared;
use crate::webhost;

/// Control window class (unique; not shared with PixTray).
const CLASS: &str = "PixPilotControl";
/// Hidden message window classes: resident vs mcp child (a second
/// instance must find the resident's window, not a child's).
const MSG_CLASS: [&str; 2] = ["PixPilotMsg", "PixPilotAgentMsg"];
/// `RegisterHotKey` id for the emergency stop.
const HOTKEY_ID: i32 = 1;
/// Timers on the message window.
const TIMER_POLL: usize = 1;
/// Request files a sibling process drops into `session_dir()`: a second
/// `PixPilot.exe` writes `ui.request` to surface settings, `PixPilot.exe
/// quit` writes `quit.request`. [`poll_tick`] consumes them; window
/// handles cannot be found reliably across processes.
const UI_REQUEST: &str = "ui.request";
const QUIT_REQUEST: &str = "quit.request";
/// Requests older than this are ignored: a stale file must not act on a
/// freshly started resident.
const REQUEST_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// A single `PixPilot.exe` resident instance per user session.
const RESIDENT_MUTEX: &str = "Local\\PixPilotResident";
/// Whoever successfully registers Ctrl+Alt+F10 marks this: consent is
/// only meaningful while some PixPilot holds the emergency stop.
const HOTKEY_MUTEX: &str = "Local\\PixPilotHotkey";

/// How this process should surface the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// `PixPilot.exe`: tray icon + everything. Single instance.
    Resident,
    /// `PixPilot.exe mcp`: hotkey + cursor, no tray icon, the
    /// control window only opens when the user asks for it through a
    /// resident instance (issue #1: the mcp child never pops a window).
    Agent,
}

thread_local! {
    static SHARED: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
    /// Handles of the two named mutexes this process may hold.
    static MUTEXES: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
    /// The control window handle (webview), 0 while closed.
    static WINDOW: Cell<isize> = const { Cell::new(0) };
    /// Resident: keep a tray icon alive.
    static TRAY: RefCell<Option<tray_icon::TrayIcon>> = const { RefCell::new(None) };
    /// Menu items kept for their generated ids.
    static TRAY_ITEMS: RefCell<Vec<tray_icon::menu::MenuId>> =
        const { RefCell::new(Vec::new()) };
    /// The "Agent control" check item, kept to mirror the session file.
    static TRAY_TOGGLE: RefCell<Option<tray_icon::menu::CheckMenuItem>> =
        const { RefCell::new(None) };
    /// This process registered Ctrl+Alt+F10.
    static HOTKEY_OWNED: Cell<bool> = const { Cell::new(false) };
    /// Last armed state pushed into the tray visuals.
    static TRAY_ARMED: Cell<Option<bool>> = const { Cell::new(None) };
}

/// `Mode::Resident` -> class 0, `Mode::Agent` -> class 1.
fn msg_class(mode: Mode) -> &'static str {
    match mode {
        Mode::Resident => MSG_CLASS[0],
        Mode::Agent => MSG_CLASS[1],
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn shared() -> Option<Arc<Shared>> {
    SHARED.with(|s| s.borrow().clone())
}

// ---- named mutexes -------------------------------------------------------

/// Create a named mutex. `None` when it already exists (another PixPilot
/// holds the role).
fn take_mutex(name: &str) -> Option<isize> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let n = wide(name);
    // SAFETY: `n` outlives the call; the returned handle is ours.
    let h = unsafe { CreateMutexW(std::ptr::null(), 0, n.as_ptr()) };
    if h.is_null() {
        return None;
    }
    // SAFETY: h is valid.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // SAFETY: closing a handle we own.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(h);
        }
        return None;
    }
    MUTEXES.with(|v| v.borrow_mut().push(h as isize));
    Some(h as isize)
}

/// Does some PixPilot process hold this mutex right now?
fn mutex_held(name: &str) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::OpenMutexW;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    let n = wide(name);
    // SAFETY: `n` outlives the call.
    let h = unsafe { OpenMutexW(SYNCHRONIZE, 0, n.as_ptr()) };
    if h.is_null() {
        // Distinguish "no mutex" from "access denied": ERROR_FILE_NOT_FOUND
        // means free; anything else means something is there.
        // SAFETY: read-only error fetch.
        return unsafe { GetLastError() } != 2; // ERROR_FILE_NOT_FOUND
    }
    // SAFETY: closing a handle we own.
    unsafe {
        CloseHandle(h);
    }
    true
}

fn release_mutexes() {
    use windows_sys::Win32::Foundation::CloseHandle;
    MUTEXES.with(|v| {
        for h in v.borrow_mut().drain(..) {
            // SAFETY: mutex handles we created.
            unsafe {
                CloseHandle(h as _);
            }
        }
    });
}

// ---- entry point ---------------------------------------------------------

/// Run the UI thread. `mode` picks the surfaces (see [`Mode`]).
/// Returns the process exit code.
pub fn run(shared: &Arc<Shared>, mode: Mode) -> i32 {
    crate::input::init_dpi();
    SHARED.with(|s| *s.borrow_mut() = Some(Arc::clone(shared)));

    if mode == Mode::Resident && take_mutex(RESIDENT_MUTEX).is_none() {
        // A resident already runs: ask it to surface settings and exit.
        let _ = std::fs::write(session_dir().join(UI_REQUEST), b"");
        return 0;
    }

    let msg = create_msg_window(mode);
    if msg == 0 {
        eprintln!("PixPilot: cannot create the message window");
        return 1;
    }
    shared.hwnd.store(msg, Ordering::SeqCst);

    // Ctrl+Alt+F10: whoever registers first marks HOTKEY_MUTEX so a
    // sibling PixPilot knows the emergency stop is held somewhere.
    let hotkey = shared.interactive && register_hotkey(msg);
    HOTKEY_OWNED.set(hotkey);
    if hotkey {
        let _ = take_mutex(HOTKEY_MUTEX);
    }
    shared.hotkey_ok.store(hotkey_available(), Ordering::SeqCst);
    if shared.interactive && !hotkey && !mutex_held(HOTKEY_MUTEX) {
        eprintln!("PixPilot: cannot register emergency stop Ctrl+Alt+F10; consent will be refused");
    }
    // `bypass_all` (config.json): arm once at start, no manual step.
    // Still fails closed while no PixPilot holds the emergency stop.
    crate::state::auto_arm(shared, hotkey_available());

    if mode == Mode::Resident {
        // Elevated resident (issue #35): declare the marker `mcp`
        // children check and serve the pipe that spawns elevated `mcp`
        // siblings for them.
        crate::elevated::mark_resident(true);
        if crate::integrity::self_elevated() {
            std::thread::spawn(crate::elevated::serve);
        }
        tray_build();
    }
    start_timers(msg);
    webhost::run_loop();
    teardown(shared, mode);
    0
}

/// Consume a request file a sibling process dropped into `session_dir()`.
/// `false` when absent or older than [`REQUEST_TTL`]: a stale file left
/// behind by a crash must never act on a freshly started resident.
fn take_request(name: &str) -> bool {
    let path = session_dir().join(name);
    let fresh = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age <= REQUEST_TTL);
    // Remove either way: the request is consumed or stale.
    std::fs::remove_file(&path).is_ok() && fresh
}

// ---- one-shot commands (`PixPilot.exe arm|stop|state|quit`) --------------
// The control contract for PixTray and any local UI: the session file and
// the named mutexes stay PixPilot internals behind these verbs.

/// `PixPilot.exe arm`: grant desktop consent. Arming still fails closed
/// when no interactive PixPilot holds the Ctrl+Alt+F10 emergency stop -
/// consent with no way to stop it is refused.
pub fn arm_cli() -> i32 {
    if !mutex_held(HOTKEY_MUTEX) {
        eprintln!(
            "PixPilot: no interactive PixPilot is running; the emergency stop is not registered"
        );
        return 1;
    }
    let mut session = SessionManager::new();
    if session.grant(&GrantScope::Desktop, None, Instant::now()) {
        0
    } else {
        eprintln!("PixPilot: could not write the consent state");
        1
    }
}

/// `PixPilot.exe stop`: revoke consent. Idempotent and always safe.
pub fn stop_cli() -> i32 {
    let mut session = SessionManager::new();
    let _ = session.revoke();
    0
}

/// `PixPilot.exe state`: one JSON line on stdout so a local UI can read
/// the contract without touching PixPilot internals.
pub fn state_cli() -> i32 {
    let session = SessionManager::new();
    println!(
        "{{\"running\":{},\"armed\":{},\"hotkey\":{},\"bypass_all\":{},\"version\":\"{}\"}}",
        mutex_held(RESIDENT_MUTEX),
        session.authorized(Instant::now()).is_some(),
        mutex_held(HOTKEY_MUTEX),
        crate::config::Config::load().bypass_all,
        env!("CARGO_PKG_VERSION"),
    );
    0
}

/// `PixPilot.exe quit`: ask the resident to exit through `quit.request`
/// (it revokes consent on the way out); with no resident running only the
/// armed file is reset.
pub fn quit_cli() -> i32 {
    let mut session = SessionManager::new();
    let _ = session.revoke();
    if mutex_held(RESIDENT_MUTEX) {
        let _ = std::fs::write(session_dir().join(QUIT_REQUEST), b"");
    }
    0
}

/// Wait, bounded, for the process quit path: the message loop ends when
/// the hidden window is destroyed.
fn teardown(shared: &Shared, mode: Mode) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{KillTimer, PostQuitMessage};
    let msg = shared.hwnd.load(Ordering::SeqCst);
    // Closing the app is a stop: the resident revokes the armed file so
    // nothing keeps serving after PixPilot is gone. The mcp child does
    // NOT revoke on exit (arming is the user's intent, not the client's).
    if mode == Mode::Resident {
        revoke(shared);
        crate::elevated::mark_resident(false);
    }
    crate::cursor::shutdown();
    crate::agentdesk::show_user();
    webhost::destroy();
    if hotkey_owned() {
        unregister_hotkey(msg);
    }
    release_mutexes();
    TRAY.with(|t| t.borrow_mut().take());
    if msg != 0 {
        // SAFETY: our own window on the UI thread.
        unsafe {
            let _ = KillTimer(msg as HWND, TIMER_POLL);
            let _ = windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(msg as HWND);
        }
    }
    // SAFETY: ends our own GetMessage loop.
    unsafe {
        PostQuitMessage(0);
    }
}

/// Wake the UI thread so it re-reads shared state (`stop` tool, quit).
pub fn notify_ui(sh: &Shared) {
    let hwnd = sh.hwnd.load(Ordering::SeqCst);
    if hwnd != 0 {
        webhost::post_app(hwnd);
    }
}

/// Ask the process to exit (MCP client disconnected, stdin EOF).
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

// ---- consent -------------------------------------------------------------

/// `true` while Ctrl+Alt+F10 is held by this process or a sibling
/// PixPilot (the emergency stop is the consent's non-negotiable stop).
fn hotkey_available() -> bool {
    hotkey_owned() || mutex_held(HOTKEY_MUTEX)
}

/// `true` while some PixPilot process holds the emergency stop. Unlike
/// [`hotkey_available`] it does not read the UI thread's ownership flag,
/// so the headless `mcp` worker can call it for `bypass_all`.
#[must_use]
pub fn emergency_stop_held() -> bool {
    mutex_held(HOTKEY_MUTEX)
}

fn hotkey_owned() -> bool {
    HOTKEY_OWNED.get()
}

/// Arm desktop control. Fails closed when the emergency stop is missing.
fn arm() -> Result<(), String> {
    let Some(sh) = shared() else {
        return Err(String::from("no shared state"));
    };
    if sh.headless {
        return Err(String::from(
            "PixPilot runs headless; it cannot grant input control",
        ));
    }
    if !hotkey_available() {
        return Err(String::from(
            "the emergency stop Ctrl+Alt+F10 is not registered; consent is refused",
        ));
    }
    let granted = sh
        .session
        .lock()
        .is_ok_and(|mut s| s.grant(&GrantScope::Desktop, None, Instant::now()));
    if granted {
        Ok(())
    } else {
        Err(String::from("could not write the consent state"))
    }
}

/// Revoke the session if one is active; refreshes the visible state.
fn revoke(sh: &Shared) -> bool {
    let changed = sh.session.lock().is_ok_and(|mut s| s.revoke());
    refresh_state(sh);
    changed
}

fn current_grant(sh: &Shared) -> Option<ActiveGrant> {
    sh.session
        .lock()
        .ok()
        .and_then(|s| s.authorized(Instant::now()))
}

// ---- message window + timers ---------------------------------------------

fn create_msg_window(mode: Mode) -> isize {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, HWND_MESSAGE, RegisterClassExW, WNDCLASSEXW,
    };
    let name = wide(msg_class(mode));
    // SAFETY: standard registration + message-only window on this
    // thread. HWND_MESSAGE keeps it out of EnumWindows entirely; every
    // cross-process signal uses request files, not window lookup.
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(msg_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&raw const wc);
        let title = wide("PixPilot");
        CreateWindowExW(
            0,
            name.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        ) as isize
    }
}

fn start_timers(msg: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::SetTimer;
    // SAFETY: timers on our own window.
    unsafe {
        let _ = SetTimer(msg as HWND, TIMER_POLL, 400, None);
    }
}

unsafe extern "system" fn msg_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_HOTKEY, WM_TIMER};
    // SAFETY: see module docs.
    unsafe {
        match msg {
            WM_HOTKEY => {
                if let Some(sh) = shared()
                    && revoke(&sh)
                {
                    eprintln!("PixPilot: input control stopped by Ctrl+Alt+F10");
                }
                post_state();
                0
            }
            WM_TIMER => {
                poll_tick();
                0
            }
            webhost::WM_APP_EVENT => {
                on_app();
                0
            }
            // Anything else, including tray_icon's internal messages.
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// The 400 ms heartbeat: quit flag, session file -> FX + tray, webview
/// state refresh, tray event channels.
fn poll_tick() {
    let Some(sh) = shared() else { return };
    if sh.quit.load(Ordering::SeqCst) || take_request(QUIT_REQUEST) {
        teardown(&sh, mode_of());
        return;
    }
    if take_request(UI_REQUEST) {
        open_settings();
    }
    refresh_state(&sh);
    tray_poll(&sh);
    post_state();
}

fn mode_of() -> Mode {
    // The resident owns the tray; `mcp` children do not.
    if TRAY.with(|t| t.borrow().is_some()) {
        Mode::Resident
    } else {
        Mode::Agent
    }
}

/// `WM_APP_EVENT` from a worker thread (MCP `stop`, client disconnect).
fn on_app() {
    let Some(sh) = shared() else { return };
    if sh.quit.load(Ordering::SeqCst) {
        teardown(&sh, mode_of());
        return;
    }
    post_state();
}

// ---- armed-state surfaces + agent cursor visibility ----------------------

/// Mirror the session file into the visible state: while armed the tray
/// icon carries the indicator (see [`tray_poll`]); when consent ends the
/// agent cursor hides and the user desktop comes back.
fn refresh_state(sh: &Shared) {
    if current_grant(sh).is_some() {
        return;
    }
    crate::cursor::hide();
    // Never leave the user stranded on the agent desktop.
    crate::agentdesk::show_user();
}

// ---- tray icon (resident only) -------------------------------------------

fn tray_build() {
    use tray_icon::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIconBuilder};
    let toggle = CheckMenuItem::new("Agent control", true, false, None);
    let open = MenuItem::new("Settings", true, None);
    let quit = MenuItem::new("Quit PixPilot", true, None);
    let menu = Menu::new();
    for item in [
        &toggle as &dyn tray_icon::menu::IsMenuItem,
        &PredefinedMenuItem::separator(),
        &open,
        &PredefinedMenuItem::separator(),
        &quit,
    ] {
        let _ = menu.append(item);
    }
    TRAY_ITEMS.with(|v| {
        *v.borrow_mut() = vec![toggle.id().clone(), open.id().clone(), quit.id().clone()];
    });
    let Ok(icon) = Icon::from_rgba(crate::fx::icon_rgba(32, false), 32, 32) else {
        eprintln!("PixPilot: cannot build the tray icon");
        return;
    };
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("PixPilot - agent control off")
        .with_icon(icon)
        .build();
    match tray {
        Ok(tray) => {
            TRAY_TOGGLE.with(|t| *t.borrow_mut() = Some(toggle));
            TRAY.with(|t| *t.borrow_mut() = Some(tray));
        }
        Err(e) => eprintln!("PixPilot: tray icon failed: {e}"),
    }
}

/// Drain tray-icon + menu events (they arrive on tray_icon's own pump)
/// and mirror the session file into the check item and the icon.
fn tray_poll(sh: &Shared) {
    use tray_icon::{MouseButton, TrayIconEvent};
    if TRAY.with(|t| t.borrow().is_none()) {
        return;
    }
    for event in TrayIconEvent::receiver().try_iter() {
        if let TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } = event
        {
            open_settings();
        }
    }
    for event in tray_icon::menu::MenuEvent::receiver().try_iter() {
        on_menu(sh, event.id());
    }
    let armed = current_grant(sh).is_some();
    TRAY_TOGGLE.with(|t| {
        if let Some(item) = t.borrow().as_ref() {
            item.set_checked(armed);
        }
    });
    if TRAY_ARMED.get() == Some(armed) {
        return;
    }
    TRAY_ARMED.set(Some(armed));
    TRAY.with(|t| {
        if let Some(tray) = t.borrow().as_ref() {
            let _ = tray.set_tooltip(Some(if armed {
                "PixPilot - agent control ON (Ctrl+Alt+F10 stops)"
            } else {
                "PixPilot - agent control off"
            }));
            if let Ok(icon) = tray_icon::Icon::from_rgba(crate::fx::icon_rgba(32, armed), 32, 32) {
                let _ = tray.set_icon(Some(icon));
            }
        }
    });
}

/// Menu clicks, resolved by the ids tray_icon generated at build time.
fn on_menu(sh: &Shared, id: &tray_icon::menu::MenuId) {
    let ids = TRAY_ITEMS.with(|v| v.borrow().clone());
    let [toggle, open, quit] = if ids.len() == 3 {
        [ids[0].clone(), ids[1].clone(), ids[2].clone()]
    } else {
        return;
    };
    if *id == toggle {
        if current_grant(sh).is_some() {
            let _ = revoke(sh);
        } else if let Err(e) = arm() {
            eprintln!("PixPilot: {e}");
        }
        post_state();
    } else if *id == open {
        open_settings();
    } else if *id == quit {
        request_quit(sh);
    }
}

// ---- control window (webview, on demand only) -----------------------------

/// The installed PixTray exe, when present (per-user Inno install).
fn pixtray_exe() -> Option<PathBuf> {
    let exe = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)?
        .join("Programs\\PixTray\\pixtray.exe");
    exe.is_file().then_some(exe)
}

/// Open the settings surface: PixTray's Extensions page when PixTray is
/// installed (PixPilot's own control window never opens then), or the
/// control window otherwise.
fn open_settings() {
    if let Some(exe) = pixtray_exe() {
        match std::process::Command::new(&exe)
            .args(["ui", "--page", "addons"])
            .spawn()
        {
            Ok(_) => return,
            Err(e) => eprintln!("PixPilot: cannot open PixTray settings: {e}"),
        }
    }
    open_window();
}

/// Open (or focus) the control window. Closing it never quits the app.
fn open_window() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindow, SetForegroundWindow};
    let hwnd = WINDOW.get();
    if hwnd != 0 {
        // SAFETY: hwnd is ours if it still lives.
        if unsafe { IsWindow(hwnd as HWND) } != 0 {
            // SAFETY: plain foreground request.
            unsafe {
                let _ = SetForegroundWindow(hwnd as HWND);
            }
            return;
        }
        WINDOW.set(0);
    }
    if !webhost::runtime_available() {
        eprintln!("PixPilot: WebView2 runtime not found; cannot show the control window");
        return;
    }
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
        on_app: Box::new(|| {}),
        on_hotkey: None,
        on_focus: None,
        on_close: Box::new(|| true),
        on_fail: Box::new(|| eprintln!("PixPilot: control window failed to start")),
    };
    match webhost::open(spec) {
        Ok(h) => WINDOW.set(h),
        Err(e) => eprintln!("PixPilot: {e}"),
    }
}

fn on_message(raw: &str) {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    match v["type"].as_str() {
        Some("state") => post_state(),
        Some("grant") => match arm() {
            Ok(()) => post_state(),
            Err(e) => post_error(&e),
        },
        Some("stop") => {
            if let Some(sh) = shared() {
                let _ = revoke(&sh);
            }
            post_state();
        }
        _ => {}
    }
}

/// `{type:'state',connected,active,hotkey,exe,desktop}`.
/// `active` mirrors `session.json`; `desktop` carries virtual-screen
/// bounds while armed.
fn post_state() {
    let Some(sh) = shared() else { return };
    let grant = current_grant(&sh);
    let desktop = grant
        .as_ref()
        .is_some_and(|g| g.scope.is_desktop())
        .then(crate::input::desktop_bounds);
    webhost::post(&json!({
        "type": "state",
        "connected": sh.is_connected(),
        "active": grant.is_some(),
        "scope": grant.as_ref().map(|_| "desktop"),
        "desktop": desktop,
        "hotkey": hotkey_available(),
        "exe": exe_path(),
    }));
    refresh_state(&sh);
}

fn post_error(message: &str) {
    webhost::post(&json!({"type": "error", "message": message}));
}

fn register_hotkey(hwnd: isize) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, VK_F10,
    };
    // SAFETY: `hwnd` is our live message window on the UI thread; the id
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_request_is_a_single_shape() {
        // The bridge only accepts `{type:'grant'}` (desktop, until stop).
        // Anything else is not a consent shape the UI sends.
        let v: Value = json!({"type": "grant"});
        assert_eq!(v["type"].as_str(), Some("grant"));
        let bad: Value = json!({"type": "grant", "scope": "window"});
        assert_eq!(bad["scope"].as_str(), Some("window")); // parsed but unused
    }
}
