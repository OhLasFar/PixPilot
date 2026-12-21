//! macOS clipboard and screenshot access, guarded like the other
//! backends: every call needs a live whole-desktop grant and re-checks it
//! before returning data. Errors never contain clipboard contents.

#![allow(clippy::doc_markdown)]

use std::sync::Mutex;

use crate::macos::cg;

const MAX_CLIPBOARD_TEXT_BYTES: usize = 1 << 20;
/// Largest composed screenshot (in points).
const MAX_CAPTURE_PIXELS: u64 = 80_000_000;

fn require(authorized: &dyn Fn() -> bool) -> Result<(), String> {
    if authorized() {
        Ok(())
    } else {
        Err(String::from("authorization was revoked"))
    }
}

fn with_clipboard<T>(
    f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, String>,
) -> Result<T, String> {
    static CLIPBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);
    let mut slot = CLIPBOARD
        .lock()
        .map_err(|_| String::from("clipboard unavailable"))?;
    if slot.is_none() {
        *slot = Some(arboard::Clipboard::new().map_err(|_| String::from("clipboard unavailable"))?);
    }
    let clip = slot.as_mut().ok_or("clipboard unavailable")?;
    f(clip)
}

/// Read the clipboard text.
pub fn read_text(authorized: &dyn Fn() -> bool) -> Result<String, String> {
    require(authorized)?;
    let text = with_clipboard(|c| {
        c.get_text()
            .map_err(|_| String::from("clipboard has no text"))
    })?;
    if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(String::from("clipboard text unavailable"));
    }
    require(authorized)?;
    Ok(text)
}

/// Write `text` to the clipboard.
pub fn write_text(text: &str, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    require(authorized)?;
    if text.contains('\0') {
        return Err(String::from("text contains a null character"));
    }
    if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(String::from("text too large"));
    }
    with_clipboard(|c| {
        c.set_text(text.to_owned())
            .map_err(|_| String::from("clipboard write failed"))
    })
}

/// File lists on the clipboard are not available on macOS yet.
pub fn write_files(_paths: &[String], authorized: &dyn Fn() -> bool) -> Result<(), String> {
    require(authorized)?;
    Err(String::from(
        "UNSUPPORTED_ON_PLATFORM: clipboard_files is not available on macOS yet",
    ))
}

/// Every display as one PNG in global points: `screencapture` writes one
/// file per display (Retina captures are scaled back to points), then the
/// images are laid out like the displays. The agent cursor never shows:
/// its window is excluded from captures.
pub fn screenshot(authorized: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
    require(authorized)?;
    if !cg::screen_recording(true) {
        return Err(String::from(
            "macOS has not allowed PixPilot to record the screen: enable it in System Settings > Privacy & Security > Screen & System Audio Recording (for the app that runs PixPilot, e.g. your terminal), then retry",
        ));
    }
    let displays = cg::displays();
    if displays.is_empty() {
        return Err(String::from("no display"));
    }
    let left = displays.iter().map(|d| d.1.0).min().unwrap_or(0);
    let top = displays.iter().map(|d| d.1.1).min().unwrap_or(0);
    let right = displays.iter().map(|d| d.1.0 + d.1.2).max().unwrap_or(0);
    let bottom = displays.iter().map(|d| d.1.1 + d.1.3).max().unwrap_or(0);
    let (w, h) = (
        u32::try_from(right - left).map_err(|_| "invalid capture size")?,
        u32::try_from(bottom - top).map_err(|_| "invalid capture size")?,
    );
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_CAPTURE_PIXELS {
        return Err(String::from("invalid capture size"));
    }

    let dir = std::env::temp_dir().join(format!("pixpilot-shot-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let files: Vec<_> = (0..displays.len())
        .map(|i| dir.join(format!("{i}.png")))
        .collect();
    let status = std::process::Command::new("/usr/sbin/screencapture")
        .args(["-x", "-t", "png"])
        .args(&files)
        .status();
    let images: Vec<std::io::Result<Vec<u8>>> = files.iter().map(std::fs::read).collect();
    let _ = std::fs::remove_dir_all(&dir);
    match status {
        Ok(s) if s.success() => {}
        _ => return Err(String::from("screencapture failed")),
    }
    require(authorized)?;

    let mut canvas = vec![0u8; w as usize * h as usize * 4];
    for ((_, (dx, dy, dw, dh)), bytes) in displays.iter().zip(images) {
        let Ok(bytes) = bytes else { continue };
        let Some((rgba, iw, ih)) = decode(&bytes) else {
            continue;
        };
        let (dw, dh) = (
            u32::try_from(*dw).unwrap_or(0),
            u32::try_from(*dh).unwrap_or(0),
        );
        let (rgba, iw, ih) = match crate::raster::hidpi_factor((iw, ih), (dw, dh)) {
            Some(k) => crate::raster::downscale_rgba(&rgba, iw, ih, k),
            None => (rgba, iw, ih),
        };
        let (ox, oy) = (
            usize::try_from(dx - left).unwrap_or(0),
            usize::try_from(dy - top).unwrap_or(0),
        );
        let (cw, iw) = (w as usize, iw as usize);
        let rows = (ih as usize).min((h as usize).saturating_sub(oy));
        for row in 0..rows {
            let width = iw.min(cw.saturating_sub(ox));
            let src = &rgba[row * iw * 4..(row * iw + width) * 4];
            let at = ((oy + row) * cw + ox) * 4;
            canvas[at..at + width * 4].copy_from_slice(src);
        }
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer
            .write_image_data(&canvas)
            .map_err(|e| e.to_string())?;
    }
    require(authorized)?;
    Ok(png)
}

/// PNG bytes to RGBA.
fn decode(png_bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => data
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect(),
        _ => return None,
    };
    Some((rgba, info.width, info.height))
}
