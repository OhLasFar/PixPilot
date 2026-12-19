//! In-memory authorization state for agent input sessions.
//!
//! Disabled by default: a fresh manager authorizes nothing. Consent is a
//! single local click in the control window, scoped to one exact window id
//! and a bounded time budget. A session can be stopped or revoked at any
//! time and expires on its own. Nothing is persisted.

use std::time::{Duration, Instant};

/// Consent durations (seconds) the control UI is allowed to grant.
pub const ALLOWED_TTL_SECS: [u64; 3] = [60, 300, 900];

/// Why a window id is not currently authorized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    /// No consent was ever granted.
    NotRequested,
    /// Consent was granted for a different window id.
    WrongTarget,
    /// The session's time budget elapsed.
    Expired,
    /// The user stopped or revoked the session.
    Revoked,
}

/// A live authorization: the granted window id, the time left and the
/// unique generation of the granting act.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveGrant {
    /// The exact window id the user authorized.
    pub window_id: String,
    /// Time left before the grant expires.
    pub remaining: Duration,
    /// Unique id of this granting act. A stop plus a re-grant, even to the
    /// same window, produces a new generation, so a grant captured before
    /// scheduling an action can never be revived by later consent.
    pub generation: u64,
}

/// In-memory authorization state machine.
///
/// Sessions are disabled by default: a fresh manager authorizes nothing.
/// Only the local control UI calls [`Self::grant`]; the agent-facing side
/// can only query or stop.
#[derive(Debug, Default)]
pub struct SessionManager {
    state: State,
    next_generation: u64,
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Idle,
    Active {
        window_id: String,
        expires_at: Instant,
        generation: u64,
    },
    Revoked,
}

impl SessionManager {
    /// Create a manager with no authorization (disabled by default).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Grant consent to control `window_id` for up to `ttl`.
    ///
    /// Replaces any earlier state (each call is a fresh local consent).
    /// Returns `false` if the expiry time overflows, in which case nothing
    /// is granted (fail closed).
    pub fn grant(&mut self, window_id: &str, ttl: Duration, now: Instant) -> bool {
        let (Some(expires_at), Some(generation)) =
            (now.checked_add(ttl), self.next_generation.checked_add(1))
        else {
            return false;
        };
        self.next_generation = generation;
        self.state = State::Active {
            window_id: window_id.to_string(),
            expires_at,
            generation,
        };
        true
    }

    /// Stop or revoke the session immediately. Returns `false` if nothing
    /// was active.
    pub fn revoke(&mut self) -> bool {
        if matches!(self.state, State::Active { .. }) {
            self.state = State::Revoked;
            return true;
        }
        false
    }

    /// Check whether `window_id` is currently authorized.
    ///
    /// # Errors
    /// Returns the [`Denial`] explaining why the window is not authorized;
    /// on success returns the remaining time budget.
    pub fn check(&self, window_id: &str, now: Instant) -> Result<Duration, Denial> {
        match &self.state {
            State::Idle => Err(Denial::NotRequested),
            State::Revoked => Err(Denial::Revoked),
            State::Active {
                window_id: granted,
                expires_at,
                ..
            } => {
                if now >= *expires_at {
                    Err(Denial::Expired)
                } else if granted != window_id {
                    Err(Denial::WrongTarget)
                } else {
                    Ok(*expires_at - now)
                }
            }
        }
    }

    /// The live grant (window id + remaining time), if any and unexpired.
    #[must_use]
    pub fn authorized(&self, now: Instant) -> Option<ActiveGrant> {
        match &self.state {
            State::Active {
                window_id,
                expires_at,
                generation,
            } if now < *expires_at => Some(ActiveGrant {
                window_id: window_id.clone(),
                remaining: *expires_at - now,
                generation: *generation,
            }),
            _ => None,
        }
    }

    /// `true` while the exact granting act `generation` is still active.
    ///
    /// Unlike [`Self::is_authorized`], this pins one grant: a revoke or a
    /// later grant (even to the same window) makes `generation` stale.
    #[must_use]
    pub fn is_live(&self, generation: u64, now: Instant) -> bool {
        matches!(
            &self.state,
            State::Active {
                generation: g,
                expires_at,
                ..
            } if *g == generation && now < *expires_at
        )
    }

    /// `true` if `window_id` is currently authorized.
    #[must_use]
    pub fn is_authorized(&self, window_id: &str, now: Instant) -> bool {
        self.check(window_id, now).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: &str = "0x3A0B2";

    #[test]
    fn disabled_by_default() {
        let mgr = SessionManager::new();
        assert_eq!(mgr.check(WIN, Instant::now()), Err(Denial::NotRequested));
        assert!(mgr.authorized(Instant::now()).is_none());
    }

    #[test]
    fn grant_scoped_to_window_and_time() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        assert!(mgr.grant(WIN, Duration::from_secs(60), now));
        assert!(mgr.is_authorized(WIN, now + Duration::from_secs(59)));
        assert_eq!(
            mgr.check(WIN, now + Duration::from_secs(60)),
            Err(Denial::Expired)
        );
        let g = mgr.authorized(now + Duration::from_secs(30)).unwrap();
        assert_eq!(g.window_id, WIN);
        assert_eq!(g.remaining, Duration::from_secs(30));
    }

    #[test]
    fn denies_other_windows() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(WIN, Duration::from_secs(60), now);
        assert_eq!(mgr.check("0xBEEF", now), Err(Denial::WrongTarget));
    }

    #[test]
    fn revocation_stops_active_session() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(WIN, Duration::from_secs(60), now);
        assert!(mgr.revoke());
        assert_eq!(mgr.check(WIN, now), Err(Denial::Revoked));
        assert!(!mgr.revoke());
        assert!(mgr.authorized(now).is_none());
    }

    #[test]
    fn grant_after_revoke_is_fresh_consent() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(WIN, Duration::from_secs(60), now);
        mgr.revoke();
        assert!(mgr.grant(WIN, Duration::from_secs(300), now));
        assert!(mgr.is_authorized(WIN, now));
    }

    #[test]
    fn grant_with_expiry_overflow_fails_closed() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        assert!(!mgr.grant(WIN, Duration::from_secs(u64::MAX), now));
        assert_eq!(mgr.check(WIN, now), Err(Denial::NotRequested));
    }

    #[test]
    fn allowed_ttls() {
        assert_eq!(ALLOWED_TTL_SECS, [60, 300, 900]);
    }

    #[test]
    fn each_grant_gets_a_fresh_generation() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(WIN, Duration::from_secs(60), now);
        let g1 = mgr.authorized(now).unwrap().generation;
        mgr.grant(WIN, Duration::from_secs(60), now);
        let g2 = mgr.authorized(now).unwrap().generation;
        assert_ne!(g1, g2);
        assert!(mgr.is_live(g2, now));
        assert!(!mgr.is_live(g1, now));
    }

    #[test]
    fn regrant_same_window_does_not_revive_a_captured_grant() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(WIN, Duration::from_secs(60), now);
        let captured = mgr.authorized(now).unwrap().generation;
        mgr.revoke();
        mgr.grant(WIN, Duration::from_secs(300), now);
        assert!(!mgr.is_live(captured, now));
        assert!(mgr.is_authorized(WIN, now));
    }

    #[test]
    fn is_live_expires_with_the_grant() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(WIN, Duration::from_secs(60), now);
        let g = mgr.authorized(now).unwrap().generation;
        assert!(mgr.is_live(g, now + Duration::from_secs(59)));
        assert!(!mgr.is_live(g, now + Duration::from_secs(60)));
    }
}
