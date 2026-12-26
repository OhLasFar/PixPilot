//! The local consent shell on macOS, with the same contract as on the
//! other platforms:
//! - the always-on-top pink banner while armed: click to stop,
//!   right-click to move it to the other corner.
//! - the Ctrl+Option+F10 global emergency stop (a Carbon hot key: it
//!   needs no permission and works whichever app is in front).
//! - the agent cursor (`crate::cursor`), hidden when consent ends.
//! - `PixPilot arm | stop | state | quit`, the control contract.
//!
//! The process runs as an accessory app (no Dock icon) and pumps the
//! AppKit event loop on the main thread itself. Roles use `flock` lock
//! files in `session_dir()` like on Linux.
//!
//! SAFETY (whole module): the Carbon declarations match the public
//! HIToolbox headers; the hot-key callback only stores an atomic flag.

#![allow(unsafe_code, clippy::doc_markdown)]

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSEventMask, NSEventType, NSImageView, NSWindow,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode};

use crate::session::{GrantScope, SessionManager, session_dir};
use crate::state::Shared;

const RESIDENT_LOCK: &str = "resident.lock";
const HOTKEY_LOCK: &str = "hotkey.lock";
const FX_LOCK: &str = "fx.lock";
const QUIT_REQUEST: &str = "quit.request";
const REQUEST_TTL: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(400);
/// Event wait per loop turn (keeps the cursor animation smooth).
const TICK: f64 = 0.008;
const PINK: [u8; 3] = [0xff, 0x2e, 0x88];
const INK: [u8; 3] = [0x1f, 0x00, 0x11];

/// How this process should surface the UI (same as on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// `PixPilot`: emergency stop + banner, single instance.
    Resident,
    /// `PixPilot mcp`: banner + hotkey + cursor for one agent.
    Agent,
}

// ---- lock files ------------------------------------------------------------

fn lock_path(name: &str) -> PathBuf {
    session_dir().join(name)
}

fn take_lock(name: &str) -> Option<File> {
    let _ = std::fs::create_dir_all(session_dir());
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(name))
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

fn lock_held(name: &str) -> bool {
    let Ok(file) = OpenOptions::new().write(true).open(lock_path(name)) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(_) => true,
    }
}

fn take_request(name: &str) -> bool {
    let path = session_dir().join(name);
    let fresh = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age <= REQUEST_TTL);
    std::fs::remove_file(&path).is_ok() && fresh
}

// ---- one-shot commands -------------------------------------------------------

/// `PixPilot arm`: grant desktop consent, only while some interactive
/// `PixPilot` holds the emergency stop.
pub fn arm_cli() -> i32 {
    if !lock_held(HOTKEY_LOCK) {
        eprintln!(
            "PixPilot: no interactive PixPilot is running; the emergency stop is not registered"
        );
        return 1;
    }
    let mut session = SessionManager::new();
    if session.grant(&GrantScope::Desktop, None, Instant::now()) {
        0
    } else {
        eprintln!("PixPilot: could not write the consent state");
        1
    }
}

/// `PixPilot stop`: revoke consent. Idempotent.
pub fn stop_cli() -> i32 {
    let _ = SessionManager::new().revoke();
    0
}

/// `PixPilot state`: one JSON line on stdout.
pub fn state_cli() -> i32 {
    let session = SessionManager::new();
    println!(
        "{{\"running\":{},\"armed\":{},\"hotkey\":{},\"bypass_all\":{},\"version\":\"{}\"}}",
        lock_held(RESIDENT_LOCK),
        session.authorized(Instant::now()).is_some(),
        lock_held(HOTKEY_LOCK),
        crate::config::Config::load().bypass_all,
        env!("CARGO_PKG_VERSION"),
    );
    0
}

/// `true` while some PixPilot process holds the emergency stop; the
/// headless `mcp` worker checks it for `bypass_all`.
#[must_use]
pub fn emergency_stop_held() -> bool {
    lock_held(HOTKEY_LOCK)
}

/// `PixPilot quit`: revoke and ask the resident to exit.
pub fn quit_cli() -> i32 {
    let _ = SessionManager::new().revoke();
    if lock_held(RESIDENT_LOCK) {
        let _ = std::fs::write(session_dir().join(QUIT_REQUEST), b"");
    }
    0
}

/// The UI loop polls shared state on its own; nothing to wake.
pub fn notify_ui(_sh: &Shared) {}

/// Ask the process to exit (MCP client disconnected).
pub fn request_quit(sh: &Shared) {
    sh.quit.store(true, Ordering::SeqCst);
}

// ---- Carbon hot key ------------------------------------------------------------

#[repr(C)]
struct EventTypeSpec {
    class: u32,
    kind: u32,
}

#[repr(C)]
struct EventHotKeyId {
    signature: u32,
    id: u32,
}

type Handler = extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> *mut c_void;
    fn InstallEventHandler(
        target: *mut c_void,
        handler: Handler,
        count: u32,
        types: *const EventTypeSpec,
        user_data: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn RegisterEventHotKey(
        key_code: u32,
        modifiers: u32,
        id: EventHotKeyId,
        target: *mut c_void,
        options: u32,
        out: *mut *mut c_void,
    ) -> i32;
    fn UnregisterEventHotKey(hot_key: *mut c_void) -> i32;
}

/// `'keyb'`, `kEventHotKeyPressed`.
const K_EVENT_CLASS_KEYBOARD: u32 = 0x6b65_7962;
const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
const CONTROL_KEY: u32 = 0x1000;
const OPTION_KEY: u32 = 0x0800;
const KVK_F10: u32 = 0x6D;

static HOTKEY_FIRED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_hotkey(_call: *mut c_void, _event: *mut c_void, _data: *mut c_void) -> i32 {
    HOTKEY_FIRED.store(true, Ordering::SeqCst);
    0
}

/// Register Ctrl+Option+F10 for the whole session. Returns the hot-key
/// reference to unregister on exit.
fn register_hotkey() -> Option<usize> {
    let spec = EventTypeSpec {
        class: K_EVENT_CLASS_KEYBOARD,
        kind: K_EVENT_HOT_KEY_PRESSED,
    };
    let mut handler = std::ptr::null_mut();
    let mut hot_key = std::ptr::null_mut();
    // SAFETY: valid pointers to locals; the callback is a plain function
    // that lives for the whole process.
    unsafe {
        let target = GetApplicationEventTarget();
        if InstallEventHandler(
            target,
            on_hotkey,
            1,
            &raw const spec,
            std::ptr::null_mut(),
            &raw mut handler,
        ) != 0
        {
            return None;
        }
        let id = EventHotKeyId {
            signature: 0x5050_494c, // 'PPIL'
            id: 1,
        };
        if RegisterEventHotKey(
            KVK_F10,
            CONTROL_KEY | OPTION_KEY,
            id,
            target,
            0,
            &raw mut hot_key,
        ) != 0
            || hot_key.is_null()
        {
            return None;
        }
    }
    Some(hot_key as usize)
}

fn unregister_hotkey(hot_key: usize) {
    // SAFETY: a reference returned by RegisterEventHotKey.
    unsafe {
        let _ = UnregisterEventHotKey(hot_key as *mut c_void);
    }
}

// ---- entry point -------------------------------------------------------------

/// Run the UI on the main thread until quit. Returns the exit code.
pub fn run(shared: &Arc<Shared>, mode: Mode) -> i32 {
    let _resident = if mode == Mode::Resident {
        let Some(lock) = take_lock(RESIDENT_LOCK) else {
            eprintln!("PixPilot: already running");
            return 0;
        };
        Some(lock)
    } else {
        None
    };
    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("PixPilot: the macOS interface must run on the main thread");
        return 1;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();

    let mut ui = Ui {
        shared: Arc::clone(shared),
        mode,
        mtm,
        hotkey: None,
        fx: None,
        banner: None,
        side_left: false,
    };
    if shared.interactive
        && let Some(lock) = take_lock(HOTKEY_LOCK)
    {
        match register_hotkey() {
            Some(h) => ui.hotkey = Some((h, lock)),
            None => eprintln!("PixPilot: cannot register the emergency stop Ctrl+Option+F10"),
        }
    }
    let ok = ui.hotkey.is_some() || lock_held(HOTKEY_LOCK);
    shared.hotkey_ok.store(ok, Ordering::SeqCst);
    if shared.interactive && !ok {
        eprintln!("PixPilot: no emergency stop is registered; consent will be refused");
    }
    // `bypass_all` (config.json): arm once at start, no manual step.
    crate::state::auto_arm(shared, ok);
    ui.run(&app);
    0
}

struct Ui {
    shared: Arc<Shared>,
    mode: Mode,
    mtm: MainThreadMarker,
    hotkey: Option<(usize, File)>,
    fx: Option<File>,
    banner: Option<(Retained<NSWindow>, Retained<NSImageView>)>,
    side_left: bool,
}

impl Ui {
    fn run(&mut self, app: &NSApplication) {
        let mut last_poll = Instant::now()
            .checked_sub(POLL)
            .unwrap_or_else(Instant::now);
        loop {
            self.pump(app);
            crate::cursor::main_thread_tick(self.mtm);
            if HOTKEY_FIRED.swap(false, Ordering::SeqCst) && self.revoke_now() {
                eprintln!("PixPilot: input control stopped by Ctrl+Option+F10");
            }
            if self.shared.quit.load(Ordering::SeqCst) {
                break;
            }
            if last_poll.elapsed() >= POLL {
                last_poll = Instant::now();
                if take_request(QUIT_REQUEST) && self.mode == Mode::Resident {
                    break;
                }
                self.refresh();
            }
        }
        self.teardown();
    }

    /// Dispatch pending AppKit events, waiting at most one tick.
    fn pump(&mut self, app: &NSApplication) {
        let mut wait = NSDate::dateWithTimeIntervalSinceNow(TICK);
        // SAFETY: NSDefaultRunLoopMode is a valid run loop mode constant.
        let mode = unsafe { NSDefaultRunLoopMode };
        while let Some(ev) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&wait),
            mode,
            true,
        ) {
            let on_banner = self
                .banner
                .as_ref()
                .zip(ev.window(self.mtm))
                .is_some_and(|((b, _), w)| std::ptr::eq(&raw const **b, &raw const *w));
            if on_banner {
                match ev.r#type() {
                    NSEventType::LeftMouseUp => {
                        if self.revoke_now() {
                            eprintln!("PixPilot: input control stopped from the indicator");
                        }
                    }
                    NSEventType::RightMouseUp => {
                        self.side_left = !self.side_left;
                        self.place_banner();
                    }
                    _ => {}
                }
            }
            app.sendEvent(&ev);
            wait = NSDate::dateWithTimeIntervalSinceNow(0.0);
        }
    }

    fn armed(&self) -> bool {
        self.shared
            .session
            .lock()
            .is_ok_and(|s| s.authorized(Instant::now()).is_some())
    }

    fn revoke_now(&mut self) -> bool {
        let changed = self.shared.session.lock().is_ok_and(|mut s| s.revoke());
        self.refresh();
        changed
    }

    fn refresh(&mut self) {
        let ok = self.hotkey.is_some() || lock_held(HOTKEY_LOCK);
        self.shared.hotkey_ok.store(ok, Ordering::SeqCst);
        if !self.armed() {
            crate::cursor::hide();
            self.fx = None;
            if let Some((b, _)) = &self.banner {
                b.orderOut(None);
            }
            return;
        }
        if self.fx.is_none() {
            self.fx = take_lock(FX_LOCK);
        }
        if self.fx.is_some() {
            if self.banner.is_none() {
                self.banner = Some(crate::macos::ui::window(self.mtm, false));
            }
            self.place_banner();
        }
    }

    fn place_banner(&self) {
        let Some((win, view)) = &self.banner else {
            return;
        };
        let scale = crate::macos::ui::scale(self.mtm);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let (w, h) = ((560.0 * scale) as u32, (34.0 * scale) as u32);
        #[allow(clippy::cast_possible_truncation)]
        let rgba = banner_pixels(w, h, scale as f32);
        let display = crate::macos::cg::displays()
            .into_iter()
            .find(|(_, r)| r.0 == 0 && r.1 == 0)
            .map_or((0, 0, 1440, 900), |(_, r)| r);
        let margin = 12.0;
        let width = f64::from(w) / scale;
        let x = if self.side_left {
            f64::from(display.0) + margin
        } else {
            f64::from(display.0 + display.2) - width - margin
        };
        // Below the menu bar.
        let y = f64::from(display.1) + 30.0 + margin;
        crate::macos::ui::show(win, view, &rgba, w, h, scale, (x, y));
    }

    fn teardown(&mut self) {
        if self.mode == Mode::Resident {
            let _ = self.shared.session.lock().map(|mut s| s.revoke());
        }
        if let Some((b, _)) = self.banner.take() {
            b.orderOut(None);
        }
        crate::cursor::shutdown();
        crate::cursor::main_thread_tick(self.mtm);
        if let Some((h, _lock)) = self.hotkey.take() {
            unregister_hotkey(h);
        }
        self.fx = None;
        crate::state::drain_actions(&self.shared);
    }
}

/// The banner image: pink strip with dark centered text, RGBA.
fn banner_pixels(w: u32, h: u32, scale: f32) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let text = if french() {
        "PixPilot Bureau | Clic pour arr\u{ea}ter (Ctrl+Option+F10) | Clic droit pour d\u{e9}placer"
    } else {
        "PixPilot Desktop | Click to stop (Ctrl+Option+F10) | Right-click to move"
    };
    let mut rgb = vec![PINK; w * h];
    if let Some(l) = crate::raster::label(text, 13.0 * scale) {
        let (lw, lh) = (l.width as usize, l.height as usize);
        let (ox, oy) = (w.saturating_sub(lw) / 2, h.saturating_sub(lh) / 2);
        for y in 0..lh.min(h) {
            for x in 0..lw.min(w.saturating_sub(ox)) {
                let a = u16::from(l.coverage[y * lw + x]);
                let px = &mut rgb[(oy + y) * w + ox + x];
                for c in 0..3 {
                    let mixed = (u16::from(INK[c]) * a + u16::from(px[c]) * (255 - a)) / 255;
                    px[c] = u8::try_from(mixed).unwrap_or(u8::MAX);
                }
            }
        }
    }
    rgb.into_iter()
        .flat_map(|[r, g, b]| [r, g, b, 255])
        .collect()
}

fn french() -> bool {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
        .is_some_and(|l| l.starts_with("fr"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_is_opaque_pink_rgba() {
        let px = banner_pixels(4, 2, 1.0);
        assert_eq!(px.len(), 4 * 2 * 4);
        assert_eq!(&px[0..4], &[PINK[0], PINK[1], PINK[2], 255]);
    }
}
