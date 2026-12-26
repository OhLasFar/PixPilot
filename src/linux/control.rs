//! The local consent shell on Linux (X11), with the same contract as on
//! Windows:
//! - the always-on-top pink banner while armed: click to stop,
//!   right-click to move it to the other corner.
//! - the Ctrl+Alt+F10 global emergency stop (`XGrabKey` on the root).
//! - the agent cursor (`crate::cursor`), hidden when consent ends.
//! - `PixPilot arm | stop | state | quit`, the control contract.
//!
//! Single-instance roles use `flock` lock files in `session_dir()`
//! instead of named mutexes: `resident.lock`, `hotkey.lock` (whoever
//! holds the emergency stop) and `fx.lock` (whoever draws the banner).
//! A lock dies with its process, so a crash never leaves a stale role.
//!
//! There is no tray icon or control window on Linux yet: arming goes
//! through `PixPilot arm` (or `PixTray`'s Extensions page), or happens
//! automatically at start when `config.json` sets `bypass_all`
//! ([`crate::state::auto_arm`]; the hotkey check still applies).

#![allow(clippy::doc_markdown)]

use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    ButtonIndex, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask,
    GrabMode, ImageFormat, ImageOrder, ModMask, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::linux::x11;
use crate::session::{GrantScope, SessionManager, session_dir};
use crate::state::Shared;

const RESIDENT_LOCK: &str = "resident.lock";
const HOTKEY_LOCK: &str = "hotkey.lock";
const FX_LOCK: &str = "fx.lock";
const QUIT_REQUEST: &str = "quit.request";
const REQUEST_TTL: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(400);
const TICK: Duration = Duration::from_millis(30);
/// F10.
const KEYSYM_F10: u32 = 0xffc7;
/// Electric pink banner, dark text (same as on Windows).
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

/// Take a role: `None` when another process holds it.
fn take_lock(name: &str) -> Option<File> {
    let dir = session_dir();
    let _ = std::fs::create_dir_all(&dir);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(name))
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// Does some process hold this role right now?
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
/// `PixPilot` holds the Ctrl+Alt+F10 emergency stop.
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

// ---- entry point -------------------------------------------------------------

/// Run the UI thread until quit. Returns the process exit code.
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
    let mut ui = match Ui::new(shared, mode) {
        Ok(ui) => ui,
        Err(e) if crate::linux::portal::active() => {
            eprintln!("PixPilot: {e}; running without the banner");
            return run_without_x(shared, mode);
        }
        Err(e) => {
            eprintln!("PixPilot: {e}");
            // Without a display there is no emergency stop here: stay up
            // for the MCP worker (every grant is refused) until it quits.
            // A sibling PixPilot may still hold the stop for `bypass_all`.
            shared
                .hotkey_ok
                .store(lock_held(HOTKEY_LOCK), Ordering::SeqCst);
            crate::state::auto_arm(shared, lock_held(HOTKEY_LOCK));
            while !shared.quit.load(Ordering::SeqCst) {
                std::thread::sleep(POLL);
            }
            return 1;
        }
    };
    ui.run();
    0
}

struct Ui {
    shared: Arc<Shared>,
    mode: Mode,
    conn: RustConnection,
    root: Window,
    hotkey: Option<(u8, File)>,
    /// Wayland: the emergency-stop role, held through the portal
    /// shortcut and the desktop's remote-control indicator.
    portal_stop: Option<File>,
    fx: Option<File>,
    banner: Option<Banner>,
    side_left: bool,
}

struct Banner {
    win: Window,
    gc: u32,
    size: (u16, u16),
    pixels: Vec<u8>,
}

impl Ui {
    fn new(shared: &Arc<Shared>, mode: Mode) -> Result<Self, String> {
        let (conn, root) = x11::connect()?;
        let mut ui = Self {
            shared: Arc::clone(shared),
            mode,
            conn,
            root,
            hotkey: None,
            portal_stop: None,
            fx: None,
            banner: None,
            side_left: false,
        };
        if shared.interactive {
            ui.hotkey = ui.grab_hotkey();
            if crate::linux::portal::active() {
                // XWayland only sees keys sent to X11 windows: the stop
                // key goes through the GlobalShortcuts portal instead.
                if ui.hotkey.is_none() {
                    ui.portal_stop = take_lock(HOTKEY_LOCK);
                }
                if ui.hotkey.is_some() || ui.portal_stop.is_some() {
                    crate::linux::portal::bind_emergency_stop();
                }
            }
        }
        let ok = ui.hotkey.is_some() || ui.portal_stop.is_some() || lock_held(HOTKEY_LOCK);
        shared.hotkey_ok.store(ok, Ordering::SeqCst);
        if shared.interactive && !ok {
            eprintln!(
                "PixPilot: cannot register emergency stop Ctrl+Alt+F10; consent will be refused"
            );
        }
        // `bypass_all` (config.json): arm once at start, no manual step.
        crate::state::auto_arm(shared, ok);
        Ok(ui)
    }

    /// `XGrabKey` Ctrl+Alt+F10 with and without Caps Lock / Num Lock.
    /// Taken only when no sibling holds the emergency stop already.
    fn grab_hotkey(&self) -> Option<(u8, File)> {
        let lock = take_lock(HOTKEY_LOCK)?;
        let code = keycode_for(&self.conn, KEYSYM_F10)?;
        let base = ModMask::CONTROL | ModMask::M1;
        for extra in [
            ModMask::from(0u16),
            ModMask::LOCK,
            ModMask::M2,
            ModMask::LOCK | ModMask::M2,
        ] {
            let ok = self
                .conn
                .grab_key(
                    true,
                    self.root,
                    base | extra,
                    code,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .is_ok_and(|c| c.check().is_ok());
            if !ok {
                // Another client owns the chord: no emergency stop.
                let _ = self.conn.ungrab_key(code, self.root, ModMask::ANY);
                let _ = self.conn.flush();
                return None;
            }
        }
        Some((code, lock))
    }

    fn run(&mut self) {
        let mut last_poll = Instant::now()
            .checked_sub(POLL)
            .unwrap_or_else(Instant::now);
        loop {
            while let Ok(Some(event)) = self.conn.poll_for_event() {
                self.on_event(&event);
            }
            if self.conn.flush().is_err() {
                eprintln!("PixPilot: lost the X11 display");
                self.revoke_now();
                break;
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
            std::thread::sleep(TICK);
        }
        self.teardown();
    }

    fn on_event(&mut self, event: &Event) {
        match event {
            Event::KeyPress(k) if self.hotkey.as_ref().is_some_and(|(c, _)| *c == k.detail) => {
                if self.revoke_now() {
                    eprintln!("PixPilot: input control stopped by Ctrl+Alt+F10");
                }
            }
            Event::ButtonRelease(b) if self.banner.as_ref().is_some_and(|w| w.win == b.event) => {
                if b.detail == u8::from(ButtonIndex::M3) {
                    self.side_left = !self.side_left;
                    self.place_banner();
                } else if self.revoke_now() {
                    eprintln!("PixPilot: input control stopped from the indicator");
                }
            }
            Event::Expose(e) if self.banner.as_ref().is_some_and(|w| w.win == e.window) => {
                self.paint_banner();
            }
            _ => {}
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

    /// Session file -> banner + cursor visibility.
    fn refresh(&mut self) {
        let hotkey_ok =
            self.hotkey.is_some() || self.portal_stop.is_some() || lock_held(HOTKEY_LOCK);
        self.shared.hotkey_ok.store(hotkey_ok, Ordering::SeqCst);
        let armed = self.armed();
        if !armed {
            crate::cursor::hide();
            crate::linux::portal::close_session();
            self.fx = None;
            self.hide_banner();
            return;
        }
        if self.fx.is_none() {
            self.fx = take_lock(FX_LOCK);
        }
        if self.fx.is_some() {
            self.show_banner();
        }
    }

    // ---- banner ----------------------------------------------------------

    fn show_banner(&mut self) {
        if self.banner.is_none() {
            match self.create_banner() {
                Ok(b) => self.banner = Some(b),
                Err(e) => {
                    eprintln!("PixPilot: cannot show the banner: {e}");
                    return;
                }
            }
            self.place_banner();
            if let Some(b) = &self.banner {
                let _ = self.conn.map_window(b.win);
            }
            self.paint_banner();
        }
        if let Some(b) = &self.banner {
            let aux = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
            let _ = self.conn.configure_window(b.win, &aux);
        }
    }

    fn hide_banner(&mut self) {
        if let Some(b) = self.banner.take() {
            let _ = self.conn.destroy_window(b.win);
            let _ = self.conn.free_gc(b.gc);
            let _ = self.conn.flush();
        }
    }

    fn create_banner(&self) -> Result<Banner, String> {
        let e = |e: &dyn std::fmt::Display| e.to_string();
        let scale = x11::scale();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let (w, h) = ((560.0 * scale) as u16, (34.0 * scale) as u16);
        let screen = self
            .conn
            .setup()
            .roots
            .iter()
            .find(|s| s.root == self.root)
            .ok_or("no screen")?;
        let (depth, visual) = (screen.root_depth, screen.root_visual);
        let win = self.conn.generate_id().map_err(|x| e(&x))?;
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0x00ff_2e88)
            .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_RELEASE | EventMask::BUTTON_PRESS);
        self.conn
            .create_window(
                depth,
                win,
                self.root,
                0,
                0,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &aux,
            )
            .map_err(|x| e(&x))?;
        let _ = self.conn.change_property8(
            x11rb::protocol::xproto::PropMode::REPLACE,
            win,
            x11rb::protocol::xproto::AtomEnum::WM_NAME,
            x11rb::protocol::xproto::AtomEnum::STRING,
            b"PixPilot",
        );
        let gc = self.conn.generate_id().map_err(|x| e(&x))?;
        self.conn
            .create_gc(gc, win, &CreateGCAux::new())
            .map_err(|x| e(&x))?;
        let msb = self.conn.setup().image_byte_order == ImageOrder::MSB_FIRST;
        let pixels = banner_pixels(w, h, scale, msb);
        Ok(Banner {
            win,
            gc,
            size: (w, h),
            pixels,
        })
    }

    fn place_banner(&self) {
        let Some(b) = &self.banner else { return };
        let mons = x11::monitors(&self.conn, self.root);
        let (mx, my, mw, _) = mons.first().copied().unwrap_or((0, 0, 1280, 720));
        #[allow(clippy::cast_possible_truncation)]
        let margin = (12.0 * x11::scale()) as i32;
        let w = i32::from(b.size.0);
        let x = if self.side_left {
            mx + margin
        } else {
            mx + mw - w - margin
        };
        // Below a typical top panel.
        let y = my + margin + 28;
        let aux = ConfigureWindowAux::new().x(x).y(y);
        let _ = self.conn.configure_window(b.win, &aux);
        let _ = self.conn.flush();
    }

    fn paint_banner(&self) {
        let Some(b) = &self.banner else { return };
        let depth = self
            .conn
            .setup()
            .roots
            .iter()
            .find(|s| s.root == self.root)
            .map_or(24, |s| s.root_depth);
        let row = usize::from(b.size.0) * 4;
        let max = self
            .conn
            .maximum_request_bytes()
            .saturating_sub(64)
            .max(row);
        let band = (max / row).max(1);
        for (i, chunk) in b.pixels.chunks(band * row).enumerate() {
            let _ = self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                b.win,
                b.gc,
                b.size.0,
                u16::try_from(chunk.len() / row).unwrap_or(0),
                0,
                i16::try_from(i * band).unwrap_or(0),
                0,
                depth,
                chunk,
            );
        }
        let _ = self.conn.flush();
    }

    fn teardown(&mut self) {
        // Closing the resident is a stop; an `mcp` child never revokes
        // the user's grant on exit.
        if self.mode == Mode::Resident {
            let _ = self.shared.session.lock().map(|mut s| s.revoke());
        }
        self.hide_banner();
        crate::cursor::shutdown();
        if let Some((code, _lock)) = self.hotkey.take() {
            let _ = self.conn.ungrab_key(code, self.root, ModMask::ANY);
            let _ = self.conn.flush();
        }
        self.fx = None;
        self.portal_stop = None;
        crate::linux::portal::close_session();
        crate::state::drain_actions(&self.shared);
    }
}

/// Wayland without XWayland: no banner and no X11 cursor, but the same
/// consent loop. The stop goes through the GlobalShortcuts portal, the
/// desktop's remote-control indicator and the `stop` tool.
fn run_without_x(shared: &Arc<Shared>, mode: Mode) -> i32 {
    let stop = if shared.interactive {
        take_lock(HOTKEY_LOCK)
    } else {
        None
    };
    if stop.is_some() {
        crate::linux::portal::bind_emergency_stop();
    }
    // `bypass_all` (config.json): arm once at start, no manual step.
    crate::state::auto_arm(shared, stop.is_some() || lock_held(HOTKEY_LOCK));
    let armed = || {
        shared
            .session
            .lock()
            .is_ok_and(|s| s.authorized(Instant::now()).is_some())
    };
    while !shared.quit.load(Ordering::SeqCst) {
        if take_request(QUIT_REQUEST) && mode == Mode::Resident {
            break;
        }
        shared
            .hotkey_ok
            .store(stop.is_some() || lock_held(HOTKEY_LOCK), Ordering::SeqCst);
        if !armed() {
            crate::cursor::hide();
            crate::linux::portal::close_session();
        }
        std::thread::sleep(POLL);
    }
    if mode == Mode::Resident {
        let _ = shared.session.lock().map(|mut s| s.revoke());
    }
    crate::cursor::shutdown();
    crate::linux::portal::close_session();
    crate::state::drain_actions(shared);
    drop(stop);
    0
}

/// The keycode that types `keysym` (first column), if any.
fn keycode_for(conn: &RustConnection, keysym: u32) -> Option<u8> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = conn
        .get_keyboard_mapping(min, max - min + 1)
        .ok()?
        .reply()
        .ok()?;
    let per = usize::from(map.keysyms_per_keycode).max(1);
    map.keysyms
        .chunks(per)
        .position(|row| row.contains(&keysym))
        .and_then(|i| u8::try_from(usize::from(min) + i).ok())
}

/// The banner image: pink strip, dark centered text, 32 bpp `ZPixmap`.
fn banner_pixels(w: u16, h: u16, scale: f32, msb_first: bool) -> Vec<u8> {
    let (w, h) = (usize::from(w), usize::from(h));
    let text = if french() {
        "PixPilot Bureau | Clic pour arr\u{ea}ter (Ctrl+Alt+F10) | Clic droit pour d\u{e9}placer"
    } else {
        "PixPilot Desktop | Click to stop (Ctrl+Alt+F10) | Right-click to move"
    };
    let label = x11::label(text, 13.0 * scale);
    let mut rgb = vec![PINK; w * h];
    if let Some(l) = &label {
        let (lw, lh) = (l.width as usize, l.height as usize);
        let ox = w.saturating_sub(lw) / 2;
        let oy = h.saturating_sub(lh) / 2;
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
    let mut out = Vec::with_capacity(w * h * 4);
    for [r, g, b] in rgb {
        if msb_first {
            out.extend_from_slice(&[0, r, g, b]);
        } else {
            out.extend_from_slice(&[b, g, r, 0]);
        }
    }
    out
}

/// French banner text when the locale is French.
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
    fn banner_is_pink_without_a_font() {
        let px = banner_pixels(4, 2, 1.0, false);
        assert_eq!(px.len(), 4 * 2 * 4);
        // Corners never carry text.
        assert_eq!(&px[0..3], &[PINK[2], PINK[1], PINK[0]]);
    }
}
