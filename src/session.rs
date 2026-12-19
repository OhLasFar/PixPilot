//! In-memory authorization state for agent input sessions.
//!
//! Disabled by default: a fresh manager authorizes nothing. Consent is a
//! single local click in the control window, scoped either to one exact
//! window id or to the whole desktop. Timed sessions expire on their own;
//! an indefinite session ends only on stop, disconnect or process exit.
//! Nothing is persisted.

use std::time::{Duration, Instant};

/// Consent durations (seconds) the control UI is allowed to grant. `0`
/// means the grant lasts until stop or disconnect; it is never persisted.
pub const ALLOWED_TTL_SECS: [u64; 4] = [0, 60, 300, 900];

/// The explicit target of one consent grant.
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
    /// No consent was ever granted.
    NotRequested,
    /// Consent was granted for a different scope or window id.
    WrongTarget,
    /// The session's time budget elapsed.
    Expired,
    /// The user stopped or revoked the session.
    Revoked,
}

/// A live authorization: the granted scope, the time left (or `None` for
/// an indefinite local grant) and the unique generation of the granting
/// act.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveGrant {
    /// The exact scope the user authorized.
    pub scope: GrantScope,
    /// Time left before the grant expires; `None` means until stop or
    /// disconnect.
    pub remaining: Option<Duration>,
    /// Unique id of this granting act. A stop plus a re-grant, even to the
    /// same target, produces a new generation, so a grant captured before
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
        scope: GrantScope,
        expires_at: Option<Instant>,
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

    /// Grant consent to `scope` for up to `ttl`; `None` means until stop
    /// or disconnect.
    ///
    /// Replaces any earlier state (each call is a fresh local consent).
    /// Returns `false` if the scope is malformed or the expiry time
    /// overflows, in which case nothing is granted (fail closed).
    pub fn grant(&mut self, scope: GrantScope, ttl: Option<Duration>, now: Instant) -> bool {
        if matches!(&scope, GrantScope::Window(id) if id.is_empty()) {
            return false;
        }
        let expires_at = match ttl {
            Some(ttl) => match now.checked_add(ttl) {
                Some(at) => Some(at),
                None => return false,
            },
            None => None,
        };
        let Some(generation) = self.next_generation.checked_add(1) else {
            return false;
        };
        self.next_generation = generation;
        self.state = State::Active {
            scope,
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

    /// Check whether `scope` is currently authorized.
    ///
    /// # Errors
    /// Returns the [`Denial`] explaining why the scope is not authorized;
    /// on success returns the remaining time budget (`None` when the grant
    /// lasts until stop or disconnect).
    pub fn check(&self, scope: &GrantScope, now: Instant) -> Result<Option<Duration>, Denial> {
        match &self.state {
            State::Idle => Err(Denial::NotRequested),
            State::Revoked => Err(Denial::Revoked),
            State::Active {
                scope: granted,
                expires_at,
                ..
            } => {
                if expires_at.is_some_and(|at| now >= at) {
                    Err(Denial::Expired)
                } else if granted != scope {
                    Err(Denial::WrongTarget)
                } else {
                    Ok(expires_at.map(|at| at - now))
                }
            }
        }
    }

    /// The live grant (scope + remaining time), if any and unexpired.
    #[must_use]
    pub fn authorized(&self, now: Instant) -> Option<ActiveGrant> {
        match &self.state {
            State::Active {
                scope,
                expires_at,
                generation,
            } if expires_at.is_none_or(|at| now < at) => Some(ActiveGrant {
                scope: scope.clone(),
                remaining: expires_at.map(|at| at - now),
                generation: *generation,
            }),
            _ => None,
        }
    }

    /// `true` while the exact granting act `generation` is still active.
    ///
    /// Unlike [`Self::is_authorized`], this pins one grant: a revoke or a
    /// later grant (even to the same target) makes `generation` stale.
    #[must_use]
    pub fn is_live(&self, generation: u64, now: Instant) -> bool {
        matches!(
            &self.state,
            State::Active {
                generation: g,
                expires_at,
                ..
            } if *g == generation && expires_at.is_none_or(|at| now < at)
        )
    }

    /// `true` if `scope` is currently authorized.
    #[must_use]
    pub fn is_authorized(&self, scope: &GrantScope, now: Instant) -> bool {
        self.check(scope, now).is_ok()
    }

    /// `true` if the exact window id is currently authorized.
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

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: &str = "0x3A0B2";

    fn window() -> GrantScope {
        GrantScope::window(WIN)
    }

    #[test]
    fn disabled_by_default() {
        let mgr = SessionManager::new();
        assert_eq!(
            mgr.check(&window(), Instant::now()),
            Err(Denial::NotRequested)
        );
        assert!(mgr.authorized(Instant::now()).is_none());
    }

    #[test]
    fn grant_scoped_to_window_and_time() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        assert!(mgr.grant(window(), Some(Duration::from_secs(60)), now));
        assert!(mgr.is_authorized_window(WIN, now + Duration::from_secs(59)));
        assert_eq!(
            mgr.check(&window(), now + Duration::from_secs(60)),
            Err(Denial::Expired)
        );
        let g = mgr.authorized(now + Duration::from_secs(30)).unwrap();
        assert_eq!(g.scope.window_id(), Some(WIN));

        assert_eq!(g.remaining, Some(Duration::from_secs(30)));
    }

    #[test]
    fn desktop_grant_is_a_distinct_scope() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        assert!(mgr.grant(GrantScope::Desktop, Some(Duration::from_secs(60)), now));
        assert!(mgr.is_desktop_authorized(now));
        assert_eq!(mgr.check(&window(), now), Err(Denial::WrongTarget));
        assert_eq!(mgr.authorized(now).unwrap().scope, GrantScope::Desktop);
    }

    #[test]
    fn indefinite_grant_has_no_expiry() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        assert!(mgr.grant(GrantScope::Desktop, None, now));
        let later = now + Duration::from_secs(86_400);
        assert!(mgr.is_desktop_authorized(later));
        assert_eq!(mgr.check(&GrantScope::Desktop, later), Ok(None));
        assert_eq!(mgr.authorized(later).unwrap().remaining, None);
    }

    #[test]
    fn denies_other_windows() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(window(), Some(Duration::from_secs(60)), now);
        assert_eq!(
            mgr.check(&GrantScope::window("0xBEEF"), now),
            Err(Denial::WrongTarget)
        );
        assert_eq!(
            mgr.check(&GrantScope::Desktop, now),
            Err(Denial::WrongTarget)
        );
    }

    #[test]
    fn empty_window_scope_fails_closed() {
        let mut mgr = SessionManager::new();
        assert!(!mgr.grant(GrantScope::window(""), None, Instant::now()));
    }

    #[test]
    fn revocation_stops_active_session() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(window(), Some(Duration::from_secs(60)), now);
        assert!(mgr.revoke());
        assert_eq!(mgr.check(&window(), now), Err(Denial::Revoked));
        assert!(!mgr.revoke());
        assert!(mgr.authorized(now).is_none());
    }

    #[test]
    fn grant_after_revoke_is_fresh_consent() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(window(), Some(Duration::from_secs(60)), now);
        mgr.revoke();
        assert!(mgr.grant(window(), Some(Duration::from_secs(300)), now));
        assert!(mgr.is_authorized_window(WIN, now));
    }

    #[test]
    fn grant_with_expiry_overflow_fails_closed() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        assert!(!mgr.grant(window(), Some(Duration::from_secs(u64::MAX)), now));
        assert_eq!(mgr.check(&window(), now), Err(Denial::NotRequested));
    }

    #[test]
    fn allowed_ttls() {
        assert_eq!(ALLOWED_TTL_SECS, [0, 60, 300, 900]);
    }

    #[test]
    fn each_grant_gets_a_fresh_generation() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(window(), Some(Duration::from_secs(60)), now);
        let g1 = mgr.authorized(now).unwrap().generation;
        mgr.grant(window(), Some(Duration::from_secs(60)), now);
        let g2 = mgr.authorized(now).unwrap().generation;
        assert_ne!(g1, g2);
        assert!(mgr.is_live(g2, now));
        assert!(!mgr.is_live(g1, now));
    }

    #[test]
    fn regrant_same_window_does_not_revive_a_captured_grant() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(window(), Some(Duration::from_secs(60)), now);
        let captured = mgr.authorized(now).unwrap().generation;
        mgr.revoke();
        mgr.grant(window(), Some(Duration::from_secs(300)), now);
        assert!(!mgr.is_live(captured, now));
        assert!(mgr.is_authorized_window(WIN, now));
    }

    #[test]
    fn is_live_expires_with_the_grant() {
        let mut mgr = SessionManager::new();
        let now = Instant::now();
        mgr.grant(window(), Some(Duration::from_secs(60)), now);
        let g = mgr.authorized(now).unwrap().generation;
        assert!(mgr.is_live(g, now + Duration::from_secs(59)));
        assert!(!mgr.is_live(g, now + Duration::from_secs(60)));
    }
}
