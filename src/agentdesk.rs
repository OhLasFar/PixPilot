//! The agent desktop: a hidden Win32 desktop (`WinSta0\PixPilotAgent`)
//! in the user's own session where an agent can launch and drive apps
//! out of the user's way. The user keeps their desktop, their pointer
//! and their keyboard; they watch the agent through the viewer window
//! (`crate::viewer`) and can switch onto the agent desktop and back.
//!
//! How it works, all with documented APIs:
//!
//! * The desktop is opened (or created) once and shared by every agent;
//!   apps launched there keep running across agent reconnects.
//! * One executor thread per process is attached to it with
//!   `SetThreadDesktop`. Run on that thread, the existing window
//!   enumeration, `WindowFromPoint`, UI Automation and posted-message
//!   code transparently target the agent desktop: [`run`] is the only
//!   bridge the MCP layer needs.
//! * A hidden desktop is never the input desktop, so `SendInput` cannot
//!   reach it: every action there is delivered in the background (UIA
//!   patterns, then posted messages).
//! * Screenshots are composed from `PrintWindow(PW_RENDERFULLCONTENT)`
//!   of each visible window in z-order, which works for classic Win32,
//!   `WinUI` and Chromium windows alike while nothing is on screen.
//!
//! SAFETY (whole module): handles are ours and live until the process
//! exits; Win32 calls run on the thread named in each function's docs;
//! every buffer outlives the call that fills it.

#![allow(
    unsafe_code,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{Sender, channel, sync_channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ELEVATION_REQUIRED, HANDLE, HWND, LPARAM, RECT,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, RGBQUAD, SelectObject,
};
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::System::StationsAndDesktops::{
    CreateDesktopW, EnumDesktopWindows, HDESK, OpenDesktopW, SetThreadDesktop, SwitchDesktop,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, OpenProcess, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, STARTUPINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetClassNameW, GetSystemMetrics, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WS_EX_TRANSPARENT,
};

use crate::input;

/// The shared agent desktop's name inside `WinSta0`.
pub const DESKTOP_NAME: &str = "PixPilotAgent";
/// The user's normal desktop.
const USER_DESKTOP: &str = "Default";
/// `GENERIC_ALL` desktop access.
const DESKTOP_ALL: u32 = 0x1000_0000;
/// `PrintWindow` flag that asks DWM-composed content (DirectX, Chromium).
const PW_RENDERFULLCONTENT: u32 = 2;
/// Longest single executor job (an `elements` dump of a large window).
const JOB_BUDGET: Duration = Duration::from_secs(60);
/// Invisible helper windows some processes create (input indicators).
const SKIP_CLASSES: [&str; 2] = ["UAC_InputIndicatorOverlayWnd", "UAC Input Indicator"];

type Job = Box<dyn FnOnce() + Send>;

static DESK: AtomicIsize = AtomicIsize::new(0);
static EXECUTOR: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();
/// This process acts on the agent desktop (`use_desktop agent`).
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// The agent desktop is currently shown full screen.
static SHOWN: AtomicBool = AtomicBool::new(false);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Whether this agent currently works on the agent desktop.
#[must_use]
pub fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Pick the desktop this agent acts on. Opening the agent desktop
/// creates it on first use.
pub fn set_active(agent: bool) -> Result<(), String> {
    if agent {
        desk()?;
        executor()?;
    }
    ACTIVE.store(agent, Ordering::SeqCst);
    Ok(())
}

/// Open the shared agent desktop, creating it on first use.
fn desk() -> Result<HDESK, String> {
    let cached = DESK.load(Ordering::SeqCst);
    if cached != 0 {
        return Ok(cached as HDESK);
    }
    let name = wide(DESKTOP_NAME);
    // SAFETY: plain open/create of a named desktop in our window station.
    let h = unsafe {
        let h = OpenDesktopW(name.as_ptr(), 0, 0, DESKTOP_ALL);
        if h.is_null() {
            CreateDesktopW(
                name.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                DESKTOP_ALL,
                std::ptr::null(),
            )
        } else {
            h
        }
    };
    if h.is_null() {
        return Err(format!(
            "cannot open the agent desktop (error {})",
            std::io::Error::last_os_error()
        ));
    }
    // Another thread may have raced us: keep the first handle (the
    // extra one is a harmless reference that lives with the process).
    match DESK.compare_exchange(0, h as isize, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => Ok(h),
        Err(existing) => Ok(existing as HDESK),
    }
}

/// The executor thread attached to the agent desktop.
fn executor() -> Result<Sender<Job>, String> {
    if let Some(tx) = EXECUTOR.get() {
        return tx.lock().map(|t| t.clone()).map_err(|_| internal());
    }
    let desk = desk()? as isize;
    let (tx, rx) = channel::<Job>();
    let (ready_tx, ready_rx) = sync_channel::<Result<(), String>>(1);
    std::thread::Builder::new()
        .name("pixpilot-agent-desktop".into())
        .spawn(move || {
            // SAFETY: a fresh thread owns no window or hook yet, the only
            // precondition of SetThreadDesktop.
            let ok = unsafe { SetThreadDesktop(desk as HDESK) } != 0;
            let _ = ready_tx.send(if ok {
                Ok(())
            } else {
                Err(format!(
                    "cannot attach to the agent desktop ({})",
                    std::io::Error::last_os_error()
                ))
            });
            if ok {
                for job in rx {
                    job();
                }
            }
        })
        .map_err(|e| e.to_string())?;
    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| internal())??;
    let _ = EXECUTOR.set(Mutex::new(tx));
    EXECUTOR
        .get()
        .ok_or_else(internal)?
        .lock()
        .map(|t| t.clone())
        .map_err(|_| internal())
}

fn internal() -> String {
    String::from("agent desktop executor unavailable")
}

/// Run `f` on the thread attached to the agent desktop and return its
/// result. Every window, UIA and message call inside `f` sees the
/// agent desktop.
pub fn run<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let tx = executor()?;
    let (done_tx, done_rx) = sync_channel::<T>(1);
    tx.send(Box::new(move || {
        let _ = done_tx.send(f());
    }))
    .map_err(|_| internal())?;
    done_rx
        .recv_timeout(JOB_BUDGET)
        .map_err(|_| String::from("the agent desktop did not answer in time"))
}

// ---- launching -------------------------------------------------------------

/// Resolve `app` to an executable path: an existing path, a name on
/// `PATH`, or a registered "App Paths" name such as `msedge`.
fn resolve_app(app: &str) -> Result<String, String> {
    let path = std::path::Path::new(app);
    if path.is_absolute() {
        return if path.is_file() {
            Ok(app.to_string())
        } else {
            Err(format!("`{app}` does not exist"))
        };
    }
    let exe = if path.extension().is_some() {
        app.to_string()
    } else {
        format!("{app}.exe")
    };
    if let Some(found) = std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join(&exe))
            .find(|c| c.is_file())
    }) {
        return Ok(found.to_string_lossy().into_owned());
    }
    app_paths(&exe)
        .ok_or_else(|| format!("`{app}` was not found on PATH or in the registered App Paths"))
}

/// `HKCU`/`HKLM` `...\App Paths\<exe>` default value.
fn app_paths(exe: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
    };
    let key = wide(&format!(
        "Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{exe}"
    ));
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let mut buf = [0u16; 1024];
        let mut size = (buf.len() * 2) as u32;
        // SAFETY: `buf`/`size` describe a writable buffer of `size` bytes.
        let rc = unsafe {
            RegGetValueW(
                root,
                key.as_ptr(),
                std::ptr::null(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &raw mut size,
            )
        };
        if rc == 0 {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let s = String::from_utf16_lossy(&buf[..len]);
            let s = s.trim_matches('"').to_string();
            if std::path::Path::new(&s).is_file() {
                return Some(s);
            }
        }
    }
    None
}

/// Quote one command-line argument the way `CommandLineToArgvW` reads it.
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(slashes * 2 + 1));
                out.push('"');
                slashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(slashes));
                out.push(c);
                slashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(slashes * 2));
    out.push('"');
    out
}

/// What `launch_app` reports back.
pub enum LaunchOutcome {
    /// An existing window already running the resolved executable was
    /// focused; no new process was started.
    Reused {
        /// Resolved executable path.
        exe: String,
        /// The reused window, re-snapshotted after the focus attempt.
        window: input::Window,
        /// Every eligible window on the target desktop afterwards.
        windows: Vec<input::Window>,
        /// Why the foreground request did not take, when it did not.
        note: Option<String>,
    },
    /// A new process was spawned on the target desktop.
    Started {
        /// The spawned process id.
        pid: u32,
        /// Resolved executable path.
        exe: String,
        /// A new window appeared on the target desktop in time.
        appeared: bool,
        /// Every eligible window on the target desktop afterwards.
        windows: Vec<input::Window>,
    },
}

/// Launch `app` on the active desktop: the agent desktop while
/// `use_desktop agent` is set, the user's own desktop otherwise.
///
/// With `reuse` (the tool's default) an eligible window already owned
/// by the resolved executable is focused and returned instead of a new
/// process being spawned. The check enumerates the same desktop the
/// launch would target, so an empty agent desktop always falls through
/// to a real spawn; `reuse: false` always spawns.
pub fn launch_or_focus(app: &str, args: &[String], reuse: bool) -> Result<LaunchOutcome, String> {
    let agent = active();
    if agent {
        desk()?;
        executor()?;
    }
    let exe = resolve_app(app)?;
    if let Some(w) = reuse_candidate(reuse, &exe, &desk_windows(agent)) {
        let id = w.id.clone();
        let focus = focus_on(agent, &id);
        let windows = desk_windows(agent);
        if let Some(found) = windows.iter().find(|w| w.id == id) {
            let window = found.clone();
            return Ok(LaunchOutcome::Reused {
                exe,
                window,
                windows,
                note: focus.err(),
            });
        }
        // The matched window vanished between match and focus: fall
        // through to a real launch.
    }
    // Second-chance reuse: the eligible list skips windows that are
    // hidden, minimized to tray or elevated (issue #34), yet focusing
    // them is all "reuse" needs - so scan every top-level window of the
    // target desktop for a running copy of the resolved executable.
    if reuse {
        let hit = exe_name(&exe).and_then(|name| {
            pick_reuse(&running_windows(agent), &name, exe_stem(&exe).as_deref()).map(|w| w.hwnd)
        });
        if let Some(hwnd) = hit {
            let mut note = focus_hwnd_on(agent, hwnd).err();
            if crate::integrity::check_window(hwnd as HWND).is_err() {
                const ELEVATED: &str = "the app is elevated: input to it answers ELEVATED_TARGET";
                note = Some(match note {
                    Some(n) => format!("{n}; {ELEVATED}"),
                    None => String::from(ELEVATED),
                });
            }
            let window = if agent {
                run(move || input::describe_any(hwnd)).unwrap_or_default()
            } else {
                input::describe_any(hwnd)
            };
            if let Some(window) = window {
                return Ok(LaunchOutcome::Reused {
                    exe,
                    window,
                    windows: desk_windows(agent),
                    note,
                });
            }
        }
    }
    spawn_and_wait(agent, &exe, args)
}

/// The reuse decision, pure and desktop-free for tests: only with
/// `reuse` on, and only when a top-level window already runs the
/// resolved executable - the topmost such window wins.
fn reuse_candidate<'a>(
    reuse: bool,
    exe: &str,
    windows: &'a [input::Window],
) -> Option<&'a input::Window> {
    if !reuse {
        return None;
    }
    windows.iter().find(|w| same_app(exe, &w.app))
}

/// The reuse heuristic: a window counts as the same app when its
/// process image has the same executable file name as the resolved
/// launch target, compared case-insensitively. File names are the
/// stable key: the resolved path and the running image path can differ
/// in form (8.3 segments, casing).
fn same_app(exe: &str, window_app: &str) -> bool {
    match (exe_name(exe), exe_name(window_app)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The lower-cased file name of an executable path.
fn exe_name(path: &str) -> Option<String> {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
}

/// A top-level window of the desktop as `launch_app` reuse sees it:
/// handle (`usize` so the list can cross [`run`]), exe file name and
/// the visibility/title facts the pick heuristic scores.
struct RunningWindow {
    hwnd: usize,
    exe: String,
    title: String,
    visible: bool,
}

/// Every top-level window of the target desktop as [`RunningWindow`],
/// topmost first. Unlike [`desk_windows`] there is no eligibility
/// filter: `launch_app` reuse must also see windows that are hidden,
/// minimized to tray or owned by an elevated process (issue #34).
fn running_windows(agent: bool) -> Vec<RunningWindow> {
    fn collect() -> Vec<RunningWindow> {
        let mut out: Vec<RunningWindow> = Vec::new();
        // SAFETY: `out` is the enum payload and stays valid for the
        // whole synchronous EnumWindows call.
        unsafe {
            EnumWindows(Some(enum_running_windows), &raw mut out as LPARAM);
        }
        out
    }
    if agent {
        run(collect).unwrap_or_default()
    } else {
        collect()
    }
}

/// `EnumWindows` callback for [`running_windows`]: appends a
/// [`RunningWindow`] for every window whose process image is readable.
unsafe extern "system" fn enum_running_windows(hwnd: HWND, payload: LPARAM) -> i32 {
    // SAFETY: `payload` is a *mut Vec alive for the whole enumeration;
    // the panic guard keeps a panic from crossing the extern boundary.
    unsafe {
        let out = &mut *(payload as *mut Vec<RunningWindow>);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(exe) = running_exe_name(hwnd) {
                out.push(RunningWindow {
                    hwnd: hwnd as usize,
                    exe,
                    title: input::window_text(hwnd),
                    visible: IsWindowVisible(hwnd) != 0,
                });
            }
        }));
    }
    1
}

/// Pick the best reuse target among the windows of `name`'s process:
/// a visible, titled window first, then one titled like the app (an
/// app minimized to tray keeps only hidden windows), then any. Helper
/// windows (Qt's "DDE Server Window", IME helpers) lose to both and are
/// only used when nothing better exists - a process can own a dozen of
/// them (issue #34).
fn pick_reuse<'a>(
    hits: &'a [RunningWindow],
    name: &str,
    stem: Option<&str>,
) -> Option<&'a RunningWindow> {
    let mut best: Option<&RunningWindow> = None;
    let mut best_score = 0u8;
    for w in hits.iter().filter(|w| w.exe == name) {
        let titled = !w.title.trim().is_empty();
        let names_app = stem.is_some_and(|s| !s.is_empty() && w.title.to_lowercase().contains(s));
        let score = u8::from(w.visible) * 4 + u8::from(titled) * 2 + u8::from(names_app);
        if score > best_score {
            best = Some(w);
            best_score = score;
        }
    }
    best
}

/// The lower-cased stem of an executable path ("fancontrol"), used to
/// recognize a window whose title names the app.
fn exe_stem(path: &str) -> Option<String> {
    std::path::Path::new(path)
        .file_stem()
        .map(|n| n.to_string_lossy().to_lowercase())
}

/// The lower-cased exe file name of `hwnd`'s process, readable even for
/// elevated processes through `PROCESS_QUERY_LIMITED_INFORMATION`.
fn running_exe_name(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out pointer we own.
    unsafe {
        GetWindowThreadProcessId(hwnd, &raw mut pid);
    }
    if pid == 0 {
        return None;
    }
    // SAFETY: `handle` is closed on every path; `buf`/`len` describe a
    // writable buffer owned by this call.
    unsafe {
        let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &raw mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        exe_name(&String::from_utf16_lossy(
            &buf[..(len as usize).min(buf.len())],
        ))
    }
}

/// Best-effort foreground activation of a raw `HWND` on the target
/// desktop: runs inside the executor so the agent desktop's own
/// foreground moves.
fn focus_hwnd_on(agent: bool, hwnd: usize) -> Result<(), String> {
    if agent {
        run(move || input::focus_hwnd(hwnd)).unwrap_or_else(Err)
    } else {
        input::focus_hwnd(hwnd)
    }
}

/// Eligible top-level windows of the target desktop. An enumeration
/// failure degrades to "no windows" and never blocks a launch.
fn desk_windows(agent: bool) -> Vec<input::Window> {
    if agent {
        run(input::windows).unwrap_or_default()
    } else {
        input::windows()
    }
}

/// Best-effort foreground activation of `id` on the target desktop:
/// `focus` runs inside the executor so the agent desktop's own
/// foreground moves.
fn focus_on(agent: bool, id: &str) -> Result<(), String> {
    if agent {
        let id = id.to_string();
        run(move || input::focus(&id)).unwrap_or_else(Err)
    } else {
        input::focus(id)
    }
}

/// Spawn `exe` on the target desktop, wait (bounded) for the app's
/// first window and list the desktop's eligible windows afterwards.
fn spawn_and_wait(agent: bool, exe: &str, args: &[String]) -> Result<LaunchOutcome, String> {
    // Snapshots before spawning so even a fast first window is noticed.
    let running_before = if agent { window_pids() } else { Vec::new() };
    let known_ids: Vec<String> = if agent {
        Vec::new()
    } else {
        input::windows().into_iter().map(|w| w.id).collect()
    };
    let pid = spawn(exe, args, agent)?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut appeared = false;
    while Instant::now() < deadline {
        let new_window = if agent {
            let now = window_pids();
            now.contains(&pid) || now.iter().any(|p| !running_before.contains(p))
        } else {
            input::windows().iter().any(|w| !known_ids.contains(&w.id))
        };
        if new_window {
            appeared = true;
            // Let the window finish rendering before reporting.
            std::thread::sleep(Duration::from_millis(400));
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(LaunchOutcome::Started {
        pid,
        exe: exe.to_string(),
        appeared,
        windows: desk_windows(agent),
    })
}

/// Spawn `exe` with `args` on the chosen desktop; returns the process
/// id. The agent desktop is named in `STARTUPINFOW::lpDesktop`; on the
/// user's desktop it stays null so the child inherits this process's
/// own desktop.
fn spawn(exe: &str, args: &[String], agent: bool) -> Result<u32, String> {
    let mut cmdline = quote(exe);
    for a in args {
        cmdline.push(' ');
        cmdline.push_str(&quote(a));
    }
    let mut cmd: Vec<u16> = cmdline.encode_utf16().chain(Some(0)).collect();
    let exe_w = wide(exe);
    let mut desktop = agent.then(|| wide(&format!("WinSta0\\{DESKTOP_NAME}")));
    let dir = std::path::Path::new(exe)
        .parent()
        .map(|p| wide(&p.to_string_lossy()));
    // SAFETY: zeroed POD structs; every pointer outlives the call.
    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop
            .as_mut()
            .map_or(std::ptr::null_mut(), Vec::as_mut_ptr);
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessW(
            exe_w.as_ptr(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            0,
            std::ptr::null(),
            dir.as_ref().map_or(std::ptr::null(), Vec::as_ptr),
            &raw const si,
            &raw mut pi,
        );
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED as i32) {
                return Err(format!(
                    "`{exe}` requires elevation: approve the UAC prompt by hand \
                     or start it as administrator - if it is already running \
                     elevated, `launch_app` reuse focuses its window"
                ));
            }
            return Err(format!("could not start `{exe}`: {err}"));
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        Ok(pi.dwProcessId)
    }
}

// ---- capture ----------------------------------------------------------------

/// Visible top-level windows of the agent desktop, topmost first, with
/// their screen rectangles and process ids. Any thread may call it.
fn visible_windows() -> Vec<(HWND, RECT, u32)> {
    unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> i32 {
        // SAFETY: `lp` is the &mut Vec passed below, alive for the call.
        unsafe {
            let out = &mut *(lp as *mut Vec<(HWND, RECT, u32)>);
            if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
                return 1;
            }
            if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT != 0 {
                return 1;
            }
            let mut class = [0u16; 64];
            let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
            let class = String::from_utf16_lossy(&class[..n.max(0) as usize]);
            if SKIP_CLASSES.contains(&class.as_str()) {
                return 1;
            }
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &raw mut r) == 0 || r.right - r.left < 4 || r.bottom - r.top < 4
            {
                return 1;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &raw mut pid);
            out.push((hwnd, r, pid));
            1
        }
    }
    let mut out: Vec<(HWND, RECT, u32)> = Vec::new();
    let Ok(desk) = desk() else {
        return out;
    };
    // SAFETY: the callback only runs during this call.
    unsafe {
        EnumDesktopWindows(desk, Some(collect), (&raw mut out) as LPARAM);
    }
    out
}

/// Process ids that own a visible window on the agent desktop.
#[must_use]
pub fn window_pids() -> Vec<u32> {
    let mut pids: Vec<u32> = visible_windows().into_iter().map(|w| w.2).collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// The virtual screen rectangle `(x, y, w, h)`.
#[must_use]
pub fn screen_rect() -> (i32, i32, i32, i32) {
    // SAFETY: pure metrics queries.
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    }
}

/// One composed frame of the agent desktop: top-down BGRA over the
/// virtual screen, plus its origin.
pub struct Frame {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Compose the agent desktop from every visible window (any thread:
/// `PrintWindow` crosses desktops). Background is the brand's dark ink
/// so empty space reads as "agent desktop".
pub fn capture() -> Result<Frame, String> {
    desk()?;
    let (sx, sy, sw, sh) = screen_rect();
    let (w, h) = (sw as usize, sh as usize);
    let mut canvas = vec![0u8; w * h * 4];
    for px in canvas.as_chunks_mut::<4>().0 {
        *px = [24, 10, 18, 255];
    }
    // Bottom-most first so upper windows paint over lower ones.
    for (hwnd, r, _) in visible_windows().into_iter().rev() {
        let (ww, wh) = (r.right - r.left, r.bottom - r.top);
        let Some(pixels) = print_window(hwnd, ww, wh) else {
            continue;
        };
        for row in 0..wh {
            let dy = r.top + row - sy;
            if dy < 0 || dy >= sh {
                continue;
            }
            let x0 = (r.left - sx).max(0);
            let x1 = (r.right - sx).min(sw);
            if x1 <= x0 {
                continue;
            }
            let src = ((row * ww + (x0 - (r.left - sx))) * 4) as usize;
            let dst = ((dy * sw + x0) * 4) as usize;
            let len = ((x1 - x0) * 4) as usize;
            canvas[dst..dst + len].copy_from_slice(&pixels[src..src + len]);
        }
    }
    for px in canvas.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    Ok(Frame {
        x: sx,
        y: sy,
        width: sw as u32,
        height: sh as u32,
        bgra: canvas,
    })
}

/// `PrintWindow` one window into a fresh top-down BGRA buffer.
fn print_window(hwnd: HWND, w: i32, h: i32) -> Option<Vec<u8>> {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        }],
    };
    // SAFETY: our own DC/DIB, released on every path; `bits` holds w*h*4.
    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        if dc.is_null() {
            return None;
        }
        let mut bits = std::ptr::null_mut();
        let dib = CreateDIBSection(
            dc,
            &raw const bmi,
            DIB_RGB_COLORS,
            &raw mut bits,
            std::ptr::null_mut(),
            0,
        );
        if dib.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, dib);
        let ok = PrintWindow(hwnd, dc, PW_RENDERFULLCONTENT) != 0;
        let out = ok
            .then(|| std::slice::from_raw_parts(bits.cast::<u8>(), (w * h * 4) as usize).to_vec());
        SelectObject(dc, old);
        DeleteObject(dib);
        DeleteDC(dc);
        out
    }
}

/// The agent desktop as one PNG (what the agent's `screenshot` returns
/// while it works there).
pub fn screenshot_png() -> Result<Vec<u8>, String> {
    let frame = capture()?;
    let mut rgba = frame.bgra;
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let mut png = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png, frame.width, frame.height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&rgba).map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
    }
    Ok(png)
}

// ---- switching -------------------------------------------------------------

/// Whether the agent desktop is on screen right now.
#[must_use]
pub fn shown() -> bool {
    SHOWN.load(Ordering::SeqCst)
}

/// Put the agent desktop on screen. A "Back to my desktop" bar on it
/// (and [`show_user`]) brings the user back.
pub fn show_agent() -> Result<(), String> {
    let desk = desk()?;
    crate::returnbar::spawn(desk as isize)?;
    // SAFETY: switching to our own desktop handle.
    if unsafe { SwitchDesktop(desk) } == 0 {
        return Err(format!(
            "cannot switch to the agent desktop: {}",
            std::io::Error::last_os_error()
        ));
    }
    SHOWN.store(true, Ordering::SeqCst);
    Ok(())
}

/// Bring the user's own desktop back on screen (idempotent).
pub fn show_user() {
    if !SHOWN.swap(false, Ordering::SeqCst) {
        return;
    }
    let name = wide(USER_DESKTOP);
    // SAFETY: open + switch + close of the user's default desktop.
    unsafe {
        let h = OpenDesktopW(name.as_ptr(), 0, 0, DESKTOP_ALL);
        if !h.is_null() {
            SwitchDesktop(h);
            windows_sys::Win32::System::StationsAndDesktops::CloseDesktop(h);
        }
    }
    crate::returnbar::close();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_for_argv() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote("two words"), "\"two words\"");
        assert_eq!(quote(""), "\"\"");
        assert_eq!(quote("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(quote("C:\\dir with space\\"), "\"C:\\dir with space\\\\\"");
    }

    #[test]
    fn missing_absolute_apps_are_refused() {
        assert!(resolve_app("C:\\definitely\\missing\\app.exe").is_err());
    }

    #[test]
    fn system_apps_resolve_from_path() {
        let found = resolve_app("cmd").expect("cmd.exe on PATH");
        assert!(found.to_lowercase().ends_with("cmd.exe"));
    }

    #[test]
    fn same_app_compares_executable_file_names() {
        assert!(same_app("C:\\a\\App.exe", "D:\\b\\app.EXE"));
        assert!(!same_app("C:\\a\\app.exe", "C:\\a\\other.exe"));
        assert!(!same_app("C:\\a\\app.exe", "app"));
        assert!(!same_app("", "C:\\a\\app.exe"));
    }

    #[test]
    fn reuse_candidate_matches_same_executable_only_when_enabled() {
        let w = |id: &str, app: &str| input::Window {
            id: id.to_string(),
            title: String::from("t"),
            app: app.to_string(),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            focused: false,
        };
        let windows = [
            w(
                "a",
                "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
            ),
            w("b", "C:\\Windows\\System32\\notepad.exe"),
        ];
        // The heuristic keys on the executable file name, compared
        // case-insensitively, so a resolved path in any form still
        // matches the running image.
        let hit = reuse_candidate(
            true,
            "c:\\progra~1\\google\\chrome\\application\\CHROME.EXE",
            &windows,
        );
        assert_eq!(hit.map(|w| w.id.as_str()), Some("a"));
        assert!(reuse_candidate(true, "C:\\Windows\\System32\\notepad.exe", &windows).is_some());
        // No matching window, `reuse: false`, or a target without a
        // file name all fall back to a fresh launch.
        assert!(reuse_candidate(true, "C:\\Windows\\System32\\mspaint.exe", &windows).is_none());
        assert!(reuse_candidate(false, "C:\\Windows\\System32\\notepad.exe", &windows).is_none());
        assert!(reuse_candidate(true, "", &windows).is_none());
    }

    #[test]
    fn pick_reuse_prefers_visible_then_app_titled_windows() {
        let w = |hwnd: usize, exe: &str, title: &str, visible: bool| RunningWindow {
            hwnd,
            exe: exe.to_string(),
            title: title.to_string(),
            visible,
        };
        // FanControl's real case: a hidden DDE helper first in z-order
        // then the hidden titled window - the titled app window wins.
        let hits = [
            w(1, "other.exe", "Elsewhere", true),
            w(2, "fancontrol.exe", "DDE Server Window", false),
            w(3, "fancontrol.exe", "FanControl", false),
            w(4, "fancontrol.exe", "", false),
        ];
        let pick = pick_reuse(&hits, "fancontrol.exe", Some("fancontrol"));
        assert_eq!(pick.map(|w| w.hwnd), Some(3));
        // A visible window beats a hidden one even without a title match.
        let hits2 = [w(2, "app.exe", "App", false), w(5, "app.exe", "", true)];
        assert_eq!(
            pick_reuse(&hits2, "app.exe", Some("app")).map(|w| w.hwnd),
            Some(5)
        );
        // Anonymous windows never qualify; neither do other exes.
        assert!(pick_reuse(&[w(6, "app.exe", "", false)], "app.exe", Some("app")).is_none());
        assert!(pick_reuse(&hits, "chrome.exe", Some("chrome")).is_none());
    }
}
