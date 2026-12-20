//! The agent desktop viewer: a normal window on the user's desktop that
//! shows the hidden agent desktop live (about 4 frames a second), with
//! the agent's own cursor and name tag drawn in. "Show full screen"
//! switches the screen to the agent desktop; the bar there brings the
//! user back. Closing the viewer never stops the agent.
//!
//! SAFETY (whole module): every Win32 call runs on the viewer thread
//! that owns the window and its GDI objects; buffers outlive the calls.

#![allow(
    unsafe_code,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    // Pixel math: short coordinate names read best.
    clippy::many_single_char_names
)]

use std::sync::atomic::{AtomicIsize, Ordering};

use tiny_skia::Pixmap;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreateSolidBrush, DIB_RGB_COLORS, DT_CENTER, DT_LEFT,
    DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FW_SEMIBOLD, FillRect,
    HALFTONE, HDC, InvalidateRect, PAINTSTRUCT, RGBQUAD, SRCCOPY, SelectObject, SetBkMode,
    SetStretchBltMode, SetTextColor, StretchDIBits, TRANSPARENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, GetMessageW, IDC_ARROW, KillTimer, LoadCursorW, MSG, PostQuitMessage,
    RegisterClassExW, SW_SHOWNOACTIVATE, SetTimer, ShowWindow, TranslateMessage, WM_CLOSE,
    WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONUP, WM_PAINT, WM_TIMER, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW,
};

use crate::agentdesk::{self, Frame};
use crate::cursor::paint::{self, TIP_PAD};

const CLASS: &str = "PixPilotAgentViewer";
const TOOLBAR: i32 = 40;
const BUTTON_W: i32 = 150;
const FRAME_MS: u32 = 250;
const TIMER_ID: usize = 1;

static VIEWER: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static LAST: std::cell::RefCell<Option<Frame>> = const { std::cell::RefCell::new(None) };
}

/// Open the viewer (no-op while one is open).
pub fn open() {
    if VIEWER.load(Ordering::SeqCst) != 0 {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("pixpilot-viewer".into())
        .spawn(run);
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Attach this thread to the user's desktop: a new thread may otherwise
/// land on the agent desktop once this process has used it.
fn attach_to_user_desktop() {
    use windows_sys::Win32::System::StationsAndDesktops::{OpenDesktopW, SetThreadDesktop};
    let name = wide("Default");
    // SAFETY: fresh thread with no window yet; the handle stays open for
    // the thread's lifetime (closing a thread's desktop is not allowed).
    unsafe {
        let h = OpenDesktopW(name.as_ptr(), 0, 0, 0x1000_0000);
        if !h.is_null() {
            SetThreadDesktop(h);
        }
    }
}

fn run() {
    attach_to_user_desktop();
    let class = wide(CLASS);
    let title = wide(&format!(
        "PixPilot - Agent desktop ({})",
        crate::cursor::identity().name
    ));
    // SAFETY: see module docs.
    unsafe {
        let hinst = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(proc_),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&raw const wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            960,
            600,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }
        VIEWER.store(hwnd as isize, Ordering::SeqCst);
        // Never steal the user's focus.
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }
    VIEWER.store(0, Ordering::SeqCst);
}

/// Capture a frame and draw the agent cursor into it, sized so it still
/// looks like a cursor once the frame is scaled down to `dest_w`.
fn next_frame(dest_w: i32) -> Option<Frame> {
    let mut frame = agentdesk::capture().ok()?;
    if let Some(pose) = crate::cursor::virtual_pose() {
        let scale = (frame.width as f32 / dest_w.max(1) as f32).max(1.0);
        draw_cursor(&mut frame, &pose, scale);
    }
    Some(frame)
}

fn draw_cursor(frame: &mut Frame, pose: &crate::cursor::VirtualPose, scale: f32) {
    let id = crate::cursor::identity();
    let label = crate::cursor::label_pixmap(&id, scale);
    let dims = label.as_ref().map(|p| (p.width(), p.height()));
    let (w, h) = paint::canvas_size(id.style, scale, dims);
    let Some(mut pm) = Pixmap::new(w, h) else {
        return;
    };
    let (squish, ripple) = pose
        .since_click
        .map_or((1.0, None), crate::cursor::motion::click_fx);
    let tag_alpha = if pose.since_activity < 2.6 { 1.0 } else { 0.0 };
    let f = paint::Frame {
        style: id.style,
        color: id.color,
        scale,
        offset: (0.0, 0.0),
        tilt: 0.0,
        squish,
        ripple,
        alpha: 1.0,
        tag: if id.show_name {
            label.as_ref().map(|l| (l, tag_alpha))
        } else {
            None
        },
    };
    paint::paint(&mut pm, &f);
    let ox = pose.x - frame.x - (TIP_PAD * scale).round() as i32;
    let oy = pose.y - frame.y - (TIP_PAD * scale).round() as i32;
    let (fw, fh) = (frame.width as i32, frame.height as i32);
    let src = pm.data();
    for row in 0..h as i32 {
        let y = oy + row;
        if y < 0 || y >= fh {
            continue;
        }
        for col in 0..w as i32 {
            let x = ox + col;
            if x < 0 || x >= fw {
                continue;
            }
            let s = ((row * w as i32 + col) * 4) as usize;
            let a = u32::from(src[s + 3]);
            if a == 0 {
                continue;
            }
            let d = ((y * fw + x) * 4) as usize;
            let inv = 255 - a;
            // Premultiplied RGBA over opaque BGRA.
            for (di, si) in [(0usize, 2usize), (1, 1), (2, 0)] {
                let dst = u32::from(frame.bgra[d + di]);
                frame.bgra[d + di] = (u32::from(src[s + si]) + dst * inv / 255).min(255) as u8;
            }
        }
    }
}

/// Where the image goes in the client area (letterboxed, aspect kept).
fn image_rect(client: &RECT, fw: u32, fh: u32) -> RECT {
    let (cw, ch) = (client.right, (client.bottom - TOOLBAR).max(1));
    let k = (cw as f32 / fw.max(1) as f32).min(ch as f32 / fh.max(1) as f32);
    let (w, h) = ((fw as f32 * k) as i32, (fh as f32 * k) as i32);
    let x = (cw - w) / 2;
    let y = TOOLBAR + (ch - h) / 2;
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

fn button_rect(client: &RECT) -> RECT {
    RECT {
        left: client.right - BUTTON_W - 8,
        top: 6,
        right: client.right - 8,
        bottom: TOOLBAR - 6,
    }
}

unsafe fn text(dc: HDC, s: &str, rc: &RECT, flags: u32, color: u32) {
    // SAFETY: see module docs.
    unsafe {
        let face = wide("Segoe UI");
        let font = CreateFontW(
            -14,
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
        SetTextColor(dc, color);
        let mut w: Vec<u16> = s.encode_utf16().collect();
        let mut r = *rc;
        DrawTextW(
            dc,
            w.as_mut_ptr(),
            w.len() as i32,
            &raw mut r,
            flags | DT_VCENTER | DT_SINGLELINE,
        );
        SelectObject(dc, old);
        DeleteObject(font);
    }
}

unsafe fn fill(dc: HDC, rc: &RECT, bgr: u32) {
    // SAFETY: see module docs.
    unsafe {
        let brush = CreateSolidBrush(bgr);
        FillRect(dc, rc, brush);
        DeleteObject(brush);
    }
}

unsafe fn paint_window(hwnd: HWND) {
    // SAFETY: standard double-buffered WM_PAINT on our own window.
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let dc = BeginPaint(hwnd, &raw mut ps);
        let mut client = RECT::default();
        GetClientRect(hwnd, &raw mut client);
        let mem = CreateCompatibleDC(dc);
        let bmp = CreateCompatibleBitmap(dc, client.right.max(1), client.bottom.max(1));
        let old = SelectObject(mem, bmp);
        // Ink background, darker toolbar.
        fill(mem, &client, 0x0012_0A18);
        let bar = RECT {
            bottom: TOOLBAR,
            ..client
        };
        fill(mem, &bar, 0x001F_0011);
        let name = crate::cursor::identity().name;
        let label = RECT { left: 14, ..bar };
        text(
            mem,
            &format!("Agent desktop  \u{b7}  {name}"),
            &label,
            DT_LEFT,
            0x00FF_FFFF,
        );
        let button = button_rect(&client);
        fill(mem, &button, 0x0095_2DFF);
        text(mem, "Show full screen", &button, DT_CENTER, 0x00FF_FFFF);
        LAST.with(|last| {
            if let Some(f) = last.borrow().as_ref() {
                let r = image_rect(&client, f.width, f.height);
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: f.width as i32,
                        biHeight: -(f.height as i32),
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
                SetStretchBltMode(mem, HALFTONE);
                StretchDIBits(
                    mem,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    0,
                    0,
                    f.width as i32,
                    f.height as i32,
                    f.bgra.as_ptr().cast(),
                    &raw const bmi,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
            }
        });
        BitBlt(dc, 0, 0, client.right, client.bottom, mem, 0, 0, SRCCOPY);
        SelectObject(mem, old);
        DeleteObject(bmp);
        DeleteDC(mem);
        EndPaint(hwnd, &raw const ps);
    }
}

unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: see module docs.
    unsafe {
        match msg {
            WM_CREATE => {
                let _ = lparam as *const CREATESTRUCTW;
                SetTimer(hwnd, TIMER_ID, FRAME_MS, None);
                0
            }
            WM_TIMER => {
                let mut client = RECT::default();
                GetClientRect(hwnd, &raw mut client);
                let frame = next_frame(client.right);
                LAST.with(|l| *l.borrow_mut() = frame);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                paint_window(hwnd);
                0
            }
            WM_LBUTTONUP => {
                let mut client = RECT::default();
                GetClientRect(hwnd, &raw mut client);
                let b = button_rect(&client);
                let (x, y) = (
                    i32::from((lparam & 0xFFFF) as i16),
                    i32::from(((lparam >> 16) & 0xFFFF) as i16),
                );
                if x >= b.left
                    && x < b.right
                    && y >= b.top
                    && y < b.bottom
                    && let Err(e) = agentdesk::show_agent()
                {
                    eprintln!("PixPilot: {e}");
                }
                0
            }
            WM_CLOSE => {
                KillTimer(hwnd, TIMER_ID);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_keeps_its_aspect_ratio_below_the_toolbar() {
        let client = RECT {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 440,
        };
        let r = image_rect(&client, 1920, 1080);
        assert!(r.top >= TOOLBAR && r.bottom <= 440);
        let ratio = (r.right - r.left) as f32 / (r.bottom - r.top) as f32;
        assert!((ratio - 16.0 / 9.0).abs() < 0.05);
    }
}
