//! File-backed authorization state for agent input sessions.
//!
//! Disabled by default: no file means nothing is authorized. Consent is a
//! single local toggle (tray icon or control window) and is always the
//! same grant: the whole desktop, until the user stops it with
//! Ctrl+Alt+F10, the banner, the tray, the control window or the `stop`
//! tool. There is no timer and no per-window scoping. With `bypass_all`
//! in `config.json` ([`crate::config`]) the process arms the grant itself
//! at start; the stops are unchanged.
//!
//! The grant lives in `session.json` under `%LOCALAPPDATA%\PixPilot` so a
//! resident tray instance and any `mcp` child process see the same truth.
//! A revoked or replaced grant can never revive an action captured by an
//! earlier generation, wherever it was written.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The explicit target of one consent grant. Kept for the tool surface:
/// consent now only ever produces [`GrantScope::Desktop`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantScope {
    /// One exact window id, produced by `input::windows`.
    Window(String),
    /// The whole virtual desktop across all monitors.
    Desktop,
}

impl GrantScope {
    /// Build a window scope from an exact window id.
    #[must_use]
    pub fn window(id: impl Into<String>) -> Self {
        Self::Window(id.into())
    }

    /// The authorized window id, when this is a window grant.
    #[must_use]
    pub fn window_id(&self) -> Option<&str> {
        match self {
            Self::Window(id) => Some(id),
            Self::Desktop => None,
        }
    }

    /// `true` for a whole-desktop grant.
    #[must_use]
    pub fn is_desktop(&self) -> bool {
        matches!(self, Self::Desktop)
    }
}

/// Why a scope is not currently authorized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    /// No consent was ever granted (no session file).
    NotRequested,
    /// Consent was granted for a different scope or window id.
    WrongTarget,
    /// The session's time budget elapsed.
    Expired,
    /// The user stopped or revoked the session.
    Revoked,
}

/// A live authorization: the granted scope, the time left (always `None`
/// now: grants last until stop) and the unique generation of the
/// granting act.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveGrant {
    /// The exact scope the user authorized.
    pub scope: GrantScope,
    /// Time left before the grant expires; `None` means until stop.
    pub remaining: Option<Duration>,
    /// Unique id of this granting act. A stop plus a re-grant produces a
    /// new generation, so a grant captured before scheduling an action
    /// can never be revived by later consent.
    pub generation: u64,
}

/// What `session.json` holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disk {
    /// `{"generation":g,"state":"active"}`
    Active { generation: u64 },
    /// `{"generation":g,"state":"revoked"}`
    Revoked,
}

/// The shared profile directory: `session.json` plus the `*.request`
/// control files a sibling process drops for the resident.
#[must_use]
pub fn session_dir() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    // `~/Library/Application Support`.
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Library").join("Application Support"));
    // `$XDG_STATE_HOME`, else `~/.local/state`.
    #[cfg(not(any(windows, target_os = "macos")))]
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state"))
        });
    base.unwrap_or_else(std::env::temp_dir).join("PixPilot")
}

/// Authorization state shared through the `session.json` file between
/// every `PixPilot` process (resident tray, `mcp` children, tests).
///
/// Only the local UI calls [`Self::grant`]; the agent-facing side can
/// only query or stop. Reads hit the file on every call so a grant made
/// or revoked by another process is honored at the next check.
#[derive(Debug)]
pub struct SessionManager {
    /// `session.json` path; `None` detaches the manager (headless mode or
    /// a missing profile dir): nothing can ever be granted.
    file: Option<PathBuf>,
}

impl SessionManager {
    /// The shared manager on the user's profile session file.
    #[must_use]
    pub fn new() -> Self {
        Self::at(session_dir().join("session.json"))
    }

    /// A manager on an explicit file (tests, isolated profiles).
    #[must_use]
    pub fn at(path: PathBuf) -> Self {
        Self { file: Some(path) }
    }

    /// A manager that grants and authorizes nothing (mcp --headless).
    #[must_use]
    pub fn detached() -> Self {
        Self { file: None }
    }

    /// Read the file. Missing or malformed content means nothing was ever
    /// granted (fail closed).
    fn load(&self) -> Option<Disk> {
        let file = self.file.as_ref()?;
        let text = std::fs::read_to_string(file).ok()?;
        let v = serde_json::from_str::<serde_json::Value>(&text).ok()?;
        let generation = v.get("generation")?.as_u64()?;
        match v.get("state")?.as_str()? {
            "active" => Some(Disk::Active { generation }),
            "revoked" => Some(Disk::Revoked),
            _ => None,
        }
    }

    /// Atomically replace the file (write to a temp file, then rename).
    fn store(&self, disk: Disk) -> bool {
        let Some(file) = self.file.as_ref() else {
            return false;
        };
        let body = match disk {
            Disk::Active { generation } => {
                format!(r#"{{"generation":{generation},"state":"active"}}"#)
            }
            Disk::Revoked => String::from(r#"{"generation":0,"state":"revoked"}"#),
        };
        if let Some(dir) = file.parent()
            && std::fs::create_dir_all(dir).is_err()
        {
            return false;
        }
        let tmp = file.with_extension("json.tmp");
        if std::fs::write(&tmp, &body).is_err() || std::fs::rename(&tmp, file).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        true
    }

    /// A generation unique across processes and granting acts: the unix
    /// millisecond stamp carries this process's id in the low bits, and
    /// two grants in the same millisecond still get distinct values
    /// (a revoke + regrant must never revive a captured grant).
    fn new_generation() -> u64 {
        static LAST: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX >> 8));
        let pid = u8::try_from(std::process::id() & 0xFF).unwrap_or(0);
        let stamp = (ms << 8) | u64::from(pid);
        let mut last = LAST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Bump by 256 so the pid stays in the low bits.
        let generation = stamp.max(last.saturating_add(256));
        *last = generation;
        generation
    }

    /// Grant consent to the whole desktop, until stopped.
    ///
    /// Returns `false` for anything else: a window scope or a timed grant
    /// is no longer grantable (consent is always unlimited), and on I/O
    /// failure: fail closed.
    pub fn grant(&mut self, scope: &GrantScope, ttl: Option<Duration>, _now: Instant) -> bool {
        if !scope.is_desktop() || ttl.is_some() {
            return false;
        }
        self.store(Disk::Active {
            generation: Self::new_generation(),
        })
    }

    /// Stop or revoke the session immediately. Returns `false` if nothing
    /// was active.
    pub fn revoke(&mut self) -> bool {
        if matches!(self.load(), Some(Disk::Active { .. })) {
            return self.store(Disk::Revoked);
        }
        false
    }

    /// The `bypass_all` startup arm: write the desktop grant with no
    /// manual step. A live grant is kept as is (a second `PixPilot` must
    /// not churn the generation other processes captured); a revoked or
    /// absent file is armed: a revoke ends the run that wrote it and a
    /// process start is a new run.
    ///
    /// Call once at process start only - calling it after a `stop` in
    /// the same run would re-arm over the user's stop. Returns `false`
    /// when a grant was already live or the write failed (a detached
    /// manager can never arm).
    pub fn bypass_arm(&mut self) -> bool {
        if self.authorized(Instant::now()).is_some() {
            return false;
        }
        self.store(Disk::Active {
            generation: Self::new_generation(),
        })
    }

    /// Check whether `scope` is currently authorized.
    ///
    /// # Errors
    /// Returns the [`Denial`] explaining why the scope is not authorized;
    /// on success returns `None` (grants never expire).
    pub fn check(&self, scope: &GrantScope, _now: Instant) -> Result<Option<Duration>, Denial> {
        match self.load() {
            None => Err(Denial::NotRequested),
            Some(Disk::Revoked) => Err(Denial::Revoked),
            Some(Disk::Active { .. }) => {
                if scope.is_desktop() {
                    Ok(None)
                } else {
                    Err(Denial::WrongTarget)
                }
            }
        }
    }

    /// The live grant (always desktop + indefinite), if the file is armed.
    #[must_use]
    pub fn authorized(&self, _now: Instant) -> Option<ActiveGrant> {
        match self.load() {
            Some(Disk::Active { generation }) => Some(ActiveGrant {
                scope: GrantScope::Desktop,
                remaining: None,
                generation,
            }),
            _ => None,
        }
    }

    /// `true` while the exact granting act `generation` is still active.
    ///
    /// A revoke or a later grant (even to the same target) makes
    /// `generation` stale, in any process.
    #[must_use]
    pub fn is_live(&self, generation: u64, _now: Instant) -> bool {
        matches!(self.load(), Some(Disk::Active { generation: g }) if g == generation)
    }

    /// `true` if `scope` is currently authorized.
    #[must_use]
    pub fn is_authorized(&self, scope: &GrantScope, now: Instant) -> bool {
        self.check(scope, now).is_ok()
    }

    /// `true` if the exact window id is currently authorized. Window
    /// grants no longer exist, so this is always `false`.
    #[must_use]
    pub fn is_authorized_window(&self, window_id: &str, now: Instant) -> bool {
        self.is_authorized(&GrantScope::window(window_id), now)
    }

    /// `true` if the whole desktop is currently authorized.
    #[must_use]
    pub fn is_desktop_authorized(&self, now: Instant) -> bool {
        self.is_authorized(&GrantScope::Desktop, now)
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn mgr(tag: &str) -> (SessionManager, PathBuf) {
        let dir = std::env::temp_dir()
            .join("pixpilot-session-test")
            .join(format!("{}-{}", tag, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        (SessionManager::at(dir.join("session.json")), dir)
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disabled_by_default() {
        let (m, dir) = mgr("idle");
        assert_eq!(
            m.check(&GrantScope::Desktop, Instant::now()),
            Err(Denial::NotRequested)
        );
        assert!(m.authorized(Instant::now()).is_none());
        cleanup(&dir);
    }

    #[test]
    fn detached_never_grants() {
        let mut m = SessionManager::detached();
        assert!(!m.grant(&GrantScope::Desktop, None, Instant::now()));
        assert!(m.authorized(Instant::now()).is_none());
        assert!(!m.revoke());
    }

    #[test]
    fn desktop_grant_is_indefinite() {
        let (mut m, dir) = mgr("desk");
        assert!(m.grant(&GrantScope::Desktop, None, Instant::now()));
        assert!(m.is_desktop_authorized(Instant::now()));
        assert_eq!(m.check(&GrantScope::Desktop, Instant::now()), Ok(None));
        let g = m.authorized(Instant::now()).unwrap();
        assert_eq!(g.scope, GrantScope::Desktop);
        assert_eq!(g.remaining, None);
        cleanup(&dir);
    }

    #[test]
    fn window_scope_is_no_longer_grantable() {
        let (mut m, dir) = mgr("win");
        assert!(!m.grant(&GrantScope::window("0x1"), None, Instant::now()));
        assert!(!m.grant(
            &GrantScope::Desktop,
            Some(Duration::from_secs(60)),
            Instant::now()
        ));
        assert_eq!(
            m.check(&GrantScope::Desktop, Instant::now()),
            Err(Denial::NotRequested)
        );
        cleanup(&dir);
    }

    #[test]
    fn an_active_grant_denies_window_checks() {
        let (mut m, dir) = mgr("deny-win");
        m.grant(&GrantScope::Desktop, None, Instant::now());
        assert_eq!(
            m.check(&GrantScope::window("0xBEEF"), Instant::now()),
            Err(Denial::WrongTarget)
        );
        assert!(!m.is_authorized_window("0xBEEF", Instant::now()));
        cleanup(&dir);
    }

    #[test]
    fn revocation_stops_the_session() {
        let (mut m, dir) = mgr("revoke");
        m.grant(&GrantScope::Desktop, None, Instant::now());
        assert!(m.revoke());
        assert_eq!(
            m.check(&GrantScope::Desktop, Instant::now()),
            Err(Denial::Revoked)
        );
        assert!(!m.revoke());
        assert!(m.authorized(Instant::now()).is_none());
        cleanup(&dir);
    }

    #[test]
    fn a_second_process_sees_the_same_grant() {
        let (mut a, dir) = mgr("shared");
        let b = SessionManager::at(dir.join("session.json"));
        a.grant(&GrantScope::Desktop, None, Instant::now());
        assert!(b.is_desktop_authorized(Instant::now()));
        assert_eq!(
            b.authorized(Instant::now()).unwrap().generation,
            a.authorized(Instant::now()).unwrap().generation
        );
        cleanup(&dir);
    }

    #[test]
    fn each_grant_gets_a_fresh_generation() {
        let (mut m, dir) = mgr("gen");
        m.grant(&GrantScope::Desktop, None, Instant::now());
        let g1 = m.authorized(Instant::now()).unwrap().generation;
        std::thread::sleep(Duration::from_millis(2));
        m.grant(&GrantScope::Desktop, None, Instant::now());
        let g2 = m.authorized(Instant::now()).unwrap().generation;
        assert_ne!(g1, g2);
        assert!(m.is_live(g2, Instant::now()));
        assert!(!m.is_live(g1, Instant::now()));
        cleanup(&dir);
    }

    #[test]
    fn a_captured_grant_dies_on_revoke_and_regrant() {
        let (mut m, dir) = mgr("stale");
        m.grant(&GrantScope::Desktop, None, Instant::now());
        let captured = m.authorized(Instant::now()).unwrap().generation;
        m.revoke();
        m.grant(&GrantScope::Desktop, None, Instant::now());
        assert!(!m.is_live(captured, Instant::now()));
        assert!(m.is_desktop_authorized(Instant::now()));
        cleanup(&dir);
    }

    #[test]
    fn a_malformed_file_fails_closed() {
        let (m, dir) = mgr("bad");
        std::fs::write(dir.join("session.json"), "{not json").unwrap();
        assert_eq!(
            m.check(&GrantScope::Desktop, Instant::now()),
            Err(Denial::NotRequested)
        );
        cleanup(&dir);
    }

    #[test]
    fn grant_survives_a_partial_write() {
        let (mut m, dir) = mgr("crash");
        m.grant(&GrantScope::Desktop, None, Instant::now());
        // A torn tmp file from a crashed write must not mask the grant.
        std::fs::write(dir.join("session.json.tmp"), "{torn").unwrap();
        assert!(m.is_desktop_authorized(Instant::now()));
        cleanup(&dir);
    }

    #[test]
    fn bypass_arm_grants_the_desktop() {
        let (mut m, dir) = mgr("bypass");
        assert!(m.bypass_arm());
        assert!(m.is_desktop_authorized(Instant::now()));
        let g = m.authorized(Instant::now()).unwrap();
        assert_eq!(g.scope, GrantScope::Desktop);
        assert_eq!(g.remaining, None);
        cleanup(&dir);
    }

    #[test]
    fn bypass_arm_never_churns_a_live_grant() {
        let (mut m, dir) = mgr("bypass-live");
        m.grant(&GrantScope::Desktop, None, Instant::now());
        let g = m.authorized(Instant::now()).unwrap().generation;
        assert!(!m.bypass_arm());
        assert_eq!(m.authorized(Instant::now()).unwrap().generation, g);
        cleanup(&dir);
    }

    #[test]
    fn a_revoke_still_wins_over_bypass() {
        let (mut m, dir) = mgr("bypass-stop");
        m.bypass_arm();
        assert!(m.revoke());
        // Within the run nothing re-arms: bypass_arm is a startup call.
        assert_eq!(
            m.check(&GrantScope::Desktop, Instant::now()),
            Err(Denial::Revoked)
        );
        assert!(m.authorized(Instant::now()).is_none());
        cleanup(&dir);
    }

    #[test]
    fn a_new_start_re_arms_over_a_stale_revoke() {
        let (mut m, dir) = mgr("bypass-restart");
        m.bypass_arm();
        m.revoke();
        // The revoked file ends the run that wrote it; the next process
        // start is a new run and arms again.
        assert!(m.bypass_arm());
        assert!(m.is_desktop_authorized(Instant::now()));
        cleanup(&dir);
    }

    #[test]
    fn a_detached_manager_never_bypass_arms() {
        let mut m = SessionManager::detached();
        assert!(!m.bypass_arm());
        assert!(m.authorized(Instant::now()).is_none());
    }

    #[test]
    fn auto_arm_needs_the_flag_and_the_stop() {
        use crate::state::{self, Shared};
        let dir = std::env::temp_dir()
            .join("pixpilot-session-test")
            .join(format!("auto-arm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // bypass_all off: auto_arm is a no-op even with the stop held.
        let off = Shared::with_session(
            SessionManager::at(dir.join("session.json")),
            true,
            false,
            false,
        );
        assert!(!state::auto_arm(&off, true));
        // bypass_all on but no emergency stop: refused (fail closed).
        let on = Shared::with_session(
            SessionManager::at(dir.join("session.json")),
            true,
            false,
            true,
        );
        assert!(!state::auto_arm(&on, false));
        assert!(
            on.session
                .lock()
                .unwrap()
                .authorized(Instant::now())
                .is_none()
        );
        // Flag + stop held: the startup arm writes the grant.
        assert!(state::auto_arm(&on, true));
        let g = on
            .session
            .lock()
            .unwrap()
            .authorized(Instant::now())
            .unwrap()
            .generation;
        // A second startup-style call keeps the live grant.
        assert!(!state::auto_arm(&on, true));
        assert_eq!(
            on.session
                .lock()
                .unwrap()
                .authorized(Instant::now())
                .unwrap()
                .generation,
            g
        );
        // A stop then wins for the rest of the run.
        on.session.lock().unwrap().revoke();
        assert!(
            !on.session
                .lock()
                .unwrap()
                .is_desktop_authorized(Instant::now())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
