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
    /// `mcp --headless`: the consent UI never runs; nothing can be granted.
    pub headless: bool,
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
    /// never be granted).
    #[must_use]
    pub fn new(mcp_mode: bool, headless: bool) -> std::sync::Arc<Self> {
        let session = if headless {
            SessionManager::detached()
        } else {
            SessionManager::new()
        };
        Self::with_session(session, mcp_mode, headless)
    }

    /// Shared state over an explicit session file (tests, isolated
    /// profiles).
    #[must_use]
    pub fn with_session(
        session: SessionManager,
        _mcp_mode: bool,
        headless: bool,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            session: Mutex::new(session),
            action_lock: Mutex::new(()),
            connected: AtomicBool::new(false),
            interactive: !headless,
            headless,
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
