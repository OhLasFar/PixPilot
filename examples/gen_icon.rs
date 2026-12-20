//! Regenerate `packaging/windows/pixpilot.ico` from the same painter as
//! the tray icon (`fx::icon_rgba`): a cursor-arrow on the brand tile.
//!
//! `cargo run --example gen_icon`
//!
//! The .ico holds PNG-compressed images (Vista+): 16, 24, 32, 48 and 256
//! px, so the exe, the taskbar, the installer and alt-tab all get a crisp
//! icon.

/// `png` is already a dependency; the example shares it.
use png::Encoder;

const SIZES: [u32; 5] = [16, 24, 32, 48, 256];
const OUT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/packaging/windows/pixpilot.ico"
);

fn png_rgba(side: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = Encoder::new(&mut out, side, side);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().expect("png header");
        w.write_image_data(rgba).expect("png data");
    }
    out
}

fn main() {
    // ICO header: reserved, type (1 = icon), image count.
    let mut ico = Vec::new();
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&u16::try_from(SIZES.len()).unwrap_or(u16::MAX).to_le_bytes());
    // Directory entries then payloads.
    let mut entries = Vec::new();
    let mut payload = Vec::new();
    let mut offset = 6u32 + 16 * u32::try_from(SIZES.len()).unwrap_or(u32::MAX);
    for side in SIZES {
        // The unarmed tile: the exe icon is the product, not a state.
        let png = png_rgba(side, &pixpilot::fx::icon_rgba(side as usize, false));
        let dim = u8::try_from(side).unwrap_or(0); // 256 -> 0
        entries.extend_from_slice(&[
            dim, dim, 0, // no palette
            0, // reserved
        ]);
        entries.extend_from_slice(&1u16.to_le_bytes()); // planes
        entries.extend_from_slice(&32u16.to_le_bytes()); // bpp
        entries.extend_from_slice(&u32::try_from(png.len()).unwrap_or(u32::MAX).to_le_bytes());
        entries.extend_from_slice(&offset.to_le_bytes());
        offset += u32::try_from(png.len()).unwrap_or(u32::MAX);
        payload.extend_from_slice(&png);
    }
    ico.extend_from_slice(&entries);
    ico.extend_from_slice(&payload);
    std::fs::write(OUT, &ico).expect("write pixpilot.ico");
    eprintln!("wrote {OUT} ({} bytes)", ico.len());
}
