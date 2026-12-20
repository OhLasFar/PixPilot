//! `PixPilot`: an optional companion to
//! [PixTray](https://github.com/OhLasFar/pixtray) for explicitly
//! user-authorized agent input control on Windows.
//!
//! - [`session`]: the consent state shared through `session.json`,
//!   disabled by default, always a whole-desktop grant until stop.
//! - [`state`]: state shared between the UI thread and the MCP worker.
//! - [`control`]: the tray-resident consent shell (the only place a
//!   session can be armed), the on-demand `WebView2` control window, the
//!   always-on-top activity banner and the Ctrl+Alt+F10 emergency stop.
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
//! - [`desktop_data`]: clipboard and screenshot access guarded by a
//!   whole-desktop grant.

pub mod cursor;
pub mod session;
pub mod state;

#[cfg(target_os = "windows")]
pub mod agentdesk;
#[cfg(target_os = "windows")]
pub mod control;
#[cfg(target_os = "windows")]
pub mod desktop_data;
#[cfg(target_os = "windows")]
pub mod fx;
#[cfg(target_os = "windows")]
pub mod input;
#[cfg(target_os = "windows")]
pub mod mcp;
#[cfg(target_os = "windows")]
pub mod report;
#[cfg(target_os = "windows")]
pub mod returnbar;
#[cfg(target_os = "windows")]
pub mod viewer;
#[cfg(target_os = "windows")]
pub mod webhost;

pub use session::{ActiveGrant, Denial, GrantScope, SessionManager};
