//! `PixPilot`: an optional companion to
//! [PixTray](https://github.com/OhLasFar/pixtray) for explicitly
//! user-authorized agent input control on Windows.
//!
//! - [`session`]: the in-memory consent state machine, disabled by default.
//! - [`state`]: state shared between the UI thread and the MCP worker.
//! - [`control`]: the local `WebView2` consent window (the only place a
//!   session can be granted), the always-on-top activity indicator and the
//!   Ctrl+Alt+F10 emergency stop hotkey.
//! - [`webhost`]: the local `WebView2` host, adapted from the `PixTray`
//!   `webhost.rs` (GPL-3.0-or-later).
//! - [`mcp`]: the rmcp stdio server exposing the input tools.
//! - [`input`]: window enumeration, focus and input injection.
//! - [`desktop_data`]: clipboard and screenshot access guarded by a
//!   whole-desktop grant.

pub mod session;
pub mod state;

#[cfg(target_os = "windows")]
pub mod control;
#[cfg(target_os = "windows")]
pub mod desktop_data;
#[cfg(target_os = "windows")]
pub mod input;
#[cfg(target_os = "windows")]
pub mod mcp;
#[cfg(target_os = "windows")]
pub mod webhost;

pub use session::{ActiveGrant, Denial, GrantScope, SessionManager};
