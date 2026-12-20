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
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, RGBQUAD, SelectObject,
};
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::System::StationsAndDesktops::{
    CreateDesktopW, EnumDesktopWindows, HDESK, OpenDesktopW, SetThreadDesktop, SwitchDesktop,
};
use windows_sys::Win32::System::Threading::{CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetClassNameW, GetSystemMetrics, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WS_EX_TRANSPARENT,
};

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

/// Launch `app` with `args` on the agent desktop; returns the process id
/// and the resolved executable.
pub fn launch(app: &str, args: &[String]) -> Result<(u32, String), String> {
    desk()?;
    let exe = resolve_app(app)?;
    let mut cmdline = quote(&exe);
    for a in args {
        cmdline.push(' ');
        cmdline.push_str(&quote(a));
    }
    let mut cmd: Vec<u16> = cmdline.encode_utf16().chain(Some(0)).collect();
    let exe_w = wide(&exe);
    let mut desktop = wide(&format!("WinSta0\\{DESKTOP_NAME}"));
    let dir = std::path::Path::new(&exe)
        .parent()
        .map(|p| wide(&p.to_string_lossy()));
    // SAFETY: zeroed POD structs; every pointer outlives the call.
    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();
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
            return Err(format!(
                "could not start `{exe}`: {}",
                std::io::Error::last_os_error()
            ));
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        Ok((pi.dwProcessId, exe))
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
}
