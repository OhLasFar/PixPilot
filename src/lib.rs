//! `PixPilot`: an optional companion to
//! [PixTray](https://github.com/OhLasFar/pixtray) for explicitly
//! user-authorized agent input control on Windows, Linux (X11 and Wayland) and macOS.
//!
//! - [`session`]: the consent state shared through `session.json`,
//!   disabled by default, always a whole-desktop grant until stop.
//! - [`config`]: the persistent settings (`config.json`), including
//!   `bypass_all` which arms consent automatically at process start.
//! - [`state`]: state shared between the UI thread and the MCP worker.
//! - [`control`]: the tray-resident consent shell (the only place a
//!   session can be armed), the on-demand `WebView2` control window, the
//!   tray-icon armed-state indicator and the Ctrl+Alt+F10 emergency stop.
//! - [`fx`]: the painted tray icons.
//! - [`cursor`]: the agent's own on-screen cursor (name tag, colour,
//!   style) that glides to each action; the user's pointer stays theirs.
//! - [`agentdesk`]: the hidden agent desktop (`WinSta0\PixPilotAgent`)
//!   where an agent can work out of the user's way; [`viewer`] shows it
//!   live and [`returnbar`] brings the user home from full screen.
//! - [`webhost`]: the local `WebView2` host, adapted from the `PixTray`
//!   `webhost.rs` (GPL-3.0-or-later).
//! - [`mcp`]: the rmcp stdio server exposing the input tools.
//! - [`input`]: window enumeration, focus and input injection.
//! - [`integrity`]: the two Windows walls input cannot cross - the
//!   secure desktop (UAC, lock screen) and elevated processes - reported
//!   as explicit tool errors instead of silent drops.
//! - [`desktop_data`]: clipboard and screenshot access guarded by a
//!   whole-desktop grant.

pub mod config;
pub mod cursor;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod raster;
pub mod session;
pub mod state;

#[cfg(target_os = "windows")]
pub mod agentdesk;
#[cfg(target_os = "windows")]
pub mod control;
#[cfg(target_os = "windows")]
pub mod desktop_data;
pub mod elevated;
pub mod fx;
#[cfg(target_os = "windows")]
pub mod input;
pub mod integrity;
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub mod mcp;
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub mod report;
#[cfg(target_os = "windows")]
pub mod returnbar;
#[cfg(target_os = "windows")]
pub mod viewer;
#[cfg(target_os = "windows")]
pub mod webhost;

// Linux (X11): same module names and contracts as on Windows, so the
// MCP server is shared. See `src/linux/`.
#[cfg(target_os = "linux")]
#[path = "linux/agentdesk.rs"]
pub mod agentdesk;
#[cfg(target_os = "linux")]
#[path = "linux/control.rs"]
pub mod control;
#[cfg(target_os = "linux")]
#[path = "linux/desktop_data.rs"]
pub mod desktop_data;
#[cfg(target_os = "linux")]
#[path = "linux/input.rs"]
pub mod input;
#[cfg(target_os = "linux")]
#[path = "linux/viewer.rs"]
pub mod viewer;
#[cfg(target_os = "linux")]
pub mod linux {
    //! Shared plumbing for the Linux modules: X11 (also `XWayland`) and the
    //! Wayland desktop portals.
    pub mod portal;
    pub mod x11;
}

// macOS: CoreGraphics input, AppKit banner and cursor. See `src/macos/`.
// The agent desktop and its viewer share the Linux stubs.
#[cfg(target_os = "macos")]
#[path = "linux/agentdesk.rs"]
pub mod agentdesk;
#[cfg(target_os = "macos")]
#[path = "macos/control.rs"]
pub mod control;
#[cfg(target_os = "macos")]
#[path = "macos/desktop_data.rs"]
pub mod desktop_data;
#[cfg(target_os = "macos")]
#[path = "macos/input.rs"]
pub mod input;
#[cfg(target_os = "macos")]
#[path = "linux/viewer.rs"]
pub mod viewer;
#[cfg(target_os = "macos")]
pub mod macos {
    //! `CoreGraphics` and `AppKit` plumbing for the macOS modules.
    pub mod cg;
    pub mod ui;
}

pub use session::{ActiveGrant, Denial, GrantScope, SessionManager};
