//! Win32 side of the agent cursor: one dedicated thread per `mcp`
//! process owning a small click-through layered window that follows
//! the agent (never the user's pointer).
//!
//! * Extended style `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE
//!   | WS_EX_TOOLWINDOW | WS_EX_TOPMOST`: never takes input or focus and
//!   never shows in Alt+Tab or the taskbar.
//! * `WDA_EXCLUDEFROMCAPTURE`: the agent's own screenshots (and any
//!   other capture) never contain the cursor that would hide its target.
//! * Frames are painted by [`super::paint`] (tiny-skia) and presented
//!   with `UpdateLayeredWindow`; the window is only as large as the
//!   pointer plus its name tag and is moved with each frame.
//! * ~60 fps while gliding or clicking, ~30 fps for the idle float,
//!   5 fps (message pump only) while hidden.
//!
//! SAFETY (whole module): every Win32 call runs on the overlay thread
//! that owns the window, the DIB and the DCs; buffers outlive the calls.

#![allow(
    unsafe_code,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::sync::mpsc::Receiver;

use tiny_skia::Pixmap;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, FW_SEMIBOLD, GetDC, GetTextExtentPoint32W, HBITMAP,
    HDC, MONITOR_DEFAULTTONEAREST, MonitorFromPoint, OUT_DEFAULT_PRECIS, RGBQUAD, ReleaseDC,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_TOPMOST, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassExW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA,
    UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_QUIT, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::anim::{self, Cmd, Host, Look};
use super::paint::{self, Label};

const CLASS: &str = "PixPilotAgentCursor";

/// Spawn the overlay thread; it lives until [`Cmd::Quit`] or until
/// every sender is dropped.
pub fn spawn(look: Look, rx: Receiver<Cmd>) {
    let _ = std::thread::Builder::new()
        .name("pixpilot-cursor".into())
        .spawn(move || run(look, &rx));
}

struct Surface {
    dc: HDC,
    dib: HBITMAP,
    old: isize,
    bits: *mut u8,
    w: u32,
    h: u32,
}

impl Surface {
    fn new(w: u32, h: u32) -> Option<Self> {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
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
        // SAFETY: see module docs.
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
            let old = SelectObject(dc, dib) as isize;
            Some(Self {
                dc,
                dib,
                old,
                bits: bits.cast(),
                w,
                h,
            })
        }
    }

    fn present(&mut self, hwnd: HWND, bgra: &[u8], at: POINT) {
        let len = (self.w * self.h * 4) as usize;
        if bgra.len() != len {
            return;
        }
        // SAFETY: the DIB holds exactly `len` bytes; see module docs.
        unsafe {
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), self.bits, len);
            let size = SIZE {
                cx: self.w as i32,
                cy: self.h as i32,
            };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: 0,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: 1,
            };
            let screen = GetDC(std::ptr::null_mut());
            UpdateLayeredWindow(
                hwnd,
                screen,
                &raw const at,
                &raw const size,
                self.dc,
                &raw const src,
                0,
                &raw const blend,
                ULW_ALPHA,
            );
            ReleaseDC(std::ptr::null_mut(), screen);
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: our own DC and bitmap, created in `new`.
        unsafe {
            SelectObject(self.dc, self.old as _);
            DeleteObject(self.dib);
            DeleteDC(self.dc);
        }
    }
}

/// Name-tag label for other surfaces (the agent desktop viewer).
pub fn label(text: &str, scale: f32) -> Option<Label> {
    render_label(text, scale)
}

/// Grayscale coverage of `text` at `scale`, rendered by GDI (tiny-skia
/// has no text): white antialiased glyphs on black, green channel kept.
fn render_label(text: &str, scale: f32) -> Option<Label> {
    let wide: Vec<u16> = text.encode_utf16().collect();
    let face: Vec<u16> = "Segoe UI".encode_utf16().chain(Some(0)).collect();
    let px = (12.5 * scale).round() as i32;
    // SAFETY: see module docs; every object is released before return.
    unsafe {
        let font = CreateFontW(
            -px,
            0,
            0,
            0,
            FW_SEMIBOLD as i32,
            0,
            0,
            0,
            u32::from(DEFAULT_CHARSET),
            u32::from(OUT_DEFAULT_PRECIS),
            u32::from(CLIP_DEFAULT_PRECIS),
            u32::from(ANTIALIASED_QUALITY),
            u32::from(DEFAULT_PITCH),
            face.as_ptr(),
        );
        if font.is_null() {
            return None;
        }
        let probe = CreateCompatibleDC(std::ptr::null_mut());
        let old_font = SelectObject(probe, font);
        let mut ext = SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(probe, wide.as_ptr(), wide.len() as i32, &raw mut ext);
        SelectObject(probe, old_font);
        DeleteDC(probe);
        let (w, h) = (ext.cx.max(1) as u32, ext.cy.max(1) as u32);
        let Some(surf) = Surface::new(w, h) else {
            DeleteObject(font);
            return None;
        };
        let old = SelectObject(surf.dc, font);
        SetBkMode(surf.dc, TRANSPARENT as i32);
        SetTextColor(surf.dc, 0x00FF_FFFF);
        TextOutW(surf.dc, 0, 0, wide.as_ptr(), wide.len() as i32);
        SelectObject(surf.dc, old);
        DeleteObject(font);
        let len = (w * h * 4) as usize;
        let bgra = std::slice::from_raw_parts(surf.bits, len);
        let coverage = bgra.as_chunks::<4>().0.iter().map(|p| p[1]).collect();
        Some(Label {
            width: w,
            height: h,
            coverage,
        })
    }
}

fn dpi_scale(at: (f32, f32)) -> f32 {
    let pt = POINT {
        x: at.0.round() as i32,
        y: at.1.round() as i32,
    };
    // SAFETY: read-only monitor queries.
    unsafe {
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let (mut x, mut y) = (96u32, 96u32);
        if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &raw mut x, &raw mut y) != 0 {
            return 1.0;
        }
        (x.max(96) as f32) / 96.0
    }
}

fn create_window() -> HWND {
    let class: Vec<u16> = CLASS.encode_utf16().chain(Some(0)).collect();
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
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&raw const wc);

        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        )
    }
}

/// The Win32 [`Host`]: one layered window and the DIB behind it.
struct Win32Host {
    hwnd: HWND,
    surface: Option<Surface>,
    visible: bool,
    bgra: Vec<u8>,
}

impl Host for Win32Host {
    fn scale_at(&self, at: (f32, f32)) -> f32 {
        dpi_scale(at)
    }

    fn label(&self, text: &str, scale: f32) -> Option<Label> {
        render_label(text, scale)
    }

    fn present(&mut self, frame: &Pixmap, at: (i32, i32)) {
        let (w, h) = (frame.width(), frame.height());
        if self.surface.as_ref().is_none_or(|s| s.w != w || s.h != h) {
            self.surface = Surface::new(w, h);
        }
        paint::to_bgra(frame.data(), &mut self.bgra);
        if let Some(surface) = &mut self.surface {
            surface.present(self.hwnd, &self.bgra, POINT { x: at.0, y: at.1 });
        }
        if !self.visible {
            self.visible = true;
            // SAFETY: our own window.
            unsafe {
                ShowWindow(self.hwnd, SW_SHOWNA);
            }
        }
    }

    fn hide(&mut self) {
        if self.visible {
            self.visible = false;
            // SAFETY: our own window.
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    fn keep_on_top(&mut self) {
        // SAFETY: our own window.
        unsafe {
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    fn set_in_captures(&mut self, on: bool) {
        let mode = if on { WDA_NONE } else { WDA_EXCLUDEFROMCAPTURE };
        // SAFETY: our own window. Best effort: older Windows 10 builds
        // ignore the exclusion.
        unsafe {
            SetWindowDisplayAffinity(self.hwnd, mode);
        }
    }

    fn pump(&mut self) -> bool {
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: standard message pump for this thread's windows.
        unsafe {
            while PeekMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    return false;
                }
                TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }
        true
    }
}

fn run(look: Look, rx: &Receiver<Cmd>) {
    let hwnd = create_window();
    if hwnd.is_null() {
        eprintln!("PixPilot: agent cursor window could not be created");
        return;
    }
    let mut host = Win32Host {
        hwnd,
        surface: None,
        visible: false,
        bgra: Vec::new(),
    };
    anim::run(look, rx, &mut host);
    host.surface = None;
    // SAFETY: our own window, destroyed on its owning thread.
    unsafe {
        DestroyWindow(hwnd);
    }
}

/// The cursor never takes input: `WS_EX_TRANSPARENT` lets every click
/// fall through.
unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: default handling for our own window.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
