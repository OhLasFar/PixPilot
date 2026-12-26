//! Elevated-at-logon setup and the `mcp` elevation relay (issue #35).
//!
//! An agent that needs to drive elevated apps (`FanControl`, Regedit,
//! admin tools) gets `ELEVATED_TARGET` from a medium-integrity
//! `PixPilot.exe mcp` - and a UAC prompt it cannot click. The standard
//! answer is `FanControl`'s own: a Scheduled Task with `At log on` +
//! `Run with highest privileges` starts the resident elevated at every
//! boot, forever, with zero prompts. `setup-elevated` performs the
//! one-time registration (UAC exactly once, through `runas`).
//!
//! That alone is not enough: the resident only holds consent and the
//! emergency stop - every `mcp` child injects input itself, so a
//! medium `mcp` stays medium. The relay closes the loop:
//!
//! * An elevated resident serves `\\.\pipe\PixPilot-ElevatedMCP-<session>`.
//! * A medium `mcp` that sees the `elevated` marker connects; the
//!   resident verifies the client is this very `PixPilot.exe`, spawns
//!   `PixPilot.exe mcp` elevated with its stdio on the pipe and the
//!   medium process just pumps bytes. All input is then injected by
//!   the elevated sibling, and `ELEVATED_TARGET` goes away without a
//!   single prompt.
//! * No marker / refused / timed out: the `mcp` runs normally on its
//!   own integrity - nothing regresses for non-elevated installs.
//!
//! SAFETY (whole module): handles are ours and closed on every path;
//! the pipe's SDDL carries a Low mandatory label so a medium client
//! may write to a pipe created at High integrity.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

#[cfg(target_os = "windows")]
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
#[cfg(target_os = "windows")]
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
#[cfg(target_os = "windows")]
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcessId, OpenProcess, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, STARTF_USESTDHANDLES,
    STARTUPINFOW,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::UI::Shell::ShellExecuteW;

/// The scheduled task `setup-elevated` registers: the exact pattern
/// `FanControl` and `MSI Afterburner` use for prompt-free elevated start.
#[cfg(target_os = "windows")]
const TASK_NAME: &str = "PixPilot Elevated";

/// Marker file an elevated resident drops in `session_dir()`: its
/// presence plus a live pid is the `mcp` relay's green light.
#[cfg(target_os = "windows")]
const MARKER: &str = "elevated";

/// Pipe instances and stdio move bytes in chunks of this size.
#[cfg(target_os = "windows")]
const CHUNK: usize = 64 * 1024;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `usize` -> `u32` for Win32 length parameters, saturating.
#[cfg(target_os = "windows")]
fn cap32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

// ---- marker --------------------------------------------------------------

/// `session_dir()/elevated` -> pid when an elevated resident declared
/// itself and is still alive.
#[cfg(target_os = "windows")]
fn elevated_resident_pid() -> Option<u32> {
    let text = std::fs::read_to_string(crate::session::session_dir().join(MARKER)).ok()?;
    let pid: u32 = text.trim().parse().ok()?;
    crate::integrity::pid_alive(pid).then_some(pid)
}

/// Write/remove the marker for this resident, called from
/// `control::run`/`teardown` on the resident path.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn mark_resident(armed: bool) {
    let path = crate::session::session_dir().join(MARKER);
    if armed && crate::integrity::self_elevated() {
        let _ = std::fs::create_dir_all(crate::session::session_dir());
        // SAFETY: no arguments, cannot fail.
        let pid = unsafe { GetCurrentProcessId() };
        let _ = std::fs::write(&path, format!("{pid}"));
        return;
    }
    // Remove only our own marker or a stale one (its pid is dead): a
    // marker naming another live process belongs to that resident.
    let mine = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| t.trim().parse::<u32>().ok());
    // SAFETY: no arguments, cannot fail.
    let me = unsafe { GetCurrentProcessId() };
    let drop = mine.is_some_and(|pid| pid == me || !crate::integrity::pid_alive(pid));
    if drop {
        let _ = std::fs::remove_file(&path);
    }
}

// ---- the pipe -------------------------------------------------------------

/// `\\.\pipe\PixPilot-ElevatedMCP-<session>` - one pipe per session so
/// two logged-in users cannot cross-feed.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn pipe_name() -> String {
    let mut session = 0u32;
    // SAFETY: `session` is a valid out pointer we own.
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &raw mut session);
    }
    format!("\\\\.\\pipe\\PixPilot-ElevatedMCP-{session}")
}

/// Serve the elevation pipe: for each verified `PixPilot` client,
/// spawn an elevated `mcp` whose stdio is the pipe, then listen again.
/// Runs on a dedicated thread of the elevated resident.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn serve() {
    let name = wide(&pipe_name());
    // Low mandatory label + everyone full access: a medium-integrity
    // client may open and write the pipe created at High integrity.
    // The client check in `client_is_pixpilot` is what gates access.
    let sddl = wide("S:(ML;;NW;;;LW)D:(A;;GA;;;WD)");
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    // SAFETY: `sddl` outlives the conversion; the descriptor is
    // intentionally kept for the resident's lifetime.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1, // SDDL_REVISION_1
            &raw mut sa.lpSecurityDescriptor,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return;
    }
    loop {
        // SAFETY: `name`/`sa` outlive the call; the handle is closed on
        // every path.
        let pipe = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1, // one instance at a time
                cap32(CHUNK),
                cap32(CHUNK),
                0,
                &raw const sa,
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            return;
        }
        // SAFETY: blocking wait for one client on our own pipe.
        let connected = unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) };
        // ERROR_PIPE_CONNECTED (535): a client was already waiting.
        if connected == 0 && unsafe { GetLastError() } != 535 {
            unsafe {
                CloseHandle(pipe);
            }
            continue;
        }
        let keep = client_is_pixpilot(pipe) && spawn_mcp_child(pipe);
        if !keep {
            // SAFETY: rejected client - drop the pipe we own.
            unsafe {
                DisconnectNamedPipe(pipe);
            }
        }
        // The child owns its ends; our copy must close so a client
        // disconnect reaches it as EOF.
        unsafe {
            CloseHandle(pipe);
        }
    }
}

/// The connected client must be this same executable - the pipe hands
/// an elevated input controller to whoever connects.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn client_is_pixpilot(pipe: HANDLE) -> bool {
    // SAFETY: read-only process queries; every handle is closed.
    unsafe {
        let mut pid = 0u32;
        if GetNamedPipeClientProcessId(pipe, &raw mut pid) == 0 || pid == 0 {
            return false;
        }
        let process: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut buf = [0u16; 1024];
        let mut len = cap32(buf.len());
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &raw mut len);
        CloseHandle(process);
        if ok == 0 || len == 0 {
            return false;
        }
        let image = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
        let own = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        !own.is_empty() && std::path::Path::new(&image) == std::path::Path::new(&own)
    }
}

/// Spawn `PixPilot.exe mcp` elevated with stdin/stdout bound to the
/// client pipe: it serves the full MCP there.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn spawn_mcp_child(pipe: HANDLE) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe = exe.to_string_lossy().into_owned();
    let exe_w = wide(&exe);
    let mut cmd: Vec<u16> = format!("\"{exe}\" mcp")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let err = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    // SAFETY: zeroed POD startup info; the pipe handle is inheritable
    // (bInheritHandle at pipe creation) and outlives CreateProcessW;
    // process/thread handles close on every path.
    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = cap32(size_of::<STARTUPINFOW>());
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdInput = pipe;
        si.hStdOutput = pipe;
        si.hStdError = err;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessW(
            exe_w.as_ptr(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            0,
            std::ptr::null(),
            std::ptr::null(),
            &raw const si,
            &raw mut pi,
        );
        if ok == 0 {
            return false;
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        true
    }
}

// ---- the relay (`PixPilot.exe mcp` medium -> elevated sibling) -----------

/// If an elevated resident is listening, pump stdio to the pipe until
/// the client disconnects and return `true` (the caller then exits:
/// the real MCP ran in the elevated sibling). `false` on any miss -
/// caller proceeds with a local server.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn relay() -> bool {
    if crate::integrity::self_elevated() || elevated_resident_pid().is_none() {
        return false;
    }
    let name = wide(&pipe_name());
    let mut pipe: HANDLE = std::ptr::null_mut();
    for _ in 0..30 {
        // SAFETY: `name` is a valid wide string; a failed open retries.
        let h = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            pipe = h;
            break;
        }
        // SAFETY: bounded wait for a free pipe instance.
        if unsafe { WaitNamedPipeW(name.as_ptr(), 200) } == 0 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    if pipe.is_null() {
        return false;
    }
    // stdin -> pipe on a helper thread; pipe -> stdout here. stdin EOF
    // closes the pipe so the elevated child exits. Handles travel as
    // usize because raw pointers are not Send.
    let pipe_usize = pipe as usize;
    let writer = std::thread::spawn(move || {
        let pipe = pipe_usize as HANDLE;
        let stdin = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut buf = vec![0u8; CHUNK];
        loop {
            let mut n = 0u32;
            // SAFETY: `buf` is ours; stdin/pipe are live handles.
            let ok = unsafe {
                ReadFile(
                    stdin,
                    buf.as_mut_ptr().cast(),
                    cap32(CHUNK),
                    &raw mut n,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || n == 0 {
                break;
            }
            if !write_all(pipe, &buf[..n as usize]) {
                break;
            }
        }
        unsafe {
            CloseHandle(pipe);
        }
    });
    let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let mut buf = vec![0u8; CHUNK];
    loop {
        let mut n = 0u32;
        // SAFETY: `buf` is ours; pipe/stdout are live handles. When the
        // writer closed the pipe on stdin EOF the read fails and the
        // pump ends.
        let ok = unsafe {
            ReadFile(
                pipe,
                buf.as_mut_ptr().cast(),
                cap32(CHUNK),
                &raw mut n,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || n == 0 {
            break;
        }
        if !write_all(stdout, &buf[..n as usize]) {
            break;
        }
    }
    let _ = writer.join();
    true
}

/// Write `bytes` fully to `handle`; `false` on failure.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn write_all(handle: HANDLE, bytes: &[u8]) -> bool {
    let mut off = 0usize;
    while off < bytes.len() {
        let mut w = 0u32;
        // SAFETY: `bytes` is a valid slice; `handle` is a live handle
        // owned by the caller.
        let ok = unsafe {
            WriteFile(
                handle,
                bytes[off..].as_ptr().cast(),
                cap32(bytes.len() - off),
                &raw mut w,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || w == 0 {
            return false;
        }
        off += w as usize;
    }
    true
}

// ---- `setup-elevated` -----------------------------------------------------

/// `PixPilot.exe setup-elevated [--remove]`: register or drop the
/// logon task. Non-elevated callers relaunch themselves through
/// `ShellExecute runas` (one UAC prompt, once) and the elevated child
/// writes its outcome for the caller to report.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn setup_cli(remove: bool, elevated_child: bool) -> i32 {
    if crate::integrity::self_elevated() || elevated_child {
        return do_setup(remove);
    }
    // Relaunch elevated; the child reports through a result file the
    // caller then prints.
    let result = crate::session::session_dir().join("setup-elevated.result");
    let _ = std::fs::remove_file(&result);
    let exe = if let Ok(p) = std::env::current_exe() {
        p.to_string_lossy().into_owned()
    } else {
        eprintln!("PixPilot: cannot resolve its own path");
        return 1;
    };
    let verb = wide("runas");
    let args = wide(if remove {
        "setup-elevated --remove --elevated-child"
    } else {
        "setup-elevated --elevated-child"
    });
    let exe_w = wide(&exe);
    // SAFETY: self-relaunch through the documented "runas" verb; the
    // OS shows one UAC prompt and starts the child elevated.
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            exe_w.as_ptr(),
            args.as_ptr(),
            std::ptr::null(),
            0, // SW_HIDE: the child is silent; it reports via the file.
        )
    };
    if rc as isize <= 32 {
        eprintln!(
            "PixPilot: elevation refused or failed (error {})",
            rc as isize
        );
        return 1;
    }
    for _ in 0..100 {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if let Ok(text) = std::fs::read_to_string(&result) {
            let ok = text.starts_with("ok:");
            println!(
                "{}",
                text.trim_start_matches("ok:").trim_start_matches("err:")
            );
            return i32::from(!ok);
        }
    }
    eprintln!("PixPilot: elevated setup did not report back");
    1
}

/// Elevated half of [`setup_cli`]: run `schtasks` and record the
/// outcome where the non-elevated caller can print it.
#[cfg(target_os = "windows")]
fn do_setup(remove: bool) -> i32 {
    let result = crate::session::session_dir().join("setup-elevated.result");
    let _ = std::fs::create_dir_all(crate::session::session_dir());
    let exe = std::env::current_exe().map_or_else(
        |_| "PixPilot.exe".to_string(),
        |p| p.to_string_lossy().into_owned(),
    );
    let out = if remove {
        run_cmd(&["/delete", "/tn", TASK_NAME, "/f"])
    } else {
        run_cmd(&[
            "/create",
            "/tn",
            TASK_NAME,
            "/tr",
            &format!("\"{exe}\""),
            "/sc",
            "onlogon",
            "/rl",
            "highest",
            "/f",
        ])
    };
    let line = match &out {
        Ok(o) if o.status.success() => {
            if remove {
                format!("ok: removed the `{TASK_NAME}` logon task")
            } else {
                format!(
                    "ok: `{TASK_NAME}` starts PixPilot elevated at every logon (no UAC prompts)"
                )
            }
        }
        Ok(o) => format!("err: schtasks exited {}", o.status),
        Err(e) => format!("err: could not run schtasks: {e}"),
    };
    let _ = std::fs::write(&result, &line);
    println!(
        "{}",
        line.trim_start_matches("ok:").trim_start_matches("err:")
    );
    i32::from(!line.starts_with("ok:"))
}

#[cfg(target_os = "windows")]
fn run_cmd(args: &[&str]) -> std::io::Result<std::process::Output> {
    std::process::Command::new("schtasks").args(args).output()
}

// ---- non-Windows stubs ---------------------------------------------------

/// Non-Windows platforms have no elevation split.
#[cfg(not(target_os = "windows"))]
pub fn mark_resident(_armed: bool) {}

/// Non-Windows platforms have no elevation split.
#[cfg(not(target_os = "windows"))]
pub fn serve() {}

/// Non-Windows platforms have no elevation relay.
#[cfg(not(target_os = "windows"))]
pub fn relay() -> bool {
    false
}

/// Non-Windows platforms have no elevated setup.
#[cfg(not(target_os = "windows"))]
pub fn setup_cli(_remove: bool, _elevated_child: bool) -> i32 {
    eprintln!("PixPilot: setup-elevated is a Windows feature");
    2
}
