//! Pixels shared by the Linux and macOS backends (Windows uses GDI):
//! the name-tag text rasterized with a system font through `fontdue`,
//! and the integer `HiDPI` downscale that brings a capture back to the
//! logical coordinates the input tools use.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::case_sensitive_file_extension_comparisons
)]

use std::path::Path;
use std::sync::OnceLock;

use crate::cursor::paint::Label;

/// Bold sans fonts commonly installed on Linux desktops and macOS.
#[cfg(not(target_os = "macos"))]
const FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
    "/usr/share/fonts/noto/NotoSans-Bold.ttf",
    "/usr/share/fonts/google-noto/NotoSans-Bold.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    "/usr/share/fonts/liberation/LiberationSans-Bold.ttf",
    "/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf",
];
#[cfg(target_os = "macos")]
const FONT_CANDIDATES: &[&str] = &[
    "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
    "/Library/Fonts/Arial Bold.ttf",
    "/System/Library/Fonts/Supplemental/Verdana Bold.ttf",
    "/System/Library/Fonts/Supplemental/Tahoma Bold.ttf",
];
#[cfg(target_os = "macos")]
const FONT_DIR: &str = "/System/Library/Fonts";
#[cfg(not(target_os = "macos"))]
const FONT_DIR: &str = "/usr/share/fonts";

fn font() -> Option<&'static fontdue::Font> {
    static FONT: OnceLock<Option<fontdue::Font>> = OnceLock::new();
    FONT.get_or_init(|| {
        let path = FONT_CANDIDATES
            .iter()
            .map(Path::new)
            .find(|p| p.is_file())
            .map(Path::to_path_buf)
            .or_else(|| find_font(Path::new(FONT_DIR), 0))?;
        let bytes = std::fs::read(path).ok()?;
        fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok()
    })
    .as_ref()
}

/// Any `*Sans*Bold*.ttf` under `dir` (bounded depth).
fn find_font(dir: &Path, depth: u32) -> Option<std::path::PathBuf> {
    if depth > 4 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut dirs = Vec::new();
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            dirs.push(p);
        } else if let Some(name) = p.file_name().and_then(|n| n.to_str())
            && name.ends_with(".ttf")
            && name.contains("Sans")
            && name.contains("Bold")
            && !name.contains("Mono")
        {
            return Some(p);
        }
    }
    dirs.into_iter().find_map(|d| find_font(&d, depth + 1))
}

/// Grayscale coverage of `text` at `px` pixels, or `None` without a
/// usable system font (the tag then shows no text).
pub fn label(text: &str, px: f32) -> Option<Label> {
    let font = font()?;
    let line = font.horizontal_line_metrics(px)?;
    let glyphs: Vec<_> = text.chars().map(|c| font.rasterize(c, px)).collect();
    let width: f32 = glyphs.iter().map(|(m, _)| m.advance_width).sum();
    // Small positive pixel sizes: the casts are exact enough.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (w, h) = (
        width.ceil().max(1.0) as usize,
        (line.ascent - line.descent).ceil().max(1.0) as usize,
    );
    let mut coverage = vec![0u8; w * h];
    let mut pen = 0.0f32;
    for (m, bitmap) in &glyphs {
        // Glyph origin: pen position, baseline at `ascent`.
        #[allow(clippy::cast_possible_truncation)]
        let gx = (pen.round() as i32) + m.xmin;
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        let gy = (line.ascent.round() as i32) - (m.height as i32 + m.ymin);
        for row in 0..m.height {
            for col in 0..m.width {
                #[allow(clippy::cast_possible_wrap)]
                let (x, y) = (gx + col as i32, gy + row as i32);
                #[allow(clippy::cast_sign_loss)]
                if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h {
                    let dst = y as usize * w + x as usize;
                    coverage[dst] = coverage[dst].max(bitmap[row * m.width + col]);
                }
            }
        }
        pen += m.advance_width;
    }
    Some(Label {
        width: u32::try_from(w).ok()?,
        height: u32::try_from(h).ok()?,
        coverage,
    })
}

/// Integer `HiDPI` factor between a screenshot and the logical layout.
#[must_use]
pub fn hidpi_factor(image: (u32, u32), logical: (u32, u32)) -> Option<u32> {
    let (iw, ih) = image;
    let (lw, lh) = logical;
    if lw == 0 || lh == 0 || iw <= lw || iw % lw != 0 {
        return None;
    }
    let k = iw / lw;
    (k >= 2 && ih == lh * k).then_some(k)
}

/// Box-filter an RGBA image down by an integer factor `k`.
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn downscale_rgba(rgba: &[u8], w: u32, h: u32, k: u32) -> (Vec<u8>, u32, u32) {
    let (ow, oh) = (w / k, h / k);
    let (w, k) = (w as usize, k as usize);
    let mut out = vec![0u8; ow as usize * oh as usize * 4];
    let n = u32::try_from(k * k).unwrap_or(1);
    for oy in 0..oh as usize {
        for ox in 0..ow as usize {
            let mut acc = [0u32; 4];
            for dy in 0..k {
                for dx in 0..k {
                    let i = ((oy * k + dy) * w + ox * k + dx) * 4;
                    for c in 0..4 {
                        acc[c] += u32::from(rgba[i + c]);
                    }
                }
            }
            let o = (oy * ow as usize + ox) * 4;
            for c in 0..4 {
                out[o + c] = u8::try_from(acc[c] / n).unwrap_or(u8::MAX);
            }
        }
    }
    (out, ow, oh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidpi_screenshots_scale_back_to_logical_pixels() {
        assert_eq!(hidpi_factor((3840, 2160), (1920, 1080)), Some(2));
        assert_eq!(hidpi_factor((1920, 1080), (1920, 1080)), None);
        assert_eq!(hidpi_factor((2880, 1620), (1920, 1080)), None);
        let px = [
            0, 0, 0, 255, 200, 100, 40, 255, 0, 0, 0, 255, 200, 100, 40, 255,
        ];
        let (out, w, h) = downscale_rgba(&px, 2, 2, 2);
        assert_eq!((w, h), (1, 1));
        assert_eq!(out, vec![100, 50, 20, 255]);
    }
}
