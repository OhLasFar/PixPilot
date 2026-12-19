//! `PixPilot.exe`: local-consent agent input control for Windows.
//!
//! Modes:
//! - `PixPilot.exe` (double-click): the control window with setup
//!   instructions. `connected` is `false`, so nothing can be granted.
//! - `PixPilot.exe mcp`: launched by an MCP client. Serves the real MCP
//!   on stdio (disabled until the user grants) plus the control window in
//!   the same process. stdin close or window close exits the process.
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
        [] => pixpilot::control::run(&Shared::new(false, false)),
        ["mcp"] => {
            let shared = Shared::new(true, false);
            // `connected` stays false until the rmcp handshake completes
            // inside `PilotServer::run`.
            let worker = Arc::clone(&shared);
            std::thread::spawn(move || {
                let _ = pixpilot::mcp::PilotServer::run(Arc::clone(&worker));
                // Client disconnected (stdin closed): exit the process.
                pixpilot::control::request_quit(&worker);
            });
            pixpilot::control::run(&shared)
        }
        ["mcp", "--headless"] => pixpilot::mcp::PilotServer::run(Shared::new(true, true)),
        _ => {
            eprintln!("usage: PixPilot.exe [mcp [--headless]]");
            2
        }
    }
}
