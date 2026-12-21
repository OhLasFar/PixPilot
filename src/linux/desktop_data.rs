//! Linux (X11) clipboard and screenshot access, guarded like the
//! Windows backend: every call needs a live whole-desktop grant and
//! re-checks it before returning data. Errors never contain clipboard
//! contents.

use std::sync::Mutex;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder};

use crate::linux::x11;

/// Clipboard text cap, same order of magnitude as on Windows.
const MAX_CLIPBOARD_TEXT_BYTES: usize = 1 << 20;
/// Largest screenshot accepted (8K x 4K x 2 monitors, roughly).
const MAX_CAPTURE_PIXELS: u64 = 80_000_000;

fn require(authorized: &dyn Fn() -> bool) -> Result<(), String> {
    if authorized() {
        Ok(())
    } else {
        Err(String::from("authorization was revoked"))
    }
}

/// X11 selections are served by their owner: the clipboard object must
/// outlive a write so other apps can still paste after the call.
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

/// File lists on the clipboard are not available on Linux yet.
pub fn write_files(_paths: &[String], authorized: &dyn Fn() -> bool) -> Result<(), String> {
    require(authorized)?;
    Err(String::from(
        "UNSUPPORTED_ON_PLATFORM: clipboard_files is not available on Linux yet",
    ))
}

/// Capture the whole X11 screen (every monitor) as one PNG. The agent
/// cursor is hidden for the capture unless the user shows it.
pub fn screenshot(authorized: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
    require(authorized)?;
    let (conn, root) = x11::connect()?;
    let geo = conn
        .get_geometry(root)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    let (w, h) = (geo.width, geo.height);
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_CAPTURE_PIXELS {
        return Err(String::from("invalid capture size"));
    }
    let bpp = conn
        .setup()
        .pixmap_formats
        .iter()
        .find(|f| f.depth == geo.depth)
        .map_or(0, |f| f.bits_per_pixel);
    if bpp != 32 {
        return Err(format!(
            "unsupported screen format ({} bits per pixel at depth {})",
            bpp, geo.depth
        ));
    }
    let msb_first = conn.setup().image_byte_order == ImageOrder::MSB_FIRST;
    let image = crate::cursor::hidden_for_capture(|| {
        conn.get_image(ImageFormat::Z_PIXMAP, root, 0, 0, w, h, u32::MAX)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())
    })?;
    require(authorized)?;
    let mut rgba = image.data;
    if rgba.len() != usize::from(w) * usize::from(h) * 4 {
        return Err(String::from("unexpected screen image size"));
    }
    for px in rgba.as_chunks_mut::<4>().0 {
        let [p0, p1, p2, p3] = *px;
        // LSB first: B G R X; MSB first: X R G B.
        *px = if msb_first {
            [p1, p2, p3, 255]
        } else {
            [p2, p1, p0, 255]
        };
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, u32::from(w), u32::from(h));
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&rgba).map_err(|e| e.to_string())?;
    }
    drop(conn);
    require(authorized)?;
    Ok(png)
}
