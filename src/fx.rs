//! The painted tray icons (armed / disarmed). The agent's on-screen
//! cursor lives in [`crate::cursor`].

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::doc_markdown
)]

/// Electric pink (brand), and the dark ink on it.
const PINK: (u8, u8, u8) = (255, 45, 149);
const INK: (u8, u8, u8) = (31, 0, 17);
/// Muted icon while disarmed.
const DIM: (u8, u8, u8) = (120, 106, 118);

// ---- pixel painters ------------------------------------------------------

fn put(buf: &mut [u8], w: usize, x: usize, y: usize, rgb: (u8, u8, u8), alpha: u8) {
    let off = (y * w + x) * 4;
    if off + 3 < buf.len() {
        buf[off] = rgb.0;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.2;
        buf[off + 3] = alpha;
    }
}

/// Inside the classic arrow-cursor polygon (unit cursor in a `side`-sized box).
fn arrow_poly(side: usize) -> Vec<(f32, f32)> {
    let s = side as f32;
    vec![
        (0.28 * s, 0.14 * s),
        (0.28 * s, 0.72 * s),
        (0.44 * s, 0.58 * s),
        (0.56 * s, 0.84 * s),
        (0.66 * s, 0.79 * s),
        (0.54 * s, 0.55 * s),
        (0.74 * s, 0.55 * s),
    ]
}

fn in_poly(px_: f32, py_: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let poly_len = poly.len();
    let mut prev = poly_len - 1;
    for curr in 0..poly_len {
        let (x_i, y_i) = poly[curr];
        let (x_j, y_j) = poly[prev];
        if ((y_i > py_) != (y_j > py_)) && (px_ < (x_j - x_i) * (py_ - y_i) / (y_j - y_i) + x_i) {
            inside = !inside;
        }
        prev = curr;
    }
    inside
}

fn in_round_rect(x: f32, y: f32, side: f32, rad: f32) -> bool {
    let x = x.min(side - 1.0 - x);
    let y = y.min(side - 1.0 - y);
    if x >= rad || y >= rad {
        return true;
    }
    let dx = rad - x;
    let dy = rad - y;
    dx * dx + dy * dy <= rad * rad
}

/// `side`-sized RGBA tray icon: a pointer-arrow on a rounded tile. Vivid
/// pink while armed, muted while disarmed; the armed tile adds a dot.
#[must_use]
pub fn icon_rgba(side: usize, armed: bool) -> Vec<u8> {
    let mut buf = vec![0u8; side * side * 4];
    let bg = if armed { PINK } else { DIM };
    let rad = side as f32 * 0.22;
    let poly = arrow_poly(side);
    for y in 0..side {
        for x in 0..side {
            let xf = x as f32 + 0.5;
            let yf = y as f32 + 0.5;
            if !in_round_rect(xf, yf, side as f32, rad) {
                continue;
            }
            let (rgb, alpha) = if in_poly(xf, yf, &poly) {
                (INK, 255)
            } else {
                (bg, if armed { 255 } else { 210 })
            };
            put(&mut buf, side, x, y, rgb, alpha);
        }
    }
    if armed {
        // Small hot dot in the corner: "agent control is on".
        let dot = side as f32 / 4.0;
        let dcx = side as f32 - dot;
        let dcy = dot;
        for y in 0..side {
            for x in 0..side {
                let ddx = x as f32 + 0.5 - dcx;
                let ddy = y as f32 + 0.5 - dcy;
                if ddx * ddx + ddy * ddy <= dot * dot * 0.30 {
                    put(&mut buf, side, x, y, (255, 255, 255), 255);
                }
            }
        }
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_have_opaque_tiles() {
        for armed in [true, false] {
            let buf = icon_rgba(32, armed);
            assert_eq!(buf.len(), 32 * 32 * 4);
            // Center pixel sits inside the tile: never fully transparent.
            let center = (16 * 32 + 16) * 4;
            assert!(buf[center + 3] > 0);
            // A corner outside the rounded tile stays transparent.
            assert_eq!(buf[3], 0);
        }
    }

    #[test]
    fn armed_icon_differs_from_disarmed() {
        assert_ne!(icon_rgba(32, true), icon_rgba(32, false));
    }
}
