use std::time::Instant;

use pixpilot::{SessionManager, Target};

fn main() {
    let mgr = SessionManager::new();
    let probe = Target {
        app: "example.exe".to_string(),
    };
    let status = if mgr.is_authorized(&probe, Instant::now()) {
        "authorized"
    } else {
        "disabled (no consent granted)"
    };
    println!("PixPilot prototype: input control is {status}.");
    println!("No input injection, MCP server, or persistence is implemented yet.");
}
