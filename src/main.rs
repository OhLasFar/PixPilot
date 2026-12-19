//! `PixPilot.exe`: local-consent agent input control for Windows.
//!
//! Modes:
//! - `PixPilot.exe` (double-click): a tray-resident icon, single
//!   instance. The control window (setup + agent-control toggle) opens
//!   from the tray menu or a double click; closing it never quits.
//! - `PixPilot.exe mcp`: launched by an MCP client. Serves the real MCP
//!   on stdio plus the banner / cursor-ring / Ctrl+Alt+F10 sidecar in the
//!   same process. It never opens the control window (issue #1): consent
//!   is armed through the resident instance or the tray icon. The client
//!   disconnect exits this process but never revokes the user's grant.
//! - `PixPilot.exe mcp --headless`: real MCP on stdio for CI, with no UI
//!   and therefore no way to ever grant input.
//!
//! stdout is reserved for the MCP protocol; diagnostics go to stderr.

// A GUI app: no console window on double-click; stdio pipes still work
// when an MCP client launches `PixPilot.exe mcp`.
#![windows_subsystem = "windows"]

use std::sync::Arc;

use pixpilot::state::Shared;

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match refs.as_slice() {
        [] => pixpilot::control::run(
            &Shared::new(false, false),
            pixpilot::control::Mode::Resident,
        ),
        ["mcp"] => {
            let shared = Shared::new(true, false);
            // `connected` stays false until the rmcp handshake completes
            // inside `PilotServer::run`.
            let worker = Arc::clone(&shared);
            std::thread::spawn(move || {
                let _ = pixpilot::mcp::PilotServer::run(Arc::clone(&worker));
                // Client disconnected (stdin closed): exit the process.
                // The armed grant survives: it is the user's consent,
                // not the client's session.
                pixpilot::control::request_quit(&worker);
            });
            pixpilot::control::run(&shared, pixpilot::control::Mode::Agent)
        }
        ["mcp", "--headless"] => pixpilot::mcp::PilotServer::run(Shared::new(true, true)),
        _ => {
            eprintln!("usage: PixPilot.exe [mcp [--headless]]");
            2
        }
    }
}
