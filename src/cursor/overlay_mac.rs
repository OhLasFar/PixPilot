//! macOS side of the agent cursor. AppKit windows live on the main
//! thread, so the animation thread only hands its latest frame over;
//! the control loop on the main thread calls [`main_thread_tick`] to
//! show it in a click-through window that is kept out of screen
//! captures (`NSWindowSharingNone`).

#![allow(clippy::doc_markdown)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Receiver;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSImageView, NSWindow};
use tiny_skia::Pixmap;

use super::anim::{self, Cmd, Host, Look};
use super::paint::{Label, TIP_PAD};

/// RGBA, size, global point of its top-left, scale.
type Frame = (Vec<u8>, u32, u32, (f64, f64), f64);

/// What the main thread should do next.
#[derive(Default)]
struct Pending {
    /// Latest frame.
    frame: Option<Frame>,
    hide: bool,
    captures: Option<bool>,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
/// Main screen backing scale, as `f32` bits (set by the main thread).
static SCALE: AtomicU32 = AtomicU32::new(0x3f80_0000);

fn with_pending(f: impl FnOnce(&mut Pending)) {
    if let Ok(mut p) = PENDING.lock() {
        f(p.get_or_insert_with(Pending::default));
    }
}

/// Spawn the animation thread.
pub fn spawn(look: Look, rx: Receiver<Cmd>) {
    let _ = std::thread::Builder::new()
        .name("pixpilot-cursor".into())
        .spawn(move || anim::run(look, &rx, &mut MacHost));
}

/// Name-tag label for other surfaces.
pub fn label(text: &str, scale: f32) -> Option<Label> {
    crate::raster::label(text, 12.5 * scale)
}

struct MacHost;

impl Host for MacHost {
    fn scale_at(&self, _at: (f32, f32)) -> f32 {
        f32::from_bits(SCALE.load(Ordering::Relaxed))
    }

    fn label(&self, text: &str, scale: f32) -> Option<Label> {
        label(text, scale)
    }

    fn present(&mut self, frame: &Pixmap, at: (i32, i32)) {
        let scale = self.scale_at((0.0, 0.0));
        // `at` is the tip minus a padding scaled to device pixels; the
        // window is placed in points.
        let pad = f64::from(TIP_PAD) * (f64::from(scale) - 1.0);
        let origin = (f64::from(at.0) + pad, f64::from(at.1) + pad);
        let data = frame.data().to_vec();
        let (w, h) = (frame.width(), frame.height());
        with_pending(|p| {
            p.frame = Some((data, w, h, origin, f64::from(scale)));
            p.hide = false;
        });
    }

    fn hide(&mut self) {
        with_pending(|p| {
            p.frame = None;
            p.hide = true;
        });
    }

    fn keep_on_top(&mut self) {}

    fn set_in_captures(&mut self, on: bool) {
        with_pending(|p| p.captures = Some(on));
    }

    fn pump(&mut self) -> bool {
        true
    }
}

thread_local! {
    static WINDOW: std::cell::RefCell<Option<(Retained<NSWindow>, Retained<NSImageView>)>> =
        const { std::cell::RefCell::new(None) };
}

/// Apply the latest cursor frame (main thread only).
pub fn main_thread_tick(mtm: MainThreadMarker) {
    #[allow(clippy::cast_possible_truncation)]
    let scale = crate::macos::ui::scale(mtm) as f32;
    SCALE.store(scale.to_bits(), Ordering::Relaxed);
    let Some(pending) = PENDING.lock().ok().and_then(|mut p| p.take()) else {
        return;
    };
    WINDOW.with(|cell| {
        let mut slot = cell.borrow_mut();
        let (win, view) = slot.get_or_insert_with(|| {
            let (win, view) = crate::macos::ui::window(mtm, true);
            crate::macos::ui::set_in_captures(&win, false);
            (win, view)
        });
        if let Some(on) = pending.captures {
            crate::macos::ui::set_in_captures(win, on);
        }
        if let Some((rgba, w, h, at, s)) = pending.frame {
            crate::macos::ui::show(win, view, &rgba, w, h, s, at);
        } else if pending.hide {
            win.orderOut(None);
        }
    });
}
