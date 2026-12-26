//! `PixPilot.exe`: local-consent agent input control for Windows.
//!
//! Modes:
//! - `PixPilot.exe` (double-click): a tray-resident icon, single
//!   instance. The settings surface (agent-control toggle + state)
//!   opens from the tray menu or a double click: `PixTray`'s Extensions
//!   page when `PixTray` is installed, `PixPilot`'s own control window
//!   otherwise; closing it never quits.
//! - `PixPilot.exe mcp`: launched by an MCP client. Serves the real MCP
//!   on stdio plus the banner / cursor-ring / Ctrl+Alt+F10 sidecar in the
//!   same process. It never opens the control window (issue #1): consent
//!   is armed through the resident instance or the tray icon - or by the
//!   process itself at start when `bypass_all` is set. The client
//!   disconnect exits this process but never revokes the user's grant.
//! - `PixPilot.exe mcp --headless`: real MCP on stdio for CI, with no UI
//!   and therefore no way to ever grant input - unless `bypass_all` is
//!   set in `config.json`, which still requires a sibling `PixPilot`
//!   holding the emergency stop.
//! - `PixPilot.exe arm | stop | state | quit`: the one-shot control
//!   contract for a local UI (`PixTray`'s Extensions page). `arm` grants
//!   consent only while an interactive `PixPilot` holds the emergency
//!   stop; `stop` revokes; `state` prints one JSON line; `quit` asks
//!   the resident to exit.
//!
//! stdout is reserved for the MCP protocol and `state`; diagnostics go
//! to stderr.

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
            // An elevated resident (issue #35) serves an elevated `mcp`
            // over a named pipe: this medium process then only pumps
            // bytes and every action is injected at High integrity.
            if pixpilot::elevated::relay() {
                return 0;
            }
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
        ["mcp", "--headless"] => {
            if pixpilot::elevated::relay() {
                return 0;
            }
            pixpilot::mcp::PilotServer::run(Shared::new(true, true))
        }
        // Control contract for PixTray and any local UI: no window
        // handles needed, just the session file and named mutexes.
        ["arm"] => pixpilot::control::arm_cli(),
        ["stop"] => pixpilot::control::stop_cli(),
        ["state"] => pixpilot::control::state_cli(),
        ["quit"] => pixpilot::control::quit_cli(),
        // One-time setup (issue #35): a logon task that starts the
        // resident elevated, then every `mcp` relays its actions to an
        // elevated sibling so elevated targets are reachable too.
        ["setup-elevated"] => pixpilot::elevated::setup_cli(false, false),
        ["setup-elevated", "--remove"] => pixpilot::elevated::setup_cli(true, false),
        ["setup-elevated", "--elevated-child"] => pixpilot::elevated::setup_cli(false, true),
        ["setup-elevated", "--remove", "--elevated-child"]
        | ["setup-elevated", "--elevated-child", "--remove"] => {
            pixpilot::elevated::setup_cli(true, true)
        }
        _ => {
            eprintln!(
                "usage: PixPilot.exe [mcp [--headless] | arm | stop | state | quit | setup-elevated [--remove]]"
            );
            2
        }
    }
}
