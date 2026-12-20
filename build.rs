//! Embeds the application icon (`packaging/windows/pixpilot.ico`, resource
//! id 1) so the exe, the taskbar, alt-tab and the installer show the
//! `PixPilot` tile. Regenerate the icon with `cargo run --example gen_icon`
//! (same painter as the tray icon).

fn main() {
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id("packaging/windows/pixpilot.ico", "1");
        res.compile().expect("failed to embed PixPilot.exe icon");
    }
}
