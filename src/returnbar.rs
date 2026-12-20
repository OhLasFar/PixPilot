//! The "Back to my desktop" bar shown on the agent desktop while the
//! user looks at it full screen. The agent desktop has no taskbar and no
//! shell, so this bar (click, or Ctrl+Alt+Home) is the user's way home;
//! revoking consent and the process exit also switch back.
//!
//! The bar lives on its own thread attached to the agent desktop (a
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

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject,
    DrawTextW, EndPaint, FW_SEMIBOLD, FillRect, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows_sys::Win32::System::StationsAndDesktops::{HDESK, SetThreadDesktop};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, RegisterHotKey, VK_HOME,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetSystemMetrics, IDC_HAND, LoadCursorW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    SM_CXSCREEN, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_HOTKEY, WM_LBUTTONUP, WM_PAINT,
    WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};

const CLASS: &str = "PixPilotReturnBar";
const TEXT: &str =
    "Agent desktop  \u{b7}  Click here or press Ctrl+Alt+Home to return to your desktop";
const HOTKEY_ID: i32 = 0x5050;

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
        let (w, h) = (620.min(screen_w), 40);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            (screen_w - w) / 2,
            0,
            w,
            h,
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

unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: see module docs.
    unsafe {
        match msg {
            WM_LBUTTONUP | WM_HOTKEY => {
                crate::agentdesk::show_user();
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
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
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
        let face: Vec<u16> = "Segoe UI".encode_utf16().chain(Some(0)).collect();
        let font = CreateFontW(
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
        );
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
        EndPaint(hwnd, &raw const ps);
    }
}
