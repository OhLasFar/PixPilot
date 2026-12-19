//! `PixPilot`: an optional companion to [PixTray](https://github.com/OhLasFar/pixtray)
//! for explicitly user-authorized agent input control.
//!
//! This prototype contains only the in-memory session authorization model.
//! No real input, network access, persistence, or MCP transport exists yet.

use std::time::{Duration, Instant};

/// Why an authorization request or session is not active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    /// No consent was ever requested.
    NotRequested,
    /// Consent was requested but has not been granted yet.
    Pending,
    /// Consent was requested but the local user declined it.
    Declined,
    /// Consent was granted for a different target than the one queried.
    WrongTarget,
    /// The session's time budget elapsed.
    Expired,
    /// The user stopped or revoked the session.
    Revoked,
}

/// A target the user may authorize, scoped to a single application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Human-readable application identifier (window title or process name).
    pub app: String,
}

/// In-memory authorization state machine.
///
/// Sessions are disabled by default: a fresh manager authorizes nothing.
/// Consent must be requested, then explicitly granted by the local user for a
/// specific [`Target`] and a time budget. Sessions can be stopped or revoked at
/// any time and expire automatically.
#[derive(Debug, Default)]
pub struct SessionManager {
    state: State,
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Idle,
    Pending {
        target: Target,
        ttl: Duration,
    },
    Active {
        target: Target,
        expires_at: Instant,
    },
    Declined,
    Revoked,
}

impl SessionManager {
    /// Create a manager with no authorization (disabled by default).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the local user for consent to control `target` for up to `ttl`.
    /// Overwrites any earlier session state.
    pub fn request_consent(&mut self, target: Target, ttl: Duration) {
        self.state = State::Pending { target, ttl };
    }

    /// Grant the pending request. Returns `false` if nothing was pending or if
    /// the expiry time overflows, in which case the request stays pending
    /// (fail closed: no authorization is granted).
    pub fn grant(&mut self, now: Instant) -> bool {
        if let State::Pending { target, ttl } = &self.state {
            let Some(expires_at) = now.checked_add(*ttl) else {
                return false;
            };
            self.state = State::Active {
                target: target.clone(),
                expires_at,
            };
            return true;
        }
        false
    }

    /// Decline the pending request. Returns `false` if nothing was pending.
    pub fn decline(&mut self) -> bool {
        if matches!(self.state, State::Pending { .. }) {
            self.state = State::Declined;
            return true;
        }
        false
    }

    /// Stop or revoke the session immediately. Returns `false` if nothing was
    /// active or pending.
    pub fn revoke(&mut self) -> bool {
        if matches!(self.state, State::Active { .. } | State::Pending { .. }) {
            self.state = State::Revoked;
            return true;
        }
        false
    }

    /// Check whether `target` is currently authorized.
    ///
    /// # Errors
    /// Returns the [`Denial`] explaining why the target is not authorized.
    pub fn check(&self, target: &Target, now: Instant) -> Result<(), Denial> {
        match &self.state {
            State::Idle => Err(Denial::NotRequested),
            State::Pending { .. } => Err(Denial::Pending),
            State::Declined => Err(Denial::Declined),
            State::Revoked => Err(Denial::Revoked),
            State::Active {
                target: granted,
                expires_at,
            } => {
                if now >= *expires_at {
                    Err(Denial::Expired)
                } else if granted != target {
                    Err(Denial::WrongTarget)
                } else {
                    Ok(())
                }
            }
        }
    }

    /// `true` if `target` is currently authorized.
    #[must_use]
    pub fn is_authorized(&self, target: &Target, now: Instant) -> bool {
        self.check(target, now).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(name: &str) -> Target {
        Target { app: name.into() }
    }

    #[test]
    fn disabled_by_default() {
        let mgr = SessionManager::new();
        assert_eq!(
            mgr.check(&target("notepad.exe"), Instant::now()),
            Err(Denial::NotRequested)
        );
    }

    #[test]
    fn grant_scoped_to_app_and_time() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.request_consent(target("notepad.exe"), Duration::from_secs(60));
        assert!(mgr.grant(now));
        assert!(mgr.is_authorized(&target("notepad.exe"), now + Duration::from_secs(59)));
        assert_eq!(
            mgr.check(&target("notepad.exe"), now + Duration::from_secs(60)),
            Err(Denial::Expired)
        );
    }

    #[test]
    fn denies_other_targets() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.request_consent(target("notepad.exe"), Duration::from_secs(60));
        mgr.grant(now);
        assert_eq!(
            mgr.check(&target("explorer.exe"), now),
            Err(Denial::WrongTarget)
        );
    }

    #[test]
    fn decline_blocks_authorization() {
        let mut mgr = SessionManager::new();
        mgr.request_consent(target("notepad.exe"), Duration::from_secs(60));
        assert!(mgr.decline());
        assert_eq!(
            mgr.check(&target("notepad.exe"), Instant::now()),
            Err(Denial::Declined)
        );
    }

    #[test]
    fn revocation_stops_active_session() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.request_consent(target("notepad.exe"), Duration::from_secs(60));
        mgr.grant(now);
        assert!(mgr.revoke());
        assert_eq!(mgr.check(&target("notepad.exe"), now), Err(Denial::Revoked));
        assert!(!mgr.revoke());
    }

    #[test]
    fn grant_without_request_fails() {
        let mut mgr = SessionManager::new();
        assert!(!mgr.grant(Instant::now()));
    }

    #[test]
    fn pending_request_denies_as_pending() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.request_consent(target("notepad.exe"), Duration::from_secs(60));
        assert_eq!(mgr.check(&target("notepad.exe"), now), Err(Denial::Pending));
    }

    #[test]
    fn spurious_grant_preserves_active_session() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.request_consent(target("notepad.exe"), Duration::from_secs(60));
        assert!(mgr.grant(now));
        assert!(!mgr.grant(now));
        assert!(mgr.is_authorized(&target("notepad.exe"), now));
    }

    #[test]
    fn spurious_grant_preserves_declined_state() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.request_consent(target("notepad.exe"), Duration::from_secs(60));
        mgr.decline();
        assert!(!mgr.grant(now));
        assert_eq!(
            mgr.check(&target("notepad.exe"), now),
            Err(Denial::Declined)
        );
    }

    #[test]
    fn grant_with_expiry_overflow_fails_closed() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.request_consent(target("notepad.exe"), Duration::from_secs(u64::MAX));
        assert!(!mgr.grant(now));
        assert_eq!(mgr.check(&target("notepad.exe"), now), Err(Denial::Pending));
    }
}
