//! The agent cursor's animation loop, shared by every platform: it
//! turns commands (glide, click, type, look, hide) into frames and hands
//! them to a platform [`Host`] (the Win32 layered window, the X11 ARGB
//! window) that only knows how to show pixels.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;

use super::motion::{Glide, click_fx, ease, idle_float};
use super::paint::{self, Frame, Label, Rgb, Style, TIP_PAD};

/// Tag stays visible this long after the last move or action.
const TAG_LINGER: Duration = Duration::from_millis(2600);
/// Fade durations (seconds).
const FADE_IN: f32 = 0.18;
const FADE_OUT: f32 = 0.30;
const TAG_FADE: f32 = 0.25;
/// Hide the cursor after this long without any agent action.
const IDLE_HIDE: Duration = Duration::from_secs(90);
/// Where a cursor that was never shown comes from, relative to its
/// first target (logical px): it glides in instead of popping up.
const ENTRY_OFFSET: (f32, f32) = (-90.0, 70.0);
const TOPMOST_EVERY: Duration = Duration::from_millis(500);

/// What the cursor looks like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look {
    pub name: String,
    pub color: Rgb,
    pub style: Style,
    pub show_name: bool,
    pub in_captures: bool,
}

pub enum Cmd {
    /// Glide to a screen point; `done` fires on arrival (or if the
    /// glide is superseded).
    Glide((f32, f32), Option<Sender<()>>),
    Click,
    Type,
    Look(Look),
    /// The grant ended: fade out (a later glide shows it again).
    Hide,
    Quit,
}

/// What a platform provides to show the cursor.
pub trait Host {
    /// Device pixels per logical pixel at a screen point.
    fn scale_at(&self, at: (f32, f32)) -> f32;
    /// Grayscale coverage of the name tag text.
    fn label(&self, text: &str, scale: f32) -> Option<Label>;
    /// Show `frame` (premultiplied RGBA) with its top-left at `at`.
    fn present(&mut self, frame: &Pixmap, at: (i32, i32));
    /// Hide the window (fully faded out).
    fn hide(&mut self);
    /// Re-assert the always-on-top position.
    fn keep_on_top(&mut self);
    /// Include or exclude the cursor from screen captures.
    fn set_in_captures(&mut self, on: bool);
    /// Process platform events; `false` ends the loop.
    fn pump(&mut self) -> bool;
}

/// The animated state of one cursor.
struct State {
    look: Look,
    pos: Option<(f32, f32)>,
    glide: Option<(Glide, Option<Sender<()>>)>,
    click_at: Option<Instant>,
    alpha: f32,
    shown: bool,
    tag_alpha: f32,
    last_activity: Instant,
    born: Instant,
    label: Option<(String, u32, Pixmap)>,
    last_topmost: Instant,
    captures_dirty: bool,
}

impl State {
    fn new(look: Look) -> Self {
        let now = Instant::now();
        Self {
            look,
            pos: None,
            glide: None,
            click_at: None,
            alpha: 0.0,
            shown: false,
            tag_alpha: 0.0,
            last_activity: now,
            born: now,
            label: None,
            last_topmost: now,
            captures_dirty: true,
        }
    }

    fn apply(&mut self, cmd: Cmd, host: &impl Host) -> bool {
        let now = Instant::now();
        match cmd {
            Cmd::Glide(to, done) => {
                let from = self.current_pos(now).unwrap_or_else(|| {
                    let s = host.scale_at(to);
                    (to.0 + ENTRY_OFFSET.0 * s, to.1 + ENTRY_OFFSET.1 * s)
                });
                // A superseded glide releases its waiter right away.
                if let Some((_, Some(tx))) = self.glide.take() {
                    let _ = tx.send(());
                }
                self.glide = Some((Glide::new(from, to, now), done));
                self.shown = true;
                self.last_activity = now;
            }
            Cmd::Click => {
                self.click_at = Some(now);
                self.last_activity = now;
            }
            Cmd::Type => {
                // A softer pulse: squish without travelling.
                self.click_at = Some(now.checked_sub(Duration::from_millis(20)).unwrap_or(now));
                self.last_activity = now;
            }
            Cmd::Look(look) => {
                self.captures_dirty |= look.in_captures != self.look.in_captures;
                self.look = look;
                self.label = None;
                self.last_activity = now;
            }
            Cmd::Hide => self.shown = false,
            Cmd::Quit => return false,
        }
        true
    }

    fn current_pos(&self, now: Instant) -> Option<(f32, f32)> {
        match &self.glide {
            Some((g, _)) => Some(g.sample(now).pos),
            None => self.pos,
        }
    }

    /// Advance one frame; returns how long to wait for the next one.
    fn tick(&mut self, host: &mut impl Host, dt: f32) -> Duration {
        let now = Instant::now();
        if self.shown && now.duration_since(self.last_activity) > IDLE_HIDE {
            self.shown = false;
        }
        let target_alpha = if self.shown && (self.pos.is_some() || self.glide.is_some()) {
            1.0
        } else {
            0.0
        };
        let rate = if target_alpha > self.alpha {
            FADE_IN
        } else {
            FADE_OUT
        };
        self.alpha = step(self.alpha, target_alpha, dt / rate);

        let mut tilt = 0.0;
        let mut moving = false;
        if let Some((g, done)) = &mut self.glide {
            let s = g.sample(now);
            self.pos = Some(s.pos);
            tilt = s.tilt;
            moving = !s.done;
            if s.done {
                if let Some(tx) = done.take() {
                    let _ = tx.send(());
                }
                self.glide = None;
            }
        }
        let since_click = self.click_at.map(|t| now.duration_since(t).as_secs_f32());
        let (squish, ripple) = since_click.map_or((1.0, None), click_fx);
        let clicking = ripple.is_some() || (squish - 1.0).abs() > 1e-3;
        if !clicking {
            self.click_at = None;
        }
        let (float_off, float_tilt) = if moving || clicking {
            ((0.0, 0.0), 0.0)
        } else {
            idle_float(now.duration_since(self.born).as_secs_f32())
        };
        let tag_target = if self.look.show_name
            && (moving || now.duration_since(self.last_activity) < TAG_LINGER)
        {
            1.0
        } else {
            0.0
        };
        self.tag_alpha = step(self.tag_alpha, tag_target, dt / TAG_FADE);

        let Some(pos) = self.pos else {
            return Duration::from_millis(200);
        };
        if self.alpha <= 0.0 {
            host.hide();
            return Duration::from_millis(200);
        }
        if self.captures_dirty {
            self.captures_dirty = false;
            host.set_in_captures(self.look.in_captures);
        }
        let scale = host.scale_at(pos);
        self.ensure_label(host, scale);
        let dims = self
            .label
            .as_ref()
            .map(|(_, _, pm)| (pm.width(), pm.height()));
        let (w, h) = paint::canvas_size(self.look.style, scale, dims);
        let Some(mut pm) = Pixmap::new(w, h) else {
            return Duration::from_millis(200);
        };
        let frame = Frame {
            style: self.look.style,
            color: self.look.color,
            scale,
            offset: float_off,
            tilt: tilt + float_tilt,
            squish,
            ripple,
            alpha: ease(self.alpha),
            tag: self.label.as_ref().map(|(_, _, pm)| (pm, self.tag_alpha)),
        };
        paint::paint(&mut pm, &frame);
        // Rounded screen pixels; far inside i32.
        #[allow(clippy::cast_possible_truncation)]
        let at = (
            (pos.0 - TIP_PAD * scale).round() as i32,
            (pos.1 - TIP_PAD * scale).round() as i32,
        );
        host.present(&pm, at);
        if now.duration_since(self.last_topmost) > TOPMOST_EVERY {
            self.last_topmost = now;
            host.keep_on_top();
        }
        if moving || clicking || self.alpha < 1.0 || (self.tag_alpha - tag_target).abs() > 1e-3 {
            Duration::from_millis(14)
        } else {
            Duration::from_millis(33)
        }
    }

    fn ensure_label(&mut self, host: &impl Host, scale: f32) {
        // Two decimals of scale; bounded small positive value.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let key = (scale * 100.0).round() as u32;
        let fresh = self
            .label
            .as_ref()
            .is_some_and(|(name, k, _)| *name == self.look.name && *k == key);
        if fresh || self.look.name.is_empty() {
            return;
        }
        self.label = host
            .label(&self.look.name, scale)
            .and_then(|l| paint::tint_label(&l, self.look.color.on()))
            .map(|pm| (self.look.name.clone(), key, pm));
    }
}

/// Move `v` toward `target` by `amount`, clamped.
fn step(v: f32, target: f32, amount: f32) -> f32 {
    if v < target {
        (v + amount).min(target)
    } else {
        (v - amount).max(target)
    }
}

/// Run the loop until [`Cmd::Quit`], a dropped channel or the host ends.
pub fn run(look: Look, rx: &Receiver<Cmd>, host: &mut impl Host) {
    let mut state = State::new(look);
    let mut last = Instant::now();
    let mut wait = Duration::from_millis(200);
    'outer: loop {
        if !host.pump() {
            break;
        }
        match rx.recv_timeout(wait) {
            Ok(cmd) => {
                if !state.apply(cmd, host) {
                    break;
                }
                while let Ok(cmd) = rx.try_recv() {
                    if !state.apply(cmd, host) {
                        break 'outer;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        let dt = now.duration_since(last).as_secs_f32().min(0.1);
        last = now;
        wait = state.tick(host, dt);
    }
    // Release anyone still waiting on an arrival.
    if let Some((_, Some(tx))) = state.glide.take() {
        let _ = tx.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host that records what it was asked to show.
    #[derive(Default)]
    struct Probe {
        presented: Vec<(i32, i32)>,
        hidden: usize,
    }

    impl Host for Probe {
        fn scale_at(&self, _: (f32, f32)) -> f32 {
            1.0
        }
        fn label(&self, text: &str, _: f32) -> Option<Label> {
            let width = u32::try_from(text.len()).ok()? * 6;
            Some(Label {
                width,
                height: 10,
                coverage: vec![255; (width * 10) as usize],
            })
        }
        fn present(&mut self, _: &Pixmap, at: (i32, i32)) {
            self.presented.push(at);
        }
        fn hide(&mut self) {
            self.hidden += 1;
        }
        fn keep_on_top(&mut self) {}
        fn set_in_captures(&mut self, _: bool) {}
        fn pump(&mut self) -> bool {
            true
        }
    }

    fn look() -> Look {
        Look {
            name: "Test".into(),
            color: Rgb(255, 45, 149),
            style: Style::Arrow,
            show_name: true,
            in_captures: false,
        }
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn a_glide_lands_and_releases_its_waiter() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        tx.send(Cmd::Glide((400.0, 300.0), Some(done_tx)))
            .expect("send");
        let worker = std::thread::spawn(move || {
            let mut probe = Probe::default();
            run(look(), &rx, &mut probe);
            probe
        });
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("arrival");
        tx.send(Cmd::Quit).expect("quit");
        let probe = worker.join().expect("join");
        let last = *probe.presented.last().expect("frames");
        // The tip (TIP_PAD from the frame corner) sits on the target.
        assert_eq!(last, (400 - TIP_PAD as i32, 300 - TIP_PAD as i32));
    }

    #[test]
    fn hide_fades_out_then_hides_the_window() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        tx.send(Cmd::Glide((10.0, 10.0), Some(done_tx)))
            .expect("send");
        let worker = std::thread::spawn(move || {
            let mut probe = Probe::default();
            run(look(), &rx, &mut probe);
            probe
        });
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("arrival");
        tx.send(Cmd::Hide).expect("hide");
        std::thread::sleep(Duration::from_millis(700));
        tx.send(Cmd::Quit).expect("quit");
        assert!(worker.join().expect("join").hidden > 0);
    }
}
