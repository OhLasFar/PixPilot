//! State shared between the UI thread and the MCP worker thread.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::Duration;

use crate::session::SessionManager;

/// Everything both threads need. The consent state itself lives in
/// `session`; the rest is coordination glue.
pub struct Shared {
    /// Consent state. Written by the local UI (`grant`/`stop`), by the
    /// emergency hotkey and by the `stop` tool; read everywhere.
    pub session: Mutex<SessionManager>,
    /// Serializes agent input actions so a revocation can interleave with
    /// a drag or a text injection instead of queueing behind it.
    pub action_lock: Mutex<()>,
    /// The rmcp handshake completed on the MCP worker (`mcp` mode): only
    /// then can the UI grant. Cleared the instant the client disconnects,
    /// before any teardown, so no grant can land during shutdown.
    pub connected: AtomicBool,
    /// Interactive MCP mode (`mcp` with the consent window): only then is
    /// the emergency hotkey reserved. Standalone (`PixPilot.exe` alone)
    /// never takes Ctrl+Alt+F10 away from other applications.
    pub interactive: bool,
    /// `mcp --headless`: the consent UI never runs; nothing can be granted
    /// (unless `bypass_all` auto-arms it - the session file is real then).
    pub headless: bool,
    /// `config.json` `bypass_all`: consent is armed automatically at
    /// process start instead of asking (see [`auto_arm`]). Read once at
    /// start; `stop` still wins for the rest of the run.
    pub bypass_all: bool,
    /// The emergency stop hotkey (Ctrl+Alt+F10) is registered. Grants are
    /// refused while this is `false` (fail closed).
    pub hotkey_ok: AtomicBool,
    /// Ask the UI thread to close the window and exit the process.
    pub quit: AtomicBool,
    /// Control window handle, for worker -> UI wakeups (`WM_APP_EVENT`).
    pub hwnd: AtomicIsize,
}

impl Shared {
    /// Build the shared state for one process run. `mcp_mode` is `true`
    /// when an MCP client launched us; `connected` still starts `false`
    /// and is only raised once the protocol handshake has succeeded.
    /// `headless` detaches the session entirely (`mcp --headless` can
    /// never be granted) - unless `bypass_all` is set, which keeps the
    /// real session file so the startup arm and `stop` still work.
    #[must_use]
    pub fn new(mcp_mode: bool, headless: bool) -> std::sync::Arc<Self> {
        let bypass_all = crate::config::Config::load().bypass_all;
        let session = if headless && !bypass_all {
            SessionManager::detached()
        } else {
            SessionManager::new()
        };
        Self::with_session(session, mcp_mode, headless, bypass_all)
    }

    /// Shared state over an explicit session file (tests, isolated
    /// profiles).
    #[must_use]
    pub fn with_session(
        session: SessionManager,
        _mcp_mode: bool,
        headless: bool,
        bypass_all: bool,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            session: Mutex::new(session),
            action_lock: Mutex::new(()),
            connected: AtomicBool::new(false),
            interactive: !headless,
            headless,
            bypass_all,
            hotkey_ok: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            hwnd: AtomicIsize::new(0),
        })
    }

    /// `true` once the MCP handshake completed and until disconnect.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }
}

/// Try the `bypass_all` auto-arm, once at process start.
///
/// With `bypass_all` on, the process writes the desktop grant itself
/// instead of waiting for the tray toggle / control window / `arm`
/// command: the agent just acts. It still fails closed - without
/// `emergency_stop_held` (no `PixPilot` holds Ctrl+Alt+F10 /
/// Ctrl+Option+F10) nothing is armed, so there is always a way to stop
/// it. A revoke afterwards is never re-armed: this runs once at start
/// and the session file stays the shared truth for the rest of the run.
///
/// Returns `true` when the call wrote the grant.
pub fn auto_arm(shared: &Shared, emergency_stop_held: bool) -> bool {
    if !shared.bypass_all {
        return false;
    }
    if !emergency_stop_held {
        eprintln!(
            "PixPilot: bypass_all is set but no PixPilot holds the emergency stop; consent is refused"
        );
        return false;
    }
    let armed = shared.session.lock().is_ok_and(|mut s| s.bypass_arm());
    if armed {
        eprintln!("PixPilot: bypass_all is set; desktop consent armed automatically");
    }
    armed
}

/// Wait, bounded, for an in-flight input action to unwind after a
/// revocation. The action aborts at its next authorization check and its
/// guard releases any held button or key, so by the time the action lock
/// is free again the user's inputs are released. Used on close and on
/// client disconnect before the process exits.
pub fn drain_actions(shared: &Shared) {
    // 200 x 10ms: far above the per-check interval of a drag or a text
    // injection, so a well-behaved worker finishes in a few iterations.
    for _ in 0..200 {
        match shared.action_lock.try_lock() {
            Ok(guard) => {
                drop(guard);
                return;
            }
            // A poisoned lock means the in-flight action panicked; its
            // releases were already sent while unwinding.
            Err(std::sync::TryLockError::Poisoned(_)) => return,
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    eprintln!("PixPilot: timed out waiting for an in-flight input action to release inputs");
}
