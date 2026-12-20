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

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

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

use super::motion::{Glide, click_fx, idle_float};
use super::paint::{self, Frame, Label, Rgb, Style, TIP_PAD};

const CLASS: &str = "PixPilotAgentCursor";
/// Tag stays visible this long after the last move or action.
const TAG_LINGER: Duration = Duration::from_millis(2600);
/// Fade durations (seconds).
const FADE_IN: f32 = 0.18;
const FADE_OUT: f32 = 0.30;
const TAG_FADE: f32 = 0.25;
/// Hide the cursor after this long without any agent action.
const IDLE_HIDE: Duration = Duration::from_secs(90);
/// Where a cursor that was never shown comes from, relative to its
/// first target (logical px): it glides in instead of popping up.
const ENTRY_OFFSET: (f32, f32) = (-90.0, 70.0);
const TOPMOST_EVERY: Duration = Duration::from_millis(500);

/// What the cursor looks like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look {
    pub name: String,
    pub color: Rgb,
    pub style: Style,
    pub show_name: bool,
    pub in_captures: bool,
}

pub enum Cmd {
    /// Glide to a screen point; `done` fires on arrival (or if the
    /// glide is superseded).
    Glide((f32, f32), Option<Sender<()>>),
    Click,
    Type,
    Look(Look),
    /// The grant ended: fade out (a later glide shows it again).
    Hide,
    Quit,
}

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

/// The animated state of one cursor.
struct State {
    look: Look,
    pos: Option<(f32, f32)>,
    glide: Option<(Glide, Option<Sender<()>>)>,
    click_at: Option<Instant>,
    /// Current and target global alpha.
    alpha: f32,
    shown: bool,
    tag_alpha: f32,
    last_activity: Instant,
    born: Instant,
    label: Option<(String, u32, Pixmap)>,
    surface: Option<Surface>,
    window_visible: bool,
    last_topmost: Instant,
    bgra: Vec<u8>,
    affinity_dirty: bool,
}

impl State {
    fn new(look: Look) -> Self {
        let now = Instant::now();
        Self {
            look,
            pos: None,
            glide: None,
            click_at: None,
            alpha: 0.0,
            shown: false,
            tag_alpha: 0.0,
            last_activity: now,
            born: now,
            label: None,
            surface: None,
            window_visible: false,
            last_topmost: now,
            bgra: Vec::new(),
            affinity_dirty: true,
        }
    }

    fn apply(&mut self, cmd: Cmd) -> bool {
        let now = Instant::now();
        match cmd {
            Cmd::Glide(to, done) => {
                let from = self.current_pos(now).unwrap_or_else(|| {
                    let s = dpi_scale(to);
                    (to.0 + ENTRY_OFFSET.0 * s, to.1 + ENTRY_OFFSET.1 * s)
                });
                // A superseded glide releases its waiter right away.
                if let Some((_, Some(tx))) = self.glide.take() {
                    let _ = tx.send(());
                }
                self.glide = Some((Glide::new(from, to, now), done));
                self.shown = true;
                self.last_activity = now;
            }
            Cmd::Click => {
                self.click_at = Some(now);
                self.last_activity = now;
            }
            Cmd::Type => {
                // A softer pulse: squish without travelling.
                self.click_at = Some(now.checked_sub(Duration::from_millis(20)).unwrap_or(now));
                self.last_activity = now;
            }
            Cmd::Look(look) => {
                self.affinity_dirty |= look.in_captures != self.look.in_captures;
                self.look = look;
                self.label = None;
                self.last_activity = now;
            }
            Cmd::Hide => self.shown = false,
            Cmd::Quit => return false,
        }
        true
    }

    fn current_pos(&self, now: Instant) -> Option<(f32, f32)> {
        match &self.glide {
            Some((g, _)) => Some(g.sample(now).pos),
            None => self.pos,
        }
    }

    /// Advance one frame; returns how long to wait for the next one.
    #[allow(clippy::too_many_lines)] // one frame, start to present
    fn tick(&mut self, hwnd: HWND, dt: f32) -> Duration {
        let now = Instant::now();
        if self.shown && now.duration_since(self.last_activity) > IDLE_HIDE {
            self.shown = false;
        }
        let target_alpha = if self.shown && self.pos_or_glide() {
            1.0
        } else {
            0.0
        };
        self.alpha = step(
            self.alpha,
            target_alpha,
            dt / if target_alpha > self.alpha {
                FADE_IN
            } else {
                FADE_OUT
            },
        );

        let mut tilt = 0.0;
        let mut moving = false;
        if let Some((g, done)) = &mut self.glide {
            let s = g.sample(now);
            self.pos = Some(s.pos);
            tilt = s.tilt;
            moving = !s.done;
            if s.done {
                if let Some(tx) = done.take() {
                    let _ = tx.send(());
                }
                self.glide = None;
            }
        }
        let since_click = self.click_at.map(|t| now.duration_since(t).as_secs_f32());
        let (squish, ripple) = since_click.map_or((1.0, None), click_fx);
        let clicking = ripple.is_some() || (squish - 1.0).abs() > 1e-3;
        if !clicking {
            self.click_at = None;
        }
        let float_t = now.duration_since(self.born).as_secs_f32();
        let (float_off, float_tilt) = if moving || clicking {
            ((0.0, 0.0), 0.0)
        } else {
            idle_float(float_t)
        };

        let tag_target = if self.look.show_name
            && (moving || now.duration_since(self.last_activity) < TAG_LINGER)
        {
            1.0
        } else {
            0.0
        };
        self.tag_alpha = step(self.tag_alpha, tag_target, dt / TAG_FADE);

        let Some(pos) = self.pos else {
            return Duration::from_millis(200);
        };
        if self.alpha <= 0.0 {
            self.set_visible(hwnd, false);
            return Duration::from_millis(200);
        }
        if self.affinity_dirty {
            self.affinity_dirty = false;
            let mode = if self.look.in_captures {
                WDA_NONE
            } else {
                WDA_EXCLUDEFROMCAPTURE
            };
            // SAFETY: our own window. Best effort: older Windows 10
            // builds ignore the exclusion.
            unsafe {
                SetWindowDisplayAffinity(hwnd, mode);
            }
        }
        let scale = dpi_scale(pos);
        self.ensure_label(scale);
        let label_dims = self
            .label
            .as_ref()
            .map(|(_, _, pm)| (pm.width(), pm.height()));
        let (w, h) = paint::canvas_size(self.look.style, scale, label_dims);
        if self.surface.as_ref().is_none_or(|s| s.w != w || s.h != h) {
            self.surface = Surface::new(w, h);
        }
        let Some(mut pm) = Pixmap::new(w, h) else {
            return Duration::from_millis(200);
        };
        let frame = Frame {
            style: self.look.style,
            color: self.look.color,
            scale,
            offset: float_off,
            tilt: tilt + float_tilt,
            squish,
            ripple,
            alpha: motion_alpha(self.alpha),
            tag: self.label.as_ref().map(|(_, _, pm)| (pm, self.tag_alpha)),
        };
        paint::paint(&mut pm, &frame);
        paint::to_bgra(pm.data(), &mut self.bgra);
        let at = POINT {
            x: (pos.0 - TIP_PAD * scale).round() as i32,
            y: (pos.1 - TIP_PAD * scale).round() as i32,
        };
        if let Some(surface) = &mut self.surface {
            surface.present(hwnd, &self.bgra, at);
        }
        self.set_visible(hwnd, true);
        if now.duration_since(self.last_topmost) > TOPMOST_EVERY {
            self.last_topmost = now;
            // SAFETY: our own window.
            unsafe {
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        if moving || clicking || self.alpha < 1.0 || (self.tag_alpha - tag_target).abs() > 1e-3 {
            Duration::from_millis(14)
        } else {
            Duration::from_millis(33)
        }
    }

    fn pos_or_glide(&self) -> bool {
        self.pos.is_some() || self.glide.is_some()
    }

    fn ensure_label(&mut self, scale: f32) {
        let key = (scale * 100.0).round() as u32;
        let fresh = self
            .label
            .as_ref()
            .is_some_and(|(name, k, _)| *name == self.look.name && *k == key);
        if fresh || self.look.name.is_empty() {
            return;
        }
        self.label = render_label(&self.look.name, scale)
            .and_then(|l| paint::tint_label(&l, self.look.color.on()))
            .map(|pm| (self.look.name.clone(), key, pm));
    }

    fn set_visible(&mut self, hwnd: HWND, visible: bool) {
        if self.window_visible == visible {
            return;
        }
        self.window_visible = visible;
        // SAFETY: our own window.
        unsafe {
            ShowWindow(hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }
}

/// Move `v` toward `target` by `amount`, clamped.
fn step(v: f32, target: f32, amount: f32) -> f32 {
    if v < target {
        (v + amount).min(target)
    } else {
        (v - amount).max(target)
    }
}

/// Fade curve: eased so fade-in/out never looks linear.
fn motion_alpha(a: f32) -> f32 {
    super::motion::ease(a)
}

fn pump() -> bool {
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

fn run(look: Look, rx: &Receiver<Cmd>) {
    let hwnd = create_window();
    if hwnd.is_null() {
        eprintln!("PixPilot: agent cursor window could not be created");
        return;
    }
    let mut state = State::new(look);
    let mut last = Instant::now();
    let mut wait = Duration::from_millis(200);
    'outer: loop {
        if !pump() {
            break;
        }
        match rx.recv_timeout(wait) {
            Ok(cmd) => {
                if !state.apply(cmd) {
                    break;
                }
                // Drain anything else queued without waiting.
                while let Ok(cmd) = rx.try_recv() {
                    if !state.apply(cmd) {
                        break 'outer;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        let dt = now.duration_since(last).as_secs_f32().min(0.1);
        last = now;
        wait = state.tick(hwnd, dt);
    }
    // Release anyone still waiting on an arrival.
    if let Some((_, Some(tx))) = state.glide.take() {
        let _ = tx.send(());
    }
    state.surface = None;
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
