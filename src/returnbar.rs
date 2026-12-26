//! The "Back to my desktop" pill shown on the agent desktop while the
//! user looks at it full screen. The agent desktop has no taskbar and no
//! shell, so this pill (click, or Ctrl+Alt+Home) is the user's way home;
//! revoking consent and the process exit also switch back.
//!
//! The pill sits centered a few pixels above the bottom edge of the
//! screen. When the mouse moves over it, it shrinks into a thin sliver
//! on the same bottom edge so it stops covering (and swallowing clicks
//! for) whatever window is under it; once the cursor leaves the pill
//! footprint it grows back. Shrinking can strand the cursor off the
//! window without a real leave event, so while shrunk a small timer
//! polls the cursor position instead of trusting `WM_MOUSELEAVE` alone.
//! This keeps the two states stable: collapse only happens while the
//! cursor is inside the pill rect, expand only while it is outside.
//!
//! The pill lives on its own thread attached to the agent desktop (a
//! window belongs to its thread's desktop).
//!
//! SAFETY (whole module): every Win32 call runs on the bar thread that
//! owns the window, except `close`, which only posts a message.

#![allow(
    unsafe_code,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

use std::sync::atomic::{AtomicIsize, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject,
    DrawTextW, EndPaint, FW_SEMIBOLD, FillRect, GetDC, GetTextExtentPoint32W, HFONT, PAINTSTRUCT,
    PtInRect, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::StationsAndDesktops::{HDESK, SetThreadDesktop};
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, RegisterHotKey, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_HOME,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowRect, IDC_HAND, KillTimer, LoadCursorW, MSG,
    PostMessageW, PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE,
    SWP_NOZORDER, SetTimer, SetWindowPos, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_HOTKEY,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_TIMER, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP, WS_VISIBLE,
};

const CLASS: &str = "PixPilotReturnBar";
const TEXT: &str = "Agent desktop  \u{b7}  Ctrl+Alt+Home to return";
const HOTKEY_ID: i32 = 0x5050;
/// Full height of the pill.
const PILL_H: i32 = 28;
/// Height of the sliver the pill shrinks to while hovered.
const SLIVER_H: i32 = 4;
/// Gap between the bottom edge of the pill and the bottom of the screen.
const EDGE_GAP: i32 = 8;
/// Horizontal padding on each side of the label.
const PAD_X: i32 = 18;
/// Pill width when the label cannot be measured.
const FALLBACK_W: i32 = 320;
/// Settle timer polling the cursor while shrunk (see `settle`).
const TIMER_ID: usize = 1;
const TIMER_MS: u32 = 120;

static BAR: AtomicIsize = AtomicIsize::new(0);

/// Show the bar on `desk` (idempotent while one is up).
pub fn spawn(desk: isize) -> Result<(), String> {
    if BAR.load(Ordering::SeqCst) != 0 {
        return Ok(());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    std::thread::Builder::new()
        .name("pixpilot-return-bar".into())
        .spawn(move || run(desk, &tx))
        .map_err(|e| e.to_string())?;
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| String::from("the return bar did not start"))?
}

/// Close the bar (from any thread).
pub fn close() {
    let hwnd = BAR.swap(0, Ordering::SeqCst);
    if hwnd != 0 {
        // SAFETY: posting to a window handle is safe even if it died.
        unsafe {
            PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
        }
    }
}

fn run(desk: isize, ready: &std::sync::mpsc::SyncSender<Result<(), String>>) {
    let class: Vec<u16> = CLASS.encode_utf16().chain(Some(0)).collect();
    // SAFETY: see module docs.
    unsafe {
        if SetThreadDesktop(desk as HDESK) == 0 {
            let _ = ready.send(Err(String::from("cannot attach the return bar")));
            return;
        }
        let hinst = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(proc_),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_HAND),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&raw const wc);
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let w = pill_width().min(screen_w);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            (screen_w - w) / 2,
            screen_h - EDGE_GAP - PILL_H,
            w,
            PILL_H,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            let _ = ready.send(Err(String::from("cannot create the return bar")));
            return;
        }
        RegisterHotKey(hwnd, HOTKEY_ID, MOD_CONTROL | MOD_ALT, u32::from(VK_HOME));
        BAR.store(hwnd as isize, Ordering::SeqCst);
        let _ = ready.send(Ok(()));
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }
}

/// Width of the pill: the label measured on its real font, plus padding.
fn pill_width() -> i32 {
    // SAFETY: the screen DC is borrowed and released, our own font deleted.
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        if dc.is_null() {
            return FALLBACK_W;
        }
        let font = make_font();
        let old = SelectObject(dc, font);
        let text: Vec<u16> = TEXT.encode_utf16().collect();
        let mut size = SIZE::default();
        let mut w = FALLBACK_W;
        if GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &raw mut size) != 0 {
            w = size.cx + 2 * PAD_X;
        }
        SelectObject(dc, old);
        DeleteObject(font);
        ReleaseDC(std::ptr::null_mut(), dc);
        w
    }
}

/// The label font; the caller selects then deletes it with `DeleteObject`.
fn make_font() -> HFONT {
    let face: Vec<u16> = "Segoe UI".encode_utf16().chain(Some(0)).collect();
    // SAFETY: plain GDI object creation, checked by the caller.
    unsafe {
        CreateFontW(
            -15,
            0,
            0,
            0,
            FW_SEMIBOLD as i32,
            0,
            0,
            0,
            0,
            0,
            0,
            5,
            0,
            face.as_ptr(),
        )
    }
}

unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: see module docs.
    unsafe {
        match msg {
            WM_LBUTTONUP | WM_HOTKEY => {
                crate::agentdesk::show_user();
                0
            }
            WM_MOUSEMOVE => {
                // Arm the leave notification, then duck out of the way.
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&raw mut tme);
                if !collapsed(hwnd) {
                    collapse(hwnd);
                }
                0
            }
            WM_MOUSELEAVE | WM_TIMER => {
                settle(hwnd);
                0
            }
            WM_PAINT => {
                paint(hwnd);
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                KillTimer(hwnd, TIMER_ID);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Whether the window is currently shrunk to the sliver.
fn collapsed(hwnd: HWND) -> bool {
    let mut rc = RECT::default();
    // SAFETY: querying our own window on its own thread.
    unsafe {
        GetClientRect(hwnd, &raw mut rc);
    }
    rc.bottom - rc.top <= SLIVER_H
}

/// Shrink to the sliver (same width, same bottom edge) and start polling.
fn collapse(hwnd: HWND) {
    let mut rc = RECT::default();
    // SAFETY: resizing our own window on its own thread.
    unsafe {
        GetWindowRect(hwnd, &raw mut rc);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            rc.left,
            rc.bottom - SLIVER_H,
            rc.right - rc.left,
            SLIVER_H,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        SetTimer(hwnd, TIMER_ID, TIMER_MS, None);
    }
}

/// Grow the pill back once the cursor has left the pill footprint.
/// Shrinking can strand the cursor off the window with no real leave,
/// so this runs on the settle timer as well as on `WM_MOUSELEAVE`.
fn settle(hwnd: HWND) {
    if !collapsed(hwnd) || inside_pill(hwnd) {
        return;
    }
    // SAFETY: resizing our own window on its own thread.
    unsafe {
        KillTimer(hwnd, TIMER_ID);
        let mut rc = RECT::default();
        GetWindowRect(hwnd, &raw mut rc);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            rc.left,
            rc.bottom - PILL_H,
            rc.right - rc.left,
            PILL_H,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Whether the cursor is inside the full pill rect; while shrunk that
/// is the sliver band extended back up to `PILL_H` (the sliver keeps
/// the pill's bottom edge, so it always sits inside the footprint).
fn inside_pill(hwnd: HWND) -> bool {
    let mut pt = POINT::default();
    let mut rc = RECT::default();
    // SAFETY: querying our own window and the global cursor position.
    unsafe {
        GetCursorPos(&raw mut pt);
        GetWindowRect(hwnd, &raw mut rc);
        if rc.bottom - rc.top <= SLIVER_H {
            rc.top = rc.bottom - PILL_H;
        }
        PtInRect(&raw const rc, pt) != 0
    }
}

unsafe fn paint(hwnd: HWND) {
    // SAFETY: standard WM_PAINT sequence on our own window.
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let dc = BeginPaint(hwnd, &raw mut ps);
        let mut rc = RECT::default();
        GetClientRect(hwnd, &raw mut rc);
        // Electric pink (0x00BBGGRR).
        let brush = CreateSolidBrush(0x0095_2DFF);
        FillRect(dc, &raw const rc, brush);
        DeleteObject(brush);
        // The sliver is just a pink line; the label only fits at full height.
        if rc.bottom - rc.top > SLIVER_H {
            let font = make_font();
            let old = SelectObject(dc, font);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, 0x00FF_FFFF);
            let mut text: Vec<u16> = TEXT.encode_utf16().collect();
            DrawTextW(
                dc,
                text.as_mut_ptr(),
                text.len() as i32,
                &raw mut rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(dc, old);
            DeleteObject(font);
        }
        EndPaint(hwnd, &raw const ps);
    }
}
