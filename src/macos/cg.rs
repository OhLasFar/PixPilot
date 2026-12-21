//! macOS plumbing for the input and capture backends: CoreGraphics
//! events (the `SendInput` equivalent), displays in global points, the
//! on-screen window list, and the two privacy permissions every remote
//! control tool needs: Accessibility (to post events) and Screen
//! Recording (to capture and to read window titles).
//!
//! SAFETY (whole module): the `extern` declarations match the public
//! ApplicationServices headers; CoreFoundation objects are bridged to
//! their Foundation twins (toll-free bridging) only while retained.

#![allow(unsafe_code, clippy::doc_markdown)]

use std::ffi::c_void;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_core_foundation::{CFArray, CFRetained, CGPoint};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventSource,
    CGEventSourceStateID, CGEventTapLocation, CGEventType, CGGetActiveDisplayList, CGMouseButton,
    CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess, CGScrollEventUnit,
    CGWarpMouseCursorPosition, CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
}

/// `true` when this process may post input events. With `prompt`, macOS
/// shows its "allow in Accessibility settings" dialog the first time.
#[must_use]
pub fn accessibility(prompt: bool) -> bool {
    if !prompt {
        // SAFETY: no arguments, read-only query.
        return unsafe { AXIsProcessTrusted() };
    }
    let key = NSString::from_str("AXTrustedCheckOptionPrompt");
    let yes = NSNumber::new_bool(true);
    let options: Retained<NSDictionary<NSString, NSNumber>> =
        NSDictionary::from_slices(&[&*key], &[&*yes]);
    // SAFETY: NSDictionary is toll-free bridged to CFDictionary and
    // stays retained for the duration of the call.
    unsafe { AXIsProcessTrustedWithOptions(Retained::as_ptr(&options).cast()) }
}

/// `true` when this process may capture the screen; asks once with
/// `prompt`.
#[must_use]
pub fn screen_recording(prompt: bool) -> bool {
    CGPreflightScreenCaptureAccess() || (prompt && CGRequestScreenCaptureAccess())
}

/// Every active display: id and bounds in global points (origin at the
/// top-left of the main display, y down).
#[must_use]
pub fn displays() -> Vec<(CGDirectDisplayID, (i32, i32, i32, i32))> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    // SAFETY: `ids` has room for 16 entries; `count` is a valid out pointer.
    let err = unsafe { CGGetActiveDisplayList(16, ids.as_mut_ptr(), &raw mut count) };
    if err.0 != 0 {
        return Vec::new();
    }
    ids.iter()
        .take(count as usize)
        .map(|&id| {
            let r = CGDisplayBounds(id);
            #[allow(clippy::cast_possible_truncation)]
            let rect = (
                r.origin.x.round() as i32,
                r.origin.y.round() as i32,
                r.size.width.round() as i32,
                r.size.height.round() as i32,
            );
            (id, rect)
        })
        .collect()
}

/// The pointer position in global points.
#[must_use]
pub fn pointer() -> (f64, f64) {
    let ev = CGEvent::new(None);
    let p = CGEvent::location(ev.as_deref());
    (p.x, p.y)
}

/// Put the pointer back without generating an event.
pub fn warp(x: f64, y: f64) {
    let _ = CGWarpMouseCursorPosition(CGPoint { x, y });
}

/// Modifier keys the user holds right now.
#[must_use]
pub fn modifiers_held() -> bool {
    let flags = CGEventSource::flags_state(CGEventSourceStateID::CombinedSessionState);
    flags.intersects(
        CGEventFlags::MaskShift
            | CGEventFlags::MaskControl
            | CGEventFlags::MaskAlternate
            | CGEventFlags::MaskCommand,
    )
}

/// A mouse button the user holds right now.
#[must_use]
pub fn buttons_held() -> bool {
    [
        CGMouseButton::Left,
        CGMouseButton::Right,
        CGMouseButton::Center,
    ]
    .into_iter()
    .any(|b| CGEventSource::button_state(CGEventSourceStateID::CombinedSessionState, b))
}

fn post(ev: Option<CFRetained<CGEvent>>) -> Result<(), String> {
    let ev = ev.ok_or("cannot create the input event")?;
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&ev));
    Ok(())
}

/// A mouse event at a global point. `clicks` sets the click count (2 for
/// the second click of a double click).
pub fn mouse(
    kind: CGEventType,
    x: f64,
    y: f64,
    button: CGMouseButton,
    clicks: i64,
) -> Result<(), String> {
    let ev = CGEvent::new_mouse_event(None, kind, CGPoint { x, y }, button);
    if clicks > 1 {
        CGEvent::set_integer_value_field(ev.as_deref(), CGEventField::MouseEventClickState, clicks);
    }
    post(ev)
}

/// A key press or release by virtual key code, with modifier `flags`.
pub fn key(code: u16, down: bool, flags: CGEventFlags) -> Result<(), String> {
    let ev = CGEvent::new_keyboard_event(None, code, down);
    if !flags.is_empty() {
        CGEvent::set_flags(ev.as_deref(), flags);
    }
    post(ev)
}

/// Type one character (one or two UTF-16 units) independently of the
/// keyboard layout.
pub fn unicode(units: &[u16], down: bool) -> Result<(), String> {
    let ev = CGEvent::new_keyboard_event(None, 0, down);
    // SAFETY: `units` is a live slice of `units.len()` UTF-16 units.
    unsafe {
        CGEvent::keyboard_set_unicode_string(ev.as_deref(), units.len() as _, units.as_ptr());
    }
    post(ev)
}

/// Wheel lines: positive scrolls up.
pub fn scroll(lines: i32) -> Result<(), String> {
    post(CGEvent::new_scroll_wheel_event2(
        None,
        CGScrollEventUnit::Line,
        1,
        lines,
        0,
        0,
    ))
}

/// One on-screen application window.
pub struct WinInfo {
    pub number: u32,
    pub pid: i32,
    pub owner: String,
    pub title: String,
    pub bounds: (i32, i32, i32, i32),
}

fn number(dict: &NSDictionary<NSString, AnyObject>, key: &str) -> Option<f64> {
    let value = dict.objectForKey(&NSString::from_str(key))?;
    value.downcast::<NSNumber>().ok().map(|n| n.as_f64())
}

fn text(dict: &NSDictionary<NSString, AnyObject>, key: &str) -> String {
    dict.objectForKey(&NSString::from_str(key))
        .and_then(|v| v.downcast::<NSString>().ok())
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// Normal-layer windows on screen, front to back.
#[must_use]
pub fn windows() -> Vec<WinInfo> {
    let opts = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(list) = CGWindowListCopyWindowInfo(opts, kCGNullWindowID) else {
        return Vec::new();
    };
    // SAFETY: CFArray of CFDictionary is toll-free bridged to NSArray of
    // NSDictionary; `list` stays retained while `arr` is used.
    let arr: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*CFRetained::as_ptr(&list).as_ptr().cast::<NSArray<_>>() };
    let _: &CFArray = &list;
    let mut out = Vec::new();
    let debug = std::env::var_os("PIXPILOT_DEBUG_WINDOWS").is_some();
    for dict in arr {
        if debug {
            eprintln!(
                "window: layer={:?} pid={:?} owner={:?} name={:?}",
                number(&dict, "kCGWindowLayer"),
                number(&dict, "kCGWindowOwnerPID"),
                text(&dict, "kCGWindowOwnerName"),
                text(&dict, "kCGWindowName"),
            );
        }
        if number(&dict, "kCGWindowLayer") != Some(0.0) {
            continue;
        }
        let Some(bounds) = dict
            .objectForKey(&NSString::from_str("kCGWindowBounds"))
            .and_then(|b| b.downcast::<NSDictionary>().ok())
        else {
            continue;
        };
        // SAFETY: the bounds dictionary maps NSString keys to NSNumbers.
        let bounds: &NSDictionary<NSString, AnyObject> =
            unsafe { &*Retained::as_ptr(&bounds).cast() };
        let get = |k: &str| number(bounds, k).unwrap_or(0.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        out.push(WinInfo {
            number: number(&dict, "kCGWindowNumber").unwrap_or(0.0) as u32,
            pid: number(&dict, "kCGWindowOwnerPID").unwrap_or(0.0) as i32,
            owner: text(&dict, "kCGWindowOwnerName"),
            title: text(&dict, "kCGWindowName"),
            bounds: (
                get("X").round() as i32,
                get("Y").round() as i32,
                get("Width").round() as i32,
                get("Height").round() as i32,
            ),
        });
    }
    out
}
