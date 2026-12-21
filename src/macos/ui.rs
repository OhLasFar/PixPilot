//! AppKit helpers for the two PixPilot surfaces on macOS, the banner and
//! the agent cursor: borderless always-on-top windows that show one
//! image, placed in CoreGraphics global points (top-left origin).
//! Everything here runs on the main thread (`MainThreadMarker`).
//!
//! SAFETY (whole module): AppKit objects are created and used on the main
//! thread only; the pixel buffer is copied into a `CFData` before the
//! `CGImage` is built.

#![allow(clippy::doc_markdown)]
#![allow(unsafe_code)]

use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSImage, NSImageScaling, NSImageView, NSScreen, NSWindow,
    NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_core_foundation::{CFData, CGFloat, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGDisplayBounds, CGImage,
    CGImageAlphaInfo, CGMainDisplayID,
};

/// Above the menu bar and full-screen apps.
const LEVEL: isize = 1000;

/// Backing scale of the main screen (2.0 on Retina).
#[must_use]
pub fn scale(mtm: MainThreadMarker) -> f64 {
    NSScreen::mainScreen(mtm).map_or(1.0, |s| s.backingScaleFactor())
}

/// A borderless, shadowless, transparent window on every Space.
pub fn window(
    mtm: MainThreadMarker,
    click_through: bool,
) -> (Retained<NSWindow>, Retained<NSImageView>) {
    let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 1.0));
    // SAFETY: main thread; a plain borderless window.
    let win = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: we keep our own strong reference; closing never frees it.
    unsafe { win.setReleasedWhenClosed(false) };
    win.setOpaque(false);
    win.setHasShadow(false);
    win.setBackgroundColor(Some(&NSColor::clearColor()));
    win.setLevel(LEVEL);
    win.setIgnoresMouseEvents(click_through);
    win.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    let view = NSImageView::new(mtm);
    view.setImageScaling(NSImageScaling::ScaleAxesIndependently);
    win.setContentView(Some(&view));
    (win, view)
}

/// Keep the window out of (or in) screen captures.
pub fn set_in_captures(win: &NSWindow, on: bool) {
    win.setSharingType(if on {
        NSWindowSharingType::ReadOnly
    } else {
        NSWindowSharingType::None
    });
}

/// Show `rgba` (premultiplied, `w` x `h` device pixels at `scale`) with
/// its top-left at the global point `at`.
pub fn show(
    win: &NSWindow,
    view: &NSImageView,
    rgba: &[u8],
    w: u32,
    h: u32,
    scale: f64,
    at: (f64, f64),
) {
    let Some(image) = ns_image(rgba, w, h, scale) else {
        return;
    };
    view.setImage(Some(&image));
    let size = CGSize::new(f64::from(w) / scale, f64::from(h) / scale);
    // AppKit's origin is the bottom-left of the main display.
    let main_h = CGDisplayBounds(CGMainDisplayID()).size.height;
    let origin = CGPoint::new(at.0, main_h - at.1 - size.height);
    win.setFrame_display(CGRect::new(origin, size), true);
    win.orderFrontRegardless();
}

fn ns_image(rgba: &[u8], w: u32, h: u32, scale: f64) -> Option<Retained<NSImage>> {
    let (wu, hu) = (w as usize, h as usize);
    if rgba.len() != wu * hu * 4 || wu == 0 || hu == 0 {
        return None;
    }
    // SAFETY: `rgba` is valid for its length; CFData copies it.
    let data = unsafe { CFData::new(None, rgba.as_ptr(), rgba.len().try_into().ok()?) }?;
    let provider = CGDataProvider::with_cf_data(Some(&data))?;
    let space = CGColorSpace::new_device_rgb()?;
    // RGBA bytes in memory order, premultiplied.
    let info = CGBitmapInfo(CGImageAlphaInfo::PremultipliedLast.0);
    // SAFETY: dimensions match the buffer; no decode array.
    let image = unsafe {
        CGImage::new(
            wu,
            hu,
            8,
            32,
            wu * 4,
            Some(&space),
            info,
            Some(&provider),
            std::ptr::null::<CGFloat>(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }?;
    let size = CGSize::new(f64::from(w) / scale, f64::from(h) / scale);
    Some(NSImage::initWithCGImage_size(
        NSImage::alloc(),
        &image,
        size,
    ))
}
