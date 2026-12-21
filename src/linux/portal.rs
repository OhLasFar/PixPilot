//! Wayland backend through the XDG desktop portals.
//!
//! Wayland has no protocol for global input or capture: the portals
//! (`org.freedesktop.portal.*` over D-Bus, served by GNOME, KDE and most
//! desktops) are the sanctioned path, each behind a system dialog.
//!
//! * Input: a `RemoteDesktop` session (pointer + keyboard) combined with
//!   a `ScreenCast` monitor selection, which gives the stream positions
//!   needed for absolute pointer motion. The PipeWire stream itself is
//!   never opened. Keys go as keysyms: the compositor picks the keycode
//!   and the Shift level, so any character of the layout types.
//!   The session is started at the first action after the user arms
//!   PixPilot (the system asks once, then a restore token in
//!   `session_dir()/portal.token` skips the dialog) and closed as soon
//!   as consent ends. The desktop's own "remote control" indicator
//!   stops it too: its `Closed` signal revokes consent.
//! * Capture: the `Screenshot` portal, non-interactive. The file it
//!   writes is read and deleted.
//! * Emergency stop: a `GlobalShortcuts` binding (Ctrl+Alt+F10 preferred;
//!   the desktop may let the user pick another chord). Activation
//!   revokes consent.
//!
//! Everything async runs on one worker thread with its own tokio
//! runtime; the rest of PixPilot talks to it through blocking calls.

#![allow(clippy::doc_markdown, clippy::default_trait_access)]

use std::path::PathBuf;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ashpd::desktop::PersistMode;
use ashpd::desktop::Session;
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use ashpd::desktop::remote_desktop::{
    Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions,
};
use ashpd::desktop::screencast::{Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::screenshot::Screenshot;
use futures_util::StreamExt as _;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::session::{SessionManager, session_dir};

/// How long an action waits for the user to answer the system dialog.
const START_TIMEOUT: Duration = Duration::from_secs(120);
/// How long one input event or a screenshot may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const TOKEN_FILE: &str = "portal.token";
/// Linux evdev button codes.
pub const BTN_LEFT: i32 = 0x110;
pub const BTN_RIGHT: i32 = 0x111;
pub const BTN_MIDDLE: i32 = 0x112;

/// `true` when PixPilot runs in a Wayland session (or is told to use the
/// portals with `PIXPILOT_BACKEND=portal`).
#[must_use]
pub fn active() -> bool {
    match std::env::var("PIXPILOT_BACKEND").as_deref() {
        Ok("portal") => return true,
        Ok("x11") => return false,
        _ => {}
    }
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

/// One low-level input event, in global logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    Motion(f64, f64),
    Button(i32, bool),
    Key(u32, bool),
    /// Wheel steps: positive scrolls up, like the other backends.
    Scroll(i32),
}

enum Req {
    /// Start the remote session if needed; replies once it is live.
    Ensure,
    Input(Event),
    Screenshot,
    /// Close the remote session (consent ended).
    Close,
    /// Bind the emergency stop shortcut (fire and forget).
    BindStop,
}

enum Reply {
    Done,
    Screen(Vec<u8>),
}

type Job = (Req, Option<SyncSender<Result<Reply, String>>>);

fn worker() -> Result<UnboundedSender<Job>, String> {
    static TX: OnceLock<Mutex<Option<UnboundedSender<Job>>>> = OnceLock::new();
    let slot = TX.get_or_init(|| Mutex::new(None));
    let mut guard = slot
        .lock()
        .map_err(|_| String::from("portal worker unavailable"))?;
    if let Some(tx) = guard.as_ref().filter(|t| !t.is_closed()) {
        return Ok(tx.clone());
    }
    let (tx, rx) = unbounded_channel();
    std::thread::Builder::new()
        .name("pixpilot-portal".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(Worker::new().run(rx)),
                Err(e) => eprintln!("PixPilot: portal runtime: {e}"),
            }
        })
        .map_err(|e| e.to_string())?;
    *guard = Some(tx.clone());
    Ok(tx)
}

/// The worker's queue once it was started (closing never spawns it).
static RUNNING: Mutex<Option<UnboundedSender<Job>>> = Mutex::new(None);

fn worker_running() -> Option<UnboundedSender<Job>> {
    RUNNING.lock().ok().and_then(|g| g.clone())
}

fn call(req: Req, timeout: Duration) -> Result<Reply, String> {
    let tx = worker()?;
    if let Ok(mut r) = RUNNING.lock() {
        *r = Some(tx.clone());
    }
    let (done, wait) = sync_channel(1);
    tx.send((req, Some(done)))
        .map_err(|_| String::from("portal worker stopped"))?;
    wait.recv_timeout(timeout).map_err(|_| {
        String::from(
            "timed out waiting for the desktop portal (answer the system dialog that asks to allow remote control)",
        )
    })?
}

/// Start the remote session if needed (the system may ask the user).
pub fn ensure() -> Result<(), String> {
    call(Req::Ensure, START_TIMEOUT).map(|_| ())
}

/// Send one input event through the live session.
pub fn send(ev: Event) -> Result<(), String> {
    call(Req::Input(ev), CALL_TIMEOUT).map(|_| ())
}

/// A PNG of every monitor, through the Screenshot portal.
pub fn screenshot() -> Result<Vec<u8>, String> {
    match call(Req::Screenshot, CALL_TIMEOUT)? {
        Reply::Screen(png) => Ok(png),
        Reply::Done => Err(String::from("the screenshot portal returned nothing")),
    }
}

/// Consent ended: close the remote session, if any (never blocks).
pub fn close_session() {
    if let Some(tx) = worker_running() {
        let _ = tx.send((Req::Close, None));
    }
}

/// Bind the emergency-stop shortcut (never blocks; the result is logged).
pub fn bind_emergency_stop() {
    match worker() {
        Ok(tx) => {
            if let Ok(mut r) = RUNNING.lock() {
                *r = Some(tx.clone());
            }
            let _ = tx.send((Req::BindStop, None));
        }
        Err(e) => eprintln!("PixPilot: {e}"),
    }
}

// ---- worker ---------------------------------------------------------------------

/// A monitor stream: node id and its logical rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub node: u32,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// The stream holding a global point, and the point relative to it.
#[must_use]
pub fn locate(areas: &[Area], x: f64, y: f64) -> Option<(u32, f64, f64)> {
    areas
        .iter()
        .find(|a| {
            x >= f64::from(a.x)
                && y >= f64::from(a.y)
                && x < f64::from(a.x) + f64::from(a.w)
                && y < f64::from(a.y) + f64::from(a.h)
        })
        .map(|a| (a.node, x - f64::from(a.x), y - f64::from(a.y)))
}

struct Live {
    proxy: RemoteDesktop,
    session: Arc<Session<RemoteDesktop>>,
    areas: Vec<Area>,
    /// Which start this is, so a late `Closed` from an older session is
    /// ignored.
    generation: u64,
}

struct Worker {
    live: Option<Live>,
    generation: u64,
    shortcuts: Option<(GlobalShortcuts, Session<GlobalShortcuts>)>,
    /// `Closed` signals of remote sessions, by generation.
    closed_tx: UnboundedSender<u64>,
    closed_rx: UnboundedReceiver<u64>,
}

type Signal = std::pin::Pin<Box<dyn futures_util::Stream<Item = ()> + Send>>;

impl Worker {
    fn new() -> Self {
        let (closed_tx, closed_rx) = unbounded_channel();
        Self {
            live: None,
            generation: 0,
            shortcuts: None,
            closed_tx,
            closed_rx,
        }
    }

    async fn run(mut self, mut rx: UnboundedReceiver<Job>) {
        let mut activated: Option<Signal> = None;
        loop {
            tokio::select! {
                job = rx.recv() => {
                    let Some((req, reply)) = job else { break };
                    let out = self.handle(req, &mut activated).await;
                    if let Some(r) = reply {
                        let _ = r.send(out);
                    } else if let Err(e) = out {
                        eprintln!("PixPilot: {e}");
                    }
                }
                Some(generation) = self.closed_rx.recv() => {
                    if self.live.as_ref().is_some_and(|l| l.generation == generation) {
                        self.live = None;
                        if SessionManager::new().revoke() {
                            eprintln!("PixPilot: input control stopped from the desktop's remote-control indicator");
                        }
                    }
                }
                Some(()) = next(&mut activated) => {
                    let _ = SessionManager::new().revoke();
                    eprintln!("PixPilot: input control stopped by the emergency shortcut");
                    self.close().await;
                }
            }
        }
        self.close().await;
    }

    async fn handle(&mut self, req: Req, activated: &mut Option<Signal>) -> Result<Reply, String> {
        match req {
            Req::Ensure => {
                if self.live.is_none() {
                    self.generation += 1;
                    let live = start(self.generation).await.map_err(|e| portal_error(&e))?;
                    let session = Arc::clone(&live.session);
                    let tx = self.closed_tx.clone();
                    let generation = live.generation;
                    tokio::spawn(async move {
                        if let Ok(mut closed) = session.receive_closed().await
                            && closed.next().await.is_some()
                        {
                            let _ = tx.send(generation);
                        }
                    });
                    self.live = Some(live);
                }
                Ok(Reply::Done)
            }
            Req::Input(ev) => {
                let live = self
                    .live
                    .as_ref()
                    .ok_or("the remote control session is not running")?;
                match inject(live, ev).await {
                    Ok(()) => {}
                    Err(Fault::Refused(e)) => return Err(e),
                    Err(Fault::Portal(e)) => {
                        // A dead session: start over at the next action.
                        self.close().await;
                        return Err(e);
                    }
                }
                Ok(Reply::Done)
            }
            Req::Screenshot => capture().await.map(Reply::Screen),
            Req::Close => {
                self.close().await;
                Ok(Reply::Done)
            }
            Req::BindStop => {
                if self.shortcuts.is_none() {
                    let (proxy, session, stream) = bind_stop().await.map_err(|e| {
                        format!(
                            "emergency shortcut unavailable ({}); stop from the banner, the stop tool or the desktop's remote-control indicator",
                            portal_error(&e)
                        )
                    })?;
                    *activated = Some(stream);
                    self.shortcuts = Some((proxy, session));
                    eprintln!("PixPilot: emergency stop shortcut bound through the desktop portal");
                }
                Ok(Reply::Done)
            }
        }
    }

    async fn close(&mut self) {
        if let Some(live) = self.live.take() {
            let _ = live.session.close().await;
        }
    }
}

async fn next(s: &mut Option<Signal>) -> Option<()> {
    match s {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

fn portal_error(e: &ashpd::Error) -> String {
    match e {
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => String::from(
            "remote control was refused in the system dialog; arm PixPilot again and allow it",
        ),
        other => format!("desktop portal error: {other}"),
    }
}

fn token_path() -> PathBuf {
    session_dir().join(TOKEN_FILE)
}

fn save_token(token: Option<&str>) {
    let path = token_path();
    match token {
        Some(t) => {
            let _ = std::fs::create_dir_all(session_dir());
            if std::fs::write(&path, t).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

async fn start(generation: u64) -> ashpd::Result<Live> {
    let proxy = RemoteDesktop::new().await?;
    let cast = Screencast::with_connection(proxy.connection().clone()).await?;
    let session = proxy.create_session(Default::default()).await?;
    let token = std::fs::read_to_string(token_path()).ok();
    proxy
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref().map(str::trim)),
        )
        .await?;
    cast.select_sources(
        &session,
        SelectSourcesOptions::default()
            .set_sources(SourceType::MONITOR)
            .set_multiple(true),
    )
    .await?;
    let started = proxy
        .start(&session, None, Default::default())
        .await?
        .response()?;
    save_token(started.restore_token());
    let mut areas = Vec::new();
    let mut next_x = 0;
    for s in started.streams() {
        let (w, h) = s.size().unwrap_or((0, 0));
        // A single stream without a position starts at the origin;
        // further ones are laid out left to right.
        let (x, y) = s.position().unwrap_or((next_x, 0));
        next_x = x + w;
        if w > 0 && h > 0 {
            areas.push(Area {
                node: s.pipe_wire_node_id(),
                x,
                y,
                w,
                h,
            });
        }
    }
    let devices = started.devices();
    if !devices.contains(DeviceType::POINTER) || !devices.contains(DeviceType::KEYBOARD) {
        let _ = session.close().await;
        return Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Other));
    }
    Ok(Live {
        proxy,
        session: Arc::new(session),
        areas,
        generation,
    })
}

/// Why an event was not delivered.
enum Fault {
    /// Our own check refused it (the session is fine).
    Refused(String),
    /// The portal call failed (the session may be gone).
    Portal(String),
}

async fn inject(live: &Live, ev: Event) -> Result<(), Fault> {
    let p = &live.proxy;
    let s = &live.session;
    let state = |down: bool| {
        if down {
            KeyState::Pressed
        } else {
            KeyState::Released
        }
    };
    let res = match ev {
        Event::Motion(x, y) => {
            let (node, rx, ry) = locate(&live.areas, x, y).ok_or_else(|| {
                Fault::Refused(format!("point ({x}, {y}) is not on a shared monitor"))
            })?;
            p.notify_pointer_motion_absolute(s, node, rx, ry, Default::default())
                .await
        }
        Event::Button(code, down) => {
            p.notify_pointer_button(s, code, state(down), Default::default())
                .await
        }
        Event::Key(keysym, down) => {
            let sym = i32::try_from(keysym)
                .map_err(|_| Fault::Refused(format!("bad keysym {keysym:#x}")))?;
            p.notify_keyboard_keysym(s, sym, state(down), Default::default())
                .await
        }
        // Portal axis steps: positive scrolls down.
        Event::Scroll(steps) => {
            p.notify_pointer_axis_discrete(s, Axis::Vertical, -steps, Default::default())
                .await
        }
    };
    res.map_err(|e| Fault::Portal(portal_error(&e)))
}

async fn capture() -> Result<Vec<u8>, String> {
    let shot = Screenshot::request()
        .interactive(false)
        .modal(false)
        .send()
        .await
        .and_then(|r| r.response())
        .map_err(|e| portal_error(&e))?;
    let uri = shot.uri().as_str();
    let path = file_path(uri).ok_or_else(|| format!("unexpected screenshot location {uri}"))?;
    let png = std::fs::read(&path).map_err(|e| format!("cannot read the screenshot: {e}"))?;
    // The portal saved a file for us (often in ~/Pictures): remove it.
    let _ = std::fs::remove_file(&path);
    Ok(png)
}

/// Local path of a `file://` URI (percent-decoded).
#[must_use]
pub fn file_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let path = String::from_utf8(out).ok()?;
    Some(PathBuf::from(path))
}

async fn bind_stop() -> ashpd::Result<(GlobalShortcuts, Session<GlobalShortcuts>, Signal)> {
    let proxy = GlobalShortcuts::new().await?;
    let session = proxy.create_session(Default::default()).await?;
    let stop = NewShortcut::new("emergency-stop", "PixPilot: stop agent input control")
        .preferred_trigger("CTRL+ALT+F10");
    proxy
        .bind_shortcuts(&session, &[stop], None, Default::default())
        .await?
        .response()?;
    let stream = proxy
        .receive_activated()
        .await?
        .filter(|a| std::future::ready(a.shortcut_id() == "emergency-stop"))
        .map(|_| ());
    Ok((proxy, session, Box::pin(stream)))
}

// ---- guarded actions (caller side) ----------------------------------------------

/// Input events with the same guarantees as the other backends: the
/// grant is re-checked before each event, held keys and buttons are
/// released on every exit path.
pub struct Injector<'a> {
    authorized: &'a dyn Fn() -> bool,
    deadline: Instant,
    held: Vec<Event>,
}

impl<'a> Injector<'a> {
    pub fn begin(authorized: &'a dyn Fn() -> bool, budget: Duration) -> Result<Self, String> {
        if !authorized() {
            return Err(String::from("authorization was revoked"));
        }
        // The first action may wait for the user to allow remote control.
        ensure()?;
        Ok(Self {
            authorized,
            deadline: Instant::now() + budget,
            held: Vec::new(),
        })
    }

    pub fn check(&self) -> Result<(), String> {
        if !(self.authorized)() {
            return Err(String::from("authorization was revoked"));
        }
        if Instant::now() >= self.deadline {
            return Err(String::from("action budget elapsed"));
        }
        Ok(())
    }

    pub fn motion(&self, x: i32, y: i32) -> Result<(), String> {
        self.check()?;
        send(Event::Motion(f64::from(x), f64::from(y)))
    }

    pub fn press(&mut self, ev: Event) -> Result<(), String> {
        self.check()?;
        send(ev)?;
        let release = match ev {
            Event::Button(c, _) => Event::Button(c, false),
            Event::Key(k, _) => Event::Key(k, false),
            other => other,
        };
        self.held.push(release);
        Ok(())
    }

    pub fn release_last(&mut self) -> Result<(), String> {
        if let Some(ev) = self.held.pop() {
            send(ev)?;
        }
        Ok(())
    }

    pub fn release_all(&mut self) -> Result<(), String> {
        while !self.held.is_empty() {
            self.release_last()?;
        }
        Ok(())
    }

    pub fn scroll(&self, steps: i32) -> Result<(), String> {
        self.check()?;
        send(Event::Scroll(steps))
    }
}

impl Drop for Injector<'_> {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

/// Integer HiDPI factor between a screenshot and the logical layout.
#[must_use]
pub fn hidpi_factor(image: (u32, u32), logical: (u32, u32)) -> Option<u32> {
    let (iw, ih) = image;
    let (lw, lh) = logical;
    if lw == 0 || lh == 0 || iw <= lw || iw % lw != 0 {
        return None;
    }
    let k = iw / lw;
    (k >= 2 && ih == lh * k).then_some(k)
}

/// Box-filter an RGBA image down by an integer factor `k`.
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn downscale_rgba(rgba: &[u8], w: u32, h: u32, k: u32) -> (Vec<u8>, u32, u32) {
    let (ow, oh) = (w / k, h / k);
    let (w, k) = (w as usize, k as usize);
    let mut out = vec![0u8; ow as usize * oh as usize * 4];
    let n = u32::try_from(k * k).unwrap_or(1);
    for oy in 0..oh as usize {
        for ox in 0..ow as usize {
            let mut acc = [0u32; 4];
            for dy in 0..k {
                for dx in 0..k {
                    let i = ((oy * k + dy) * w + ox * k + dx) * 4;
                    for c in 0..4 {
                        acc[c] += u32::from(rgba[i + c]);
                    }
                }
            }
            let o = (oy * ow as usize + ox) * 4;
            for c in 0..4 {
                out[o + c] = u8::try_from(acc[c] / n).unwrap_or(u8::MAX);
            }
        }
    }
    (out, ow, oh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_map_to_their_monitor_stream() {
        let areas = [
            Area {
                node: 40,
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            Area {
                node: 41,
                x: 1920,
                y: 0,
                w: 1280,
                h: 1024,
            },
        ];
        assert_eq!(locate(&areas, 10.0, 20.0), Some((40, 10.0, 20.0)));
        assert_eq!(locate(&areas, 2000.0, 5.0), Some((41, 80.0, 5.0)));
        assert_eq!(locate(&areas, 3300.0, 5.0), None);
        assert_eq!(locate(&areas, 100.0, 1050.0), Some((40, 100.0, 1050.0)));
        assert_eq!(locate(&areas, 2000.0, 1050.0), None);
    }

    #[test]
    fn file_uris_decode() {
        assert_eq!(
            file_path("file:///home/al/Pictures/Screenshot%20from%202026.png"),
            Some(PathBuf::from("/home/al/Pictures/Screenshot from 2026.png"))
        );
        assert_eq!(
            file_path("file://localhost/tmp/a.png"),
            Some(PathBuf::from("/tmp/a.png"))
        );
        assert_eq!(file_path("https://example.com/a.png"), None);
        assert_eq!(file_path("file:///tmp/bad%zz"), None);
    }

    #[test]
    fn hidpi_screenshots_scale_back_to_logical_pixels() {
        assert_eq!(hidpi_factor((3840, 2160), (1920, 1080)), Some(2));
        assert_eq!(hidpi_factor((1920, 1080), (1920, 1080)), None);
        assert_eq!(hidpi_factor((2880, 1620), (1920, 1080)), None);
        let px = [
            0, 0, 0, 255, 200, 100, 40, 255, 0, 0, 0, 255, 200, 100, 40, 255,
        ];
        let (out, w, h) = downscale_rgba(&px, 2, 2, 2);
        assert_eq!((w, h), (1, 1));
        assert_eq!(out, vec![100, 50, 20, 255]);
    }
}
