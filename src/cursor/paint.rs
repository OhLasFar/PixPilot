//! Pure painter for the agent cursor: draws one frame (pointer, glow,
//! click ripple, name tag) into a `tiny-skia` pixmap. The Win32 overlay
//! only converts the result to BGRA and presents it.

// Geometry code: short coordinate names (x, y, w, h, r, k) read best.
#![allow(clippy::many_single_char_names)]

use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Stroke,
    Transform,
};

/// Logical padding (96-dpi px) between the canvas edge and the tip, so
/// the ripple and the glow never clip.
pub const TIP_PAD: f32 = 34.0;
/// Name tag padding and offset from the tip (logical px).
const TAG_PAD_X: f32 = 8.0;
const TAG_PAD_Y: f32 = 3.0;
const TAG_GAP: f32 = 6.0;
/// The pointer body is drawn a little larger than a system cursor so
/// it reads as "the agent", not as a second mouse.
const BODY: f32 = 1.15;

/// Ink used on light tag colours (the brand's dark ink).
const INK: Rgb = Rgb(31, 0, 17);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    /// `#rrggbb` (or `rrggbb`).
    #[must_use]
    pub fn parse_hex(s: &str) -> Option<Self> {
        let h = s.strip_prefix('#').unwrap_or(s);
        if h.len() != 6 || !h.is_ascii() {
            return None;
        }
        let at = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
        Some(Self(at(0)?, at(2)?, at(4)?))
    }

    /// Relative luminance in 0..1 (sRGB coefficients, no gamma).
    #[must_use]
    pub fn luminance(self) -> f32 {
        (0.2126 * f32::from(self.0) + 0.7152 * f32::from(self.1) + 0.0722 * f32::from(self.2))
            / 255.0
    }

    /// Readable text colour on top of this one.
    #[must_use]
    pub fn on(self) -> Self {
        if self.luminance() > 0.62 {
            INK
        } else {
            Self(255, 255, 255)
        }
    }

    fn with_alpha(self, a: f32) -> Color {
        Color::from_rgba8(self.0, self.1, self.2, alpha8(a))
    }
}

fn alpha8(a: f32) -> u8 {
    // Clamped to 0..=255 first, so the cast cannot truncate.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let v = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
    v
}

/// Pointer shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Style {
    /// A sleek classic arrow.
    #[default]
    Arrow,
    /// A rounded "multiplayer" pointer, like design-tool collaborators.
    Pointer,
    /// A soft dot with a ring: minimal and calm.
    Dot,
}

impl Style {
    pub const ALL: [Self; 3] = [Self::Arrow, Self::Pointer, Self::Dot];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Arrow => "arrow",
            Self::Pointer => "pointer",
            Self::Dot => "dot",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.name().eq_ignore_ascii_case(s))
    }

    /// Logical offset from the tip to the name tag's top-left corner.
    fn tag_anchor(self) -> (f32, f32) {
        let (x, y) = match self {
            Self::Arrow => (13.0, 21.0),
            Self::Pointer => (14.0, 16.0),
            Self::Dot => (11.0, 9.0),
        };
        (x * BODY, y * BODY)
    }

    /// Outline in logical units with the hotspot at the origin.
    fn path(self) -> Option<Path> {
        match self {
            Self::Arrow => polygon(&[
                (0.0, 0.0),
                (0.0, 17.0),
                (4.6, 13.2),
                (7.6, 20.2),
                (10.6, 18.9),
                (7.7, 12.1),
                (13.4, 12.1),
            ]),
            Self::Pointer => polygon(&[(0.0, 0.0), (16.0, 6.6), (8.6, 8.6), (6.6, 16.0)]),
            Self::Dot => PathBuilder::from_circle(0.0, 0.0, 6.5),
        }
    }
}

fn polygon(points: &[(f32, f32)]) -> Option<Path> {
    let mut pb = PathBuilder::new();
    let (first, rest) = points.split_first()?;
    pb.move_to(first.0, first.1);
    for p in rest {
        pb.line_to(p.0, p.1);
    }
    pb.close();
    pb.finish()
}

/// A rendered label: grayscale coverage (one byte per pixel).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub width: u32,
    pub height: u32,
    pub coverage: Vec<u8>,
}

/// The label tinted with `rgb`, premultiplied, ready to blit.
#[must_use]
pub fn tint_label(label: &Label, rgb: Rgb) -> Option<Pixmap> {
    let mut pm = Pixmap::new(label.width.max(1), label.height.max(1))?;
    for (px, &cov) in pm
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(&label.coverage)
    {
        let a = u32::from(cov);
        // Premultiplied: each channel scaled by coverage; fits in u8.
        #[allow(clippy::cast_possible_truncation)]
        let pre = |c: u8| (u32::from(c) * a / 255) as u8;
        px[0] = pre(rgb.0);
        px[1] = pre(rgb.1);
        px[2] = pre(rgb.2);
        px[3] = cov;
    }
    Some(pm)
}

/// Canvas size in device pixels for `scale` and an optional tag of
/// `tag` device pixels (label width, height).
#[must_use]
pub fn canvas_size(style: Style, scale: f32, tag: Option<(u32, u32)>) -> (u32, u32) {
    let pad = TIP_PAD * scale;
    let (ax, ay) = style.tag_anchor();
    #[allow(clippy::cast_precision_loss)]
    let (tw, th) = tag.map_or((0.0, 0.0), |(w, h)| {
        (
            w as f32 + 2.0 * TAG_PAD_X * scale,
            h as f32 + 2.0 * TAG_PAD_Y * scale,
        )
    });
    let w = (pad + (ax * scale + tw).max(pad) + TAG_GAP * scale).ceil();
    let h = (pad + (ay * scale + th).max(pad) + TAG_GAP * scale).ceil();
    // Positive, bounded by a few hundred pixels: the casts are exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    (w as u32, h as u32)
}

/// Everything that changes between two frames.
pub struct Frame<'a> {
    pub style: Style,
    pub color: Rgb,
    /// Device pixels per logical pixel (monitor DPI / 96).
    pub scale: f32,
    /// Extra float offset of the body, logical px.
    pub offset: (f32, f32),
    pub tilt: f32,
    pub squish: f32,
    /// Ripple radius factor and alpha, both 0..1.
    pub ripple: Option<(f32, f32)>,
    /// Global fade, 0..1.
    pub alpha: f32,
    /// Tinted label pixmap and the tag's own opacity.
    pub tag: Option<(&'a Pixmap, f32)>,
}

/// Paint one frame. The tip sits at `(TIP_PAD, TIP_PAD) * scale`.
#[allow(clippy::too_many_lines)] // one linear sequence of layers
pub fn paint(pm: &mut Pixmap, f: &Frame<'_>) {
    pm.fill(Color::TRANSPARENT);
    if f.alpha <= 0.0 {
        return;
    }
    let s = f.scale;
    let tip = (TIP_PAD * s, TIP_PAD * s);
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };

    if let Some((k, a)) = f.ripple
        && let Some(ring) = PathBuilder::from_circle(tip.0, tip.1, (6.0 + 22.0 * k) * s)
    {
        paint.set_color(f.color.with_alpha(0.14 * a * f.alpha));
        pm.fill_path(
            &ring,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        paint.set_color(f.color.with_alpha(0.9 * a * f.alpha));
        let stroke = Stroke {
            width: 2.2 * s,
            ..Stroke::default()
        };
        pm.stroke_path(&ring, &paint, &stroke, Transform::identity(), None);
    }

    let body = Transform::from_translate(tip.0 + f.offset.0 * s, tip.1 + f.offset.1 * s)
        .pre_concat(Transform::from_rotate(f.tilt))
        .pre_scale(s * f.squish * BODY, s * f.squish * BODY);
    if let Some(path) = f.style.path() {
        let round = |width: f32| Stroke {
            width,
            line_join: LineJoin::Round,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        // Soft glow in the session colour, widest first.
        for (width, a) in [(11.0, 0.08), (7.0, 0.14), (4.5, 0.22)] {
            paint.set_color(f.color.with_alpha(a * f.alpha));
            pm.stroke_path(&path, &paint, &round(width), body, None);
        }
        // Drop shadow, then white outline, then the colour fill.
        paint.set_color(Color::from_rgba8(0, 0, 0, alpha8(0.30 * f.alpha)));
        pm.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            body.pre_translate(0.6, 1.4),
            None,
        );
        paint.set_color(Color::from_rgba8(255, 255, 255, alpha8(f.alpha)));
        pm.stroke_path(&path, &paint, &round(3.0), body, None);
        paint.set_color(f.color.with_alpha(f.alpha));
        pm.fill_path(&path, &paint, FillRule::Winding, body, None);
        if f.style == Style::Dot
            && let Some(halo) = PathBuilder::from_circle(0.0, 0.0, 11.0)
        {
            paint.set_color(f.color.with_alpha(0.55 * f.alpha));
            pm.stroke_path(&halo, &paint, &round(1.4), body, None);
        }
    }

    if let Some((label, tag_alpha)) = f.tag {
        let a = tag_alpha * f.alpha;
        if a > 0.0 {
            let (ax, ay) = f.style.tag_anchor();
            #[allow(clippy::cast_precision_loss)]
            let (lw, lh) = (label.width() as f32, label.height() as f32);
            let x = tip.0 + (ax + f.offset.0) * s;
            let y = tip.1 + (ay + f.offset.1) * s;
            let w = lw + 2.0 * TAG_PAD_X * s;
            let h = lh + 2.0 * TAG_PAD_Y * s;
            if let Some(pill) = pill(x, y, w, h) {
                paint.set_color(Color::from_rgba8(255, 255, 255, alpha8(0.9 * a)));
                let edge = Stroke {
                    width: 1.5 * s,
                    ..Stroke::default()
                };
                pm.stroke_path(&pill, &paint, &edge, Transform::identity(), None);
                paint.set_color(f.color.with_alpha(a));
                pm.fill_path(
                    &pill,
                    &paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            }
            let text = PixmapPaint {
                opacity: a,
                ..PixmapPaint::default()
            };
            // Device pixels; rounding keeps the glyphs crisp.
            #[allow(clippy::cast_possible_truncation)]
            pm.draw_pixmap(
                (x + TAG_PAD_X * s).round() as i32,
                (y + TAG_PAD_Y * s).round() as i32,
                label.as_ref(),
                &text,
                Transform::identity(),
                None,
            );
        }
    }
}

/// A fully rounded rectangle (stadium).
fn pill(x: f32, y: f32, w: f32, h: f32) -> Option<Path> {
    let r = h / 2.0;
    // Kappa for a quarter circle with cubic Beziers.
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.cubic_to(x + w, y + r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + r + k, x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Premultiplied RGBA -> premultiplied BGRA, for `UpdateLayeredWindow`.
pub fn to_bgra(rgba: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(rgba);
    for px in out.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
mod tests {
    use super::*;

    fn frame(style: Style, tag: Option<(&Pixmap, f32)>) -> Frame<'_> {
        Frame {
            style,
            color: Rgb(255, 45, 149),
            scale: 1.0,
            offset: (0.0, 0.0),
            tilt: 0.0,
            squish: 1.0,
            ripple: Some((0.5, 1.0)),
            alpha: 1.0,
            tag,
        }
    }

    fn alpha_at(pm: &Pixmap, x: u32, y: u32) -> u8 {
        pm.pixel(x, y)
            .map_or(0, tiny_skia::PremultipliedColorU8::alpha)
    }

    #[test]
    fn hex_colours_parse() {
        assert_eq!(Rgb::parse_hex("#ff2d95"), Some(Rgb(255, 45, 149)));
        assert_eq!(Rgb::parse_hex("00FF00"), Some(Rgb(0, 255, 0)));
        assert_eq!(Rgb::parse_hex("#fff"), None);
        assert_eq!(Rgb::parse_hex("#gg0000"), None);
    }

    #[test]
    fn tag_text_stays_readable() {
        assert_eq!(Rgb(255, 230, 0).on(), INK);
        assert_eq!(Rgb(30, 60, 200).on(), Rgb(255, 255, 255));
    }

    #[test]
    fn styles_round_trip_by_name() {
        for s in Style::ALL {
            assert_eq!(Style::parse(s.name()), Some(s));
        }
        assert_eq!(Style::parse("ARROW"), Some(Style::Arrow));
        assert_eq!(Style::parse("blob"), None);
    }

    #[test]
    fn every_style_paints_its_tip_and_leaves_corners_clear() {
        for style in Style::ALL {
            let (w, h) = canvas_size(style, 1.0, None);
            let mut pm = Pixmap::new(w, h).expect("pixmap");
            paint(&mut pm, &frame(style, None));
            let tip = TIP_PAD as u32;
            assert!(alpha_at(&pm, tip + 2, tip + 4) > 0, "{style:?} body");
            assert_eq!(alpha_at(&pm, 0, 0), 0, "{style:?} corner");
        }
    }

    #[test]
    fn tag_is_drawn_inside_the_canvas() {
        let label = Label {
            width: 40,
            height: 12,
            coverage: vec![255; 40 * 12],
        };
        let tinted = tint_label(&label, Rgb(255, 255, 255)).expect("label");
        let (w, h) = canvas_size(Style::Arrow, 1.0, Some((40, 12)));
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        paint(&mut pm, &frame(Style::Arrow, Some((&tinted, 1.0))));
        // Middle of the label text area.
        let x = (TIP_PAD + 13.0 * BODY + TAG_PAD_X + 20.0) as u32;
        let y = (TIP_PAD + 21.0 * BODY + TAG_PAD_Y + 6.0) as u32;
        assert!(x < w && y < h);
        assert_eq!(alpha_at(&pm, x, y), 255);
    }

    #[test]
    fn faded_out_frame_is_empty() {
        let (w, h) = canvas_size(Style::Dot, 2.0, None);
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let mut f = frame(Style::Dot, None);
        f.scale = 2.0;
        f.alpha = 0.0;
        paint(&mut pm, &f);
        assert!(pm.data().iter().all(|&b| b == 0));
    }

    #[test]
    fn bgra_swaps_red_and_blue() {
        let mut out = Vec::new();
        to_bgra(&[1, 2, 3, 4, 5, 6, 7, 8], &mut out);
        assert_eq!(out, vec![3, 2, 1, 4, 7, 6, 5, 8]);
    }
}
