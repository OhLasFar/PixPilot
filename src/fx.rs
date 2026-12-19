//! Visual "agent at work" effects for the UI thread: the painted tray
//! icons and the click-through agent cursor ring that tracks the real
//! pointer while a desktop grant is armed.
//!
//! SAFETY: all Win32 calls run on the single UI thread; windows are ours;
//! the layered bitmap is created once and lives until `cursor_destroy`.

#![allow(
    unsafe_code,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::doc_markdown
)]

use std::cell::Cell;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};

/// Electric pink (brand), and the dark ink on it.
const PINK: (u8, u8, u8) = (255, 45, 149);
const INK: (u8, u8, u8) = (31, 0, 17);
/// Muted icon while disarmed.
const DIM: (u8, u8, u8) = (120, 106, 118);

/// Agent cursor ring window class.
const CURSOR_CLASS: &str = "PixPilotCursor";
/// Ring side in 96-dpi pixels.
const CURSOR_DPI_SIZE: i32 = 40;

thread_local! {
    static CURSOR: Cell<isize> = const { Cell::new(0) };
}

// ---- pixel painters ------------------------------------------------------

fn put(buf: &mut [u8], w: usize, x: usize, y: usize, rgb: (u8, u8, u8), alpha: u8) {
    let off = (y * w + x) * 4;
    if off + 3 < buf.len() {
        buf[off] = rgb.0;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.2;
        buf[off + 3] = alpha;
    }
}

/// Inside the classic arrow-cursor polygon (unit cursor in a `side`-sized box).
fn arrow_poly(side: usize) -> Vec<(f32, f32)> {
    let s = side as f32;
    vec![
        (0.28 * s, 0.14 * s),
        (0.28 * s, 0.72 * s),
        (0.44 * s, 0.58 * s),
        (0.56 * s, 0.84 * s),
        (0.66 * s, 0.79 * s),
        (0.54 * s, 0.55 * s),
        (0.74 * s, 0.55 * s),
    ]
}

fn in_poly(px_: f32, py_: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let poly_len = poly.len();
    let mut prev = poly_len - 1;
    for curr in 0..poly_len {
        let (x_i, y_i) = poly[curr];
        let (x_j, y_j) = poly[prev];
        if ((y_i > py_) != (y_j > py_)) && (px_ < (x_j - x_i) * (py_ - y_i) / (y_j - y_i) + x_i) {
            inside = !inside;
        }
        prev = curr;
    }
    inside
}

fn in_round_rect(x: f32, y: f32, side: f32, rad: f32) -> bool {
    let x = x.min(side - 1.0 - x);
    let y = y.min(side - 1.0 - y);
    if x >= rad || y >= rad {
        return true;
    }
    let dx = rad - x;
    let dy = rad - y;
    dx * dx + dy * dy <= rad * rad
}

/// `side`-sized RGBA tray icon: a pointer-arrow on a rounded tile. Vivid
/// pink while armed, muted while disarmed; the armed tile adds a dot.
#[must_use]
pub fn icon_rgba(side: usize, armed: bool) -> Vec<u8> {
    let mut buf = vec![0u8; side * side * 4];
    let bg = if armed { PINK } else { DIM };
    let rad = side as f32 * 0.22;
    let poly = arrow_poly(side);
    for y in 0..side {
        for x in 0..side {
            let xf = x as f32 + 0.5;
            let yf = y as f32 + 0.5;
            if !in_round_rect(xf, yf, side as f32, rad) {
                continue;
            }
            let (rgb, alpha) = if in_poly(xf, yf, &poly) {
                (INK, 255)
            } else {
                (bg, if armed { 255 } else { 210 })
            };
            put(&mut buf, side, x, y, rgb, alpha);
        }
    }
    if armed {
        // Small hot dot in the corner: "agent control is on".
        let dot = side as f32 / 4.0;
        let dcx = side as f32 - dot;
        let dcy = dot;
        for y in 0..side {
            for x in 0..side {
                let ddx = x as f32 + 0.5 - dcx;
                let ddy = y as f32 + 0.5 - dcy;
                if ddx * ddx + ddy * ddy <= dot * dot * 0.30 {
                    put(&mut buf, side, x, y, (255, 255, 255), 255);
                }
            }
        }
    }
    buf
}

/// `side`-sized BGRA premultiplied-alpha ring: soft glow + solid stroke,
/// transparent inside and outside. For `UpdateLayeredWindow`.
fn ring_bgra(side: usize) -> Vec<u8> {
    let mut buf = vec![0u8; side * side * 4];
    let ctr = side as f32 / 2.0;
    let r_out = side as f32 / 2.0 - 1.0;
    let r_in = r_out - side as f32 / 9.0;
    for y in 0..side {
        for x in 0..side {
            let dx = x as f32 + 0.5 - ctr;
            let dy = y as f32 + 0.5 - ctr;
            let dist = (dx * dx + dy * dy).sqrt();
            // Antialiased annulus + faint halo outside.
            let a = if dist < r_in - 1.0 || dist > r_out + 3.0 {
                0.0
            } else if dist >= r_in && dist <= r_out {
                1.0 - (dist - r_in).min(r_out - dist).clamp(0.0, 1.0) * 0.15
            } else if dist > r_out {
                (r_out + 3.0 - dist) / 3.0 * 0.35
            } else {
                (dist - (r_in - 1.0)) * 0.35
            };
            if a > 0.01 {
                let off = (y * side + x) * 4;
                let alpha = (a * 255.0).min(255.0) as u8;
                // Premultiplied BGRA.
                buf[off] = (u32::from(PINK.2) * u32::from(alpha) / 255) as u8;
                buf[off + 1] = (u32::from(PINK.1) * u32::from(alpha) / 255) as u8;
                buf[off + 2] = (u32::from(PINK.0) * u32::from(alpha) / 255) as u8;
                buf[off + 3] = alpha;
            }
        }
    }
    buf
}

// ---- agent cursor overlay ------------------------------------------------

fn scale(v: i32) -> i32 {
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
    // SAFETY: read-only system DPI query.
    let dpi = unsafe { GetDpiForSystem().max(96) as i32 };
    v * dpi / 96
}

/// The agent cursor overlay size in pixels for this system.
#[must_use]
pub fn cursor_size() -> i32 {
    scale(CURSOR_DPI_SIZE)
}

/// Paint `ring_bgra(side)` into `hwnd` once via `UpdateLayeredWindow`.
///
/// SAFETY: `hwnd` is our own layered window; buffers outlive the call.
unsafe fn paint_ring(hwnd: HWND, side: i32) {
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, GetDC, HBITMAP, RGBQUAD, SelectObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow};
    unsafe {
        let rgba = ring_bgra(side as usize);
        let mut bits = std::ptr::null_mut();
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: side,
                biHeight: -side,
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
        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        let dib: HBITMAP = CreateDIBSection(
            dc,
            &raw const bmi,
            DIB_RGB_COLORS,
            &raw mut bits,
            std::ptr::null_mut(),
            0,
        );
        if !dib.is_null() {
            std::ptr::copy_nonoverlapping(rgba.as_ptr(), bits.cast::<u8>(), rgba.len());
            let old = SelectObject(dc, dib);
            let dims = windows_sys::Win32::Foundation::SIZE { cx: side, cy: side };
            let origin = POINT { x: 0, y: 0 };
            let blend = windows_sys::Win32::Graphics::Gdi::BLENDFUNCTION {
                BlendOp: 0,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: 1,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                screen,
                std::ptr::null(),
                &raw const dims,
                dc,
                &raw const origin,
                0,
                &raw const blend,
                ULW_ALPHA,
            );
            SelectObject(dc, old);
            DeleteObject(dib);
        }
        DeleteDC(dc);
    }
}

/// Create the layered ring window once (hidden). Returns the handle or 0.
pub fn cursor_ensure(owner: isize) -> isize {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, GWLP_HINSTANCE, GetWindowLongPtrW, IsWindow, RegisterClassExW,
        WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP,
    };
    let existing = CURSOR.get();
    if existing != 0 {
        // SAFETY: `existing` is a handle we created on this thread.
        if unsafe { IsWindow(existing as HWND) } != 0 {
            return existing;
        }
        CURSOR.set(0);
    }
    let name: Vec<u16> = CURSOR_CLASS.encode_utf16().chain(Some(0)).collect();
    let side = cursor_size();
    // SAFETY: standard registration + creation on the UI thread.
    unsafe {
        let mut hinst = if owner != 0 {
            GetWindowLongPtrW(owner as HWND, GWLP_HINSTANCE)
        } else {
            0
        };
        if hinst == 0 {
            hinst = GetModuleHandleW(std::ptr::null()) as isize;
        }
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(cursor_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst as _,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&raw const wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            name.as_ptr(),
            name.as_ptr(),
            WS_POPUP,
            0,
            0,
            side,
            side,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst as _,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return 0;
        }
        paint_ring(hwnd, side);
        CURSOR.set(hwnd as isize);
        hwnd as isize
    }
}

/// Move the ring under the real cursor. Cheap enough for a 16 ms timer.
/// Never shows the window: `SWP_SHOWWINDOW` would re-show it every tick
/// after `cursor_show(false)` hid it on revoke.
pub fn cursor_follow() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, IsWindowVisible, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    };
    let hwnd = CURSOR.get();
    if hwnd == 0 {
        return;
    }
    // SAFETY: `hwnd` is our own ring window on this thread.
    if unsafe { IsWindowVisible(hwnd as HWND) } == 0 {
        return;
    }
    let mut pt = POINT::default();
    // SAFETY: `pt` is a valid stack out pointer.
    if unsafe { GetCursorPos(&raw mut pt) } == 0 {
        return;
    }
    let side = cursor_size();
    // SAFETY: `hwnd` is our own ring window on this thread.
    unsafe {
        let _ = SetWindowPos(
            hwnd as HWND,
            std::ptr::null_mut(),
            pt.x - side / 2,
            pt.y - side / 2,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Show or hide the ring (kept alive; only created when first needed).
pub fn cursor_show(show: bool, owner: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNA, ShowWindow};
    let hwnd = if show {
        cursor_ensure(owner)
    } else {
        CURSOR.get()
    };
    if hwnd == 0 {
        return;
    }
    // SAFETY: `hwnd` is our own ring window on this thread.
    unsafe {
        if show {
            let _ = ShowWindow(hwnd as HWND, SW_SHOWNA);
            cursor_follow();
        } else {
            let _ = ShowWindow(hwnd as HWND, SW_HIDE);
        }
    }
}

pub fn cursor_destroy() {
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;
    let hwnd = CURSOR.get();
    if hwnd != 0 {
        // SAFETY: our own window on this thread.
        unsafe {
            DestroyWindow(hwnd as HWND);
        }
        CURSOR.set(0);
    }
}

/// The ring never receives input: `WS_EX_TRANSPARENT` makes clicks fall
/// through to whatever is below.
unsafe extern "system" fn cursor_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::DefWindowProcW;
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_have_opaque_tiles() {
        for armed in [true, false] {
            let buf = icon_rgba(32, armed);
            assert_eq!(buf.len(), 32 * 32 * 4);
            // Center pixel sits inside the tile: never fully transparent.
            let center = (16 * 32 + 16) * 4;
            assert!(buf[center + 3] > 0);
            // A corner outside the rounded tile stays transparent.
            assert_eq!(buf[3], 0);
        }
    }

    #[test]
    fn armed_icon_differs_from_disarmed() {
        assert_ne!(icon_rgba(32, true), icon_rgba(32, false));
    }

    #[test]
    fn ring_has_alpha_holes_and_opaque_stroke() {
        let buf = ring_bgra(40);
        // Center: transparent.
        let ctr = (20 * 40 + 20) * 4;
        assert_eq!(buf[ctr + 3], 0);
        // Top edge stroke: some alpha present.
        let top = 20 * 4;
        assert!(buf[top + 3] > 0);
    }
}
