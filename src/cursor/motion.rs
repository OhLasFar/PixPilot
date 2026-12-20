//! Pure motion model for the agent cursor: the arced glide between two
//! points, the click squish + ripple and the idle float. No Win32 here,
//! so every curve is unit-tested.
//!
//! The glide is a cubic Bezier bowed to one side of the straight line,
//! timed with a Fitts-style law (long trips take longer, but not
//! linearly) and eased with a smooth in-out curve, so the pointer leaves
//! gently, travels quickly and settles softly on the target.

// Bezier math: short coordinate names read best.
#![allow(clippy::many_single_char_names, clippy::similar_names)]

use std::f32::consts::PI;
use std::time::{Duration, Instant};

/// Shortest and longest glide, whatever the distance.
const MIN_GLIDE_MS: f32 = 240.0;
const MAX_GLIDE_MS: f32 = 900.0;
/// Bow of the arc as a fraction of the distance, capped in pixels.
const ARC_RATIO: f32 = 0.16;
const ARC_MAX: f32 = 140.0;
/// Largest tilt (degrees) while travelling; zero at both ends.
const MAX_TILT: f32 = 14.0;

/// Fitts-style duration for a trip of `dist` pixels.
#[must_use]
pub fn glide_duration(dist: f32) -> Duration {
    let ms =
        (150.0 + 115.0 * (1.0 + dist.max(0.0) / 24.0).log2()).clamp(MIN_GLIDE_MS, MAX_GLIDE_MS);
    // Clamped to 240..=900 above, so the cast is exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Duration::from_millis(ms.round() as u64)
}

/// Smooth in-out easing (quintic smootherstep): zero velocity and
/// acceleration at both ends.
#[must_use]
pub fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

/// Overshooting ease-out used by the click spring-back.
#[must_use]
pub fn ease_out_back(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0) - 1.0;
    let c = 1.7;
    1.0 + (c + 1.0) * t * t * t + c * t * t
}

/// One glide in screen pixels.
#[derive(Debug, Clone, Copy)]
pub struct Glide {
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    start: Instant,
    duration: Duration,
}

/// Where the cursor is at one instant of a glide.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub pos: (f32, f32),
    /// Tilt in degrees: leans into the horizontal travel direction.
    pub tilt: f32,
    pub done: bool,
}

impl Glide {
    #[must_use]
    pub fn new(from: (f32, f32), to: (f32, f32), start: Instant) -> Self {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let dist = dx.hypot(dy);
        // Unit normal; the arc bows "up" when travelling right and the
        // mirror when travelling left, the way a wrist naturally swings.
        let (nx, ny) = if dist > f32::EPSILON {
            (-dy / dist, dx / dist)
        } else {
            (0.0, 0.0)
        };
        let side = if dx >= 0.0 { -1.0 } else { 1.0 };
        let bow = (dist * ARC_RATIO).min(ARC_MAX) * side;
        let at = |f: f32, k: f32| {
            (
                from.0 + dx * f + nx * bow * k,
                from.1 + dy * f + ny * bow * k,
            )
        };
        Self {
            p0: from,
            p1: at(0.30, 1.0),
            p2: at(0.78, 0.55),
            p3: to,
            start,
            duration: glide_duration(dist),
        }
    }

    #[must_use]
    pub fn duration(&self) -> Duration {
        self.duration
    }

    #[must_use]
    pub fn target(&self) -> (f32, f32) {
        self.p3
    }

    fn bezier(&self, t: f32) -> (f32, f32) {
        let u = 1.0 - t;
        let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
        (
            a * self.p0.0 + b * self.p1.0 + c * self.p2.0 + d * self.p3.0,
            a * self.p0.1 + b * self.p1.1 + c * self.p2.1 + d * self.p3.1,
        )
    }

    /// Position and tilt at `now`.
    #[must_use]
    pub fn sample(&self, now: Instant) -> Sample {
        let elapsed = now.saturating_duration_since(self.start).as_secs_f32();
        let total = self.duration.as_secs_f32().max(f32::EPSILON);
        let lin = (elapsed / total).min(1.0);
        let t = ease(lin);
        let pos = self.bezier(t);
        // Heading from a small forward difference along the curve.
        let ahead = self.bezier((t + 0.01).min(1.0));
        let behind = self.bezier((t - 0.01).max(0.0));
        let (hx, hy) = (ahead.0 - behind.0, ahead.1 - behind.1);
        let len = hx.hypot(hy);
        let lean = if len > f32::EPSILON { hx / len } else { 0.0 };
        Sample {
            pos,
            tilt: lean * MAX_TILT * (PI * lin).sin(),
            done: lin >= 1.0,
        }
    }
}

/// Click feedback at `since` seconds after the press: the body scale
/// (squish then springy release) and the ripple (radius factor 0..1,
/// alpha 0..1), `None` once finished.
#[must_use]
pub fn click_fx(since: f32) -> (f32, Option<(f32, f32)>) {
    const PRESS: f32 = 0.07;
    const RELEASE: f32 = 0.22;
    const RIPPLE: f32 = 0.45;
    let scale = if since < PRESS {
        1.0 - 0.18 * (since / PRESS)
    } else if since < PRESS + RELEASE {
        0.82 + 0.18 * ease_out_back((since - PRESS) / RELEASE)
    } else {
        1.0
    };
    let ripple = (since < RIPPLE).then(|| {
        let k = since / RIPPLE;
        (1.0 - (1.0 - k).powi(3), (1.0 - k).powi(2))
    });
    (scale, ripple)
}

/// Idle float offset (pixels at 1x) and tilt (degrees) at `t` seconds:
/// a slow four-second sway so a waiting cursor still looks alive.
#[must_use]
pub fn idle_float(t: f32) -> ((f32, f32), f32) {
    let w = 2.0 * PI / 4.0;
    let offset = (1.4 * (w * t).sin(), 1.6 * (2.0 * w * t + 0.8).sin());
    (offset, 2.0 * (w * t + 0.6).sin())
}

#[cfg(test)]
#[allow(clippy::cast_precision_loss)]
mod tests {
    use super::*;

    #[test]
    fn duration_grows_with_distance_and_stays_bounded() {
        let short = glide_duration(5.0);
        let mid = glide_duration(400.0);
        let long = glide_duration(5000.0);
        assert!(short < mid && mid <= long);
        assert!(short >= Duration::from_millis(240));
        assert!(long <= Duration::from_millis(900));
    }

    #[test]
    fn ease_is_monotonic_with_fixed_ends() {
        assert!(ease(0.0).abs() < 1e-6);
        assert!((ease(1.0) - 1.0).abs() < 1e-6);
        let mut prev = 0.0;
        for i in 1..=100 {
            let v = ease(i as f32 / 100.0);
            assert!(v >= prev);
            prev = v;
        }
    }

    #[test]
    fn glide_starts_and_lands_exactly() {
        let t0 = Instant::now();
        let g = Glide::new((10.0, 20.0), (810.0, 420.0), t0);
        let a = g.sample(t0);
        assert!((a.pos.0 - 10.0).abs() < 0.01 && (a.pos.1 - 20.0).abs() < 0.01);
        assert!(!a.done);
        let b = g.sample(t0 + g.duration() + Duration::from_millis(5));
        assert!((b.pos.0 - 810.0).abs() < 0.01 && (b.pos.1 - 420.0).abs() < 0.01);
        assert!(b.done);
        assert!(b.tilt.abs() < 0.01, "upright on arrival");
    }

    #[test]
    fn glide_bows_away_from_the_straight_line() {
        let t0 = Instant::now();
        let g = Glide::new((0.0, 0.0), (1000.0, 0.0), t0);
        let mid = g.sample(t0 + g.duration() / 2);
        assert!(mid.pos.1.abs() > 20.0, "arc bows: {mid:?}");
        assert!(mid.tilt > 0.0, "leans right while moving right");
    }

    #[test]
    fn zero_length_glide_is_safe() {
        let t0 = Instant::now();
        let g = Glide::new((5.0, 5.0), (5.0, 5.0), t0);
        let s = g.sample(t0 + Duration::from_secs(1));
        assert!(s.done && (s.pos.0 - 5.0).abs() < 1e-3);
    }

    #[test]
    fn click_squishes_then_recovers() {
        let (pressed, ripple) = click_fx(0.07);
        assert!(pressed < 0.85 && ripple.is_some());
        let (rest, gone) = click_fx(1.0);
        assert!((rest - 1.0).abs() < 1e-6 && gone.is_none());
    }
}
