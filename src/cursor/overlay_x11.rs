//! X11 side of the agent cursor: one dedicated thread per `mcp`
//! process owning a small click-through window that follows the agent.
//!
//! * `override_redirect`: the window manager never decorates, focuses
//!   or lists it.
//! * An empty Shape `INPUT` region: every click goes through it.
//! * With a compositor (`_NET_WM_CM_S<n>` owned) and a 32-bit ARGB
//!   visual the frame is blended with its own alpha; without one the
//!   window is 24-bit and a Shape `BOUNDING` mask cut from the alpha
//!   keeps only the painted pixels.
//! * X11 has no "exclude from capture": [`hidden_for_capture`] unmaps
//!   the window around the agent's own screenshots instead.

#![allow(clippy::struct_excessive_bools, clippy::doc_markdown)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Receiver;

use tiny_skia::Pixmap;
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    ColormapAlloc, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, Gcontext,
    ImageFormat, ImageOrder, MapState, Rectangle, StackMode, VisualClass, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::anim::{self, Cmd, Host, Look};
use super::paint::Label;
use crate::linux::x11;

/// The overlay window id, 0 while none exists (for [`hidden_for_capture`]).
static WINDOW: AtomicU32 = AtomicU32::new(0);

/// Spawn the overlay thread; it lives until [`Cmd::Quit`] or until
/// every sender is dropped.
pub fn spawn(look: Look, rx: Receiver<Cmd>) {
    let _ = std::thread::Builder::new()
        .name("pixpilot-cursor".into())
        .spawn(move || match X11Host::new() {
            Ok(mut host) => anim::run(look, &rx, &mut host),
            Err(e) => eprintln!("PixPilot: agent cursor unavailable: {e}"),
        });
}

/// Name-tag label for other surfaces.
pub fn label(text: &str, scale: f32) -> Option<Label> {
    x11::label(text, 12.5 * scale)
}

/// Run `f` with the agent cursor unmapped, so a screenshot of the screen
/// does not contain it (unless the user asked to show it in captures).
pub fn hidden_for_capture<T>(f: impl FnOnce() -> T) -> T {
    let win = WINDOW.load(Ordering::SeqCst);
    let conn = (win != 0)
        .then(x11::connect)
        .and_then(Result::ok)
        .map(|(c, _)| c);
    let was_mapped = conn.as_ref().is_some_and(|c| {
        c.get_window_attributes(win)
            .ok()
            .and_then(|r| r.reply().ok())
            .is_some_and(|a| a.map_state == MapState::VIEWABLE)
    });
    if let (Some(c), true) = (&conn, was_mapped) {
        let _ = c.unmap_window(win);
        let _ = c.sync();
        // Let a compositor repaint the area under it.
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    let out = f();
    if let (Some(c), true) = (&conn, was_mapped) {
        let _ = c.map_window(win);
        let _ = c.flush();
    }
    out
}

struct X11Host {
    conn: RustConnection,
    win: Window,
    gc: Gcontext,
    depth: u8,
    argb: bool,
    msb_first: bool,
    size: (u16, u16),
    pos: (i32, i32),
    visible: bool,
    in_captures: bool,
    scale: f32,
    buf: Vec<u8>,
}

impl X11Host {
    fn new() -> Result<Self, String> {
        let (conn, root) = x11::connect()?;
        let e = |e: &dyn std::fmt::Display| e.to_string();
        let setup = conn.setup();
        let screen_no = setup.roots.iter().position(|s| s.root == root).unwrap_or(0);
        let screen = &setup.roots[screen_no];
        let msb_first = setup.image_byte_order == ImageOrder::MSB_FIRST;
        let root_depth = screen.root_depth;
        let root_visual = screen.root_visual;
        let argb_visual = screen
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.class == VisualClass::TRUE_COLOR)
            .map(|v| v.visual_id);
        let compositor = x11::atom(&conn, &format!("_NET_WM_CM_S{screen_no}"))
            .ok()
            .and_then(|a| conn.get_selection_owner(a).ok()?.reply().ok())
            .is_some_and(|r| r.owner != 0);

        let win = conn.generate_id().map_err(|x| e(&x))?;
        let (depth, argb) = if let Some(visual) = argb_visual.filter(|_| compositor) {
            let cmap = conn.generate_id().map_err(|x| e(&x))?;
            conn.create_colormap(ColormapAlloc::NONE, cmap, root, visual)
                .map_err(|x| e(&x))?;
            let aux = CreateWindowAux::new()
                .background_pixel(0)
                .border_pixel(0)
                .colormap(cmap)
                .override_redirect(1);
            conn.create_window(
                32,
                win,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &aux,
            )
            .map_err(|x| e(&x))?;
            (32, true)
        } else {
            let aux = CreateWindowAux::new().override_redirect(1);
            conn.create_window(
                root_depth,
                win,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                root_visual,
                &aux,
            )
            .map_err(|x| e(&x))?;
            (root_depth, false)
        };
        // Click-through: an empty input region.
        conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            x11rb::protocol::xproto::ClipOrdering::UNSORTED,
            win,
            0,
            0,
            &[],
        )
        .map_err(|x| e(&x))?;
        let name = b"PixPilot agent cursor";
        let _ = conn.change_property8(
            x11rb::protocol::xproto::PropMode::REPLACE,
            win,
            x11rb::protocol::xproto::AtomEnum::WM_NAME,
            x11rb::protocol::xproto::AtomEnum::STRING,
            name,
        );
        let gc = conn.generate_id().map_err(|x| e(&x))?;
        conn.create_gc(gc, win, &CreateGCAux::new())
            .map_err(|x| e(&x))?;
        conn.flush().map_err(|x| e(&x))?;
        WINDOW.store(win, Ordering::SeqCst);
        Ok(Self {
            conn,
            win,
            gc,
            depth,
            argb,
            msb_first,
            size: (1, 1),
            pos: (0, 0),
            visible: false,
            in_captures: false,
            scale: x11::scale(),
            buf: Vec::new(),
        })
    }

    /// Bounding mask from the frame alpha (no compositor): one rectangle
    /// per run of painted pixels in each row.
    fn shape_from_alpha(&self, frame: &Pixmap) {
        let w = frame.width() as usize;
        let mut rects = Vec::new();
        for (y, row) in frame.data().chunks(w * 4).enumerate() {
            let mut start = None;
            for x in 0..=w {
                let on = x < w && row[x * 4 + 3] > 96;
                match (on, start) {
                    (true, None) => start = Some(x),
                    (false, Some(s)) => {
                        rects.push(Rectangle {
                            x: i16::try_from(s).unwrap_or(i16::MAX),
                            y: i16::try_from(y).unwrap_or(i16::MAX),
                            width: u16::try_from(x - s).unwrap_or(u16::MAX),
                            height: 1,
                        });
                        start = None;
                    }
                    _ => {}
                }
            }
        }
        let _ = self.conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::BOUNDING,
            x11rb::protocol::xproto::ClipOrdering::YX_SORTED,
            self.win,
            0,
            0,
            &rects,
        );
    }

    /// Premultiplied RGBA to the server's 32 bpp `ZPixmap` layout.
    fn convert(&mut self, frame: &Pixmap) {
        self.buf.clear();
        self.buf.reserve(frame.data().len());
        for px in frame.data().as_chunks::<4>().0 {
            let [r, g, b, a] = *px;
            let a = if self.argb { a } else { 0xff };
            if self.msb_first {
                self.buf.extend_from_slice(&[a, r, g, b]);
            } else {
                self.buf.extend_from_slice(&[b, g, r, a]);
            }
        }
    }

    fn put(&self, w: u16, h: u16) {
        // Split into bands that fit one request.
        let row = usize::from(w) * 4;
        let max = self
            .conn
            .maximum_request_bytes()
            .saturating_sub(64)
            .max(row);
        let band = (max / row).clamp(1, usize::from(h).max(1));
        for (i, chunk) in self.buf.chunks(band * row).enumerate() {
            let y = i * band;
            let rows = chunk.len() / row;
            let _ = self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.win,
                self.gc,
                w,
                u16::try_from(rows).unwrap_or(h),
                0,
                i16::try_from(y).unwrap_or(0),
                0,
                self.depth,
                chunk,
            );
        }
    }
}

impl Host for X11Host {
    fn scale_at(&self, _at: (f32, f32)) -> f32 {
        self.scale
    }

    fn label(&self, text: &str, scale: f32) -> Option<Label> {
        label(text, scale)
    }

    fn present(&mut self, frame: &Pixmap, at: (i32, i32)) {
        let (Ok(w), Ok(h)) = (u16::try_from(frame.width()), u16::try_from(frame.height())) else {
            return;
        };
        if (w, h) != self.size || at != self.pos {
            let aux = ConfigureWindowAux::new()
                .x(at.0)
                .y(at.1)
                .width(u32::from(w))
                .height(u32::from(h));
            let _ = self.conn.configure_window(self.win, &aux);
            self.size = (w, h);
            self.pos = at;
        }
        if !self.argb {
            self.shape_from_alpha(frame);
        }
        if !self.visible {
            let _ = self.conn.map_window(self.win);
            self.visible = true;
        }
        self.convert(frame);
        self.put(w, h);
        let _ = self.conn.flush();
    }

    fn hide(&mut self) {
        if self.visible {
            let _ = self.conn.unmap_window(self.win);
            let _ = self.conn.flush();
            self.visible = false;
        }
    }

    fn keep_on_top(&mut self) {
        if self.visible {
            let aux = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
            let _ = self.conn.configure_window(self.win, &aux);
            let _ = self.conn.flush();
        }
    }

    fn set_in_captures(&mut self, on: bool) {
        self.in_captures = on;
        let id = if on { 0 } else { self.win };
        WINDOW.store(id, Ordering::SeqCst);
    }

    fn pump(&mut self) -> bool {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(_)) => {}
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    }
}

impl Drop for X11Host {
    fn drop(&mut self) {
        WINDOW.store(0, Ordering::SeqCst);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}
