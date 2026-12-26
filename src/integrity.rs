//! Integrity-level guards for Windows targets.
//!
//! Two walls a user-mode process cannot cross, reported explicitly
//! instead of letting the OS drop the action silently (issues #32 and
//! #33):
//!
//! * the *secure desktop* (`WinSta0\Secure`, also the Winlogon and
//!   screen-saver desktops): the UAC consent prompt and the lock screen
//!   live there. `OpenInputDesktop` reports which desktop currently
//!   receives input; while it is not `Default` screen reads see a
//!   stale frame and injected input goes nowhere.
//! * *elevated processes*: UIPI discards `SendInput` events and posted
//!   messages aimed at a higher-integrity window without any error.
//!
//! [`secure_desktop_active`] is consulted once per tool call in
//! `mcp.rs`; [`check_window`], [`check_point`] and [`check_foreground`]
//! run where a concrete `HWND` is resolved. [`describe_inaccessible`]
//! upgrades the generic "process is not accessible" identity errors
//! with the likely cause when the token can still be read.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

#[cfg(target_os = "windows")]
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, POINT};
#[cfg(target_os = "windows")]
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, WindowFromPoint,
};

/// Message prefix shared by every "target runs above us" error so the
/// MCP layer can translate it into the `ELEVATED_TARGET` tool code.
pub const ELEVATED_PREFIX: &str = "elevated target:";

/// Buffer capacity (UTF-16 units) for object-name and image-path
/// queries. `MAX_PATH` is plenty for a desktop name or an exe path.
/// `u32` because the Win32 calls take byte/unit counts as `u32`; the
/// array size widens to `usize`, which never truncates.
#[cfg(target_os = "windows")]
const NAME_CAP: u32 = 260;

/// `true` while the interactive input desktop is not the user's
/// `Default` desktop - i.e. a UAC consent prompt, the lock screen or a
/// secure attention sequence owns input. Non-Windows platforms have no
/// secure desktop and always report `false`.
///
/// A failure to open or query the input desktop is also reported `true`:
/// we cannot prove the default desktop receives input, so claiming the
/// screen is reachable would be the silent failure this check exists to
/// prevent.
#[must_use]
#[allow(unsafe_code)]
#[cfg(target_os = "windows")]
pub fn secure_desktop_active() -> bool {
    // SAFETY: `OpenInputDesktop` is a read-only query; the returned
    // handle is closed before returning. `buf` is a valid writable
    // UTF-16 buffer for `GetUserObjectInformationW`.
    unsafe {
        let desk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desk.is_null() {
            return true;
        }
        let mut buf = [0u16; NAME_CAP as usize];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            desk,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            NAME_CAP * 2,
            &raw mut needed,
        );
        CloseDesktop(desk);
        if ok == 0 || needed < 2 {
            return true;
        }
        let units = (needed as usize / 2).saturating_sub(1).min(buf.len());
        String::from_utf16_lossy(&buf[..units]) != "Default"
    }
}

/// See the Windows variant: other platforms have no secure desktop.
#[must_use]
#[cfg(not(target_os = "windows"))]
pub fn secure_desktop_active() -> bool {
    false
}

/// Refuse input to `hwnd` when its process runs at a higher integrity
/// level than this process.
///
/// # Errors
/// Returns an [`ELEVATED_PREFIX`] message when the target is elevated,
/// or an "inaccessible" message when its token cannot be read at all -
/// a process the OS will not let us query is also one it will not
/// deliver input to.
#[cfg(target_os = "windows")]
pub fn check_window(hwnd: HWND) -> Result<(), String> {
    match window_integrity(hwnd) {
        Probe::Elevated(name) => Err(format!(
            "{ELEVATED_PREFIX} \"{name}\" runs elevated (administrator); Windows UIPI \
silently drops injected input to it - approve it by hand, or run `PixPilot.exe setup-elevated` once so PixPilot runs elevated at every logon"
        )),
        Probe::Normal => Ok(()),
        Probe::Inaccessible => Err(describe_inaccessible(hwnd)),
    }
}

/// [`check_window`] for the top-level window under the virtual-screen
/// point (`WindowFromPoint` + `GA_ROOT`).
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn check_point(x: i32, y: i32) -> Result<(), String> {
    // SAFETY: read-only hit-test and ancestor walk on live handles.
    let root = unsafe {
        let hit = WindowFromPoint(POINT { x, y });
        if hit.is_null() {
            return Ok(());
        }
        let root = GetAncestor(hit, GA_ROOT);
        if root.is_null() { hit } else { root }
    };
    check_window(root)
}

/// [`check_window`] for the current foreground window - what
/// `type_text` and `press_key` would actually reach.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn check_foreground() -> Result<(), String> {
    // SAFETY: read-only foreground query.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return Ok(());
    }
    check_window(hwnd)
}

/// Message for a window whose process `OpenProcess` cannot reach:
/// names the elevation cause when the token is still readable, falls
/// back to the generic "elevated or protected" wording otherwise.
#[cfg(target_os = "windows")]
#[must_use]
pub fn describe_inaccessible(hwnd: HWND) -> String {
    match window_integrity(hwnd) {
        Probe::Elevated(name) => format!(
            "{ELEVATED_PREFIX} \"{name}\" runs elevated (administrator); Windows UIPI \
silently drops injected input to it - approve it by hand, or run `PixPilot.exe setup-elevated` once so PixPilot runs elevated at every logon"
        ),
        Probe::Normal | Probe::Inaccessible => {
            String::from("target process is not accessible (elevated or protected)")
        }
    }
}

/// What the integrity probe learned about a window's process.
#[cfg(target_os = "windows")]
enum Probe {
    /// Runs strictly above our own integrity level; carries the
    /// executable file name for the error message.
    Elevated(String),
    /// Same level or below: injected input can reach it.
    Normal,
    /// The process or its token could not be queried at all.
    Inaccessible,
}

/// Compare `hwnd`'s process integrity level with our own.
#[cfg(target_os = "windows")]
fn window_integrity(hwnd: HWND) -> Probe {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out pointer for the call.
    #[allow(unsafe_code)]
    unsafe {
        GetWindowThreadProcessId(hwnd, &raw mut pid);
    }
    if pid == 0 {
        return Probe::Inaccessible;
    }
    let Some(own) = integrity_level(current_pid()) else {
        return Probe::Normal;
    };
    match integrity_level(pid) {
        Some(level) if level > own => Probe::Elevated(process_name(pid)),
        Some(_) => Probe::Normal,
        None => Probe::Inaccessible,
    }
}

#[cfg(target_os = "windows")]
fn current_pid() -> u32 {
    // SAFETY: always succeeds.
    #[allow(unsafe_code)]
    unsafe {
        GetCurrentProcessId()
    }
}

/// The integrity-level RID of `pid`'s token (`0x2000` medium, `0x3000`
/// high, `0x4000` system), or `None` when the process or its token
/// cannot be opened with the least-privileged query rights.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
#[allow(clippy::cast_ptr_alignment)] // GetTokenInformation fills the buffer for this struct
fn integrity_level(pid: u32) -> Option<u32> {
    // SAFETY: every handle opened here is closed before returning; the
    // token information buffer is exactly `needed` bytes and outlives
    // the `TOKEN_MANDATORY_LABEL` read from it.
    unsafe {
        let process: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut token: HANDLE = std::ptr::null_mut();
        let ok = OpenProcessToken(process, TOKEN_QUERY, &raw mut token);
        CloseHandle(process);
        if ok == 0 || token.is_null() {
            return None;
        }
        let mut needed = 0u32;
        let _ = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            std::ptr::null_mut(),
            0,
            &raw mut needed,
        );
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buf.as_mut_ptr().cast(),
            needed,
            &raw mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return None;
        }
        let label = &*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        let count = GetSidSubAuthorityCount(label.Label.Sid);
        if count.is_null() || *count == 0 {
            return None;
        }
        let sub = GetSidSubAuthority(label.Label.Sid, u32::from(*count - 1));
        if sub.is_null() {
            return None;
        }
        Some(*sub)
    }
}

/// `true` while this process runs at High integrity or above (an
/// elevated `PixPilot` can inject input into other elevated windows).
#[cfg(target_os = "windows")]
#[must_use]
pub fn self_elevated() -> bool {
    const HIGH_RID: u32 = 0x3000;
    integrity_level(current_pid()).is_some_and(|rid| rid >= HIGH_RID)
}

/// `true` while `pid` is an alive process, queried with the least
/// privileges needed - used to validate a stale `elevated` marker file.
#[cfg(target_os = "windows")]
#[must_use]
#[allow(unsafe_code)]
pub fn pid_alive(pid: u32) -> bool {
    // SAFETY: read-only open; the handle is closed before returning.
    unsafe {
        let process: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        CloseHandle(process);
        true
    }
}

/// Non-Windows platforms have no elevation split.
#[cfg(not(target_os = "windows"))]
#[must_use]
pub const fn self_elevated() -> bool {
    false
}

/// Non-Windows stub: always reports dead so the marker path stays
/// inert.
#[cfg(not(target_os = "windows"))]
#[must_use]
pub const fn pid_alive(_pid: u32) -> bool {
    false
}

/// Executable file name for `pid`, or `"<pid N>"` when the image path
/// cannot be read.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn process_name(pid: u32) -> String {
    // SAFETY: read-only name query on an opened handle, closed after.
    unsafe {
        let process: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return format!("pid {pid}");
        }
        let mut buf = [0u16; NAME_CAP as usize];
        let mut len = NAME_CAP;
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &raw mut len);
        CloseHandle(process);
        if ok == 0 {
            return format!("pid {pid}");
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string()
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn own_integrity_level_is_readable() {
        // CI runs medium or higher; the token must always be readable
        // for the process itself.
        let level = integrity_level(current_pid());
        assert!(level.is_some(), "own token must be readable");
        assert!(level.unwrap() >= 0x2000);
    }

    #[test]
    fn elevated_prefix_is_stable() {
        // The MCP layer matches on this prefix; keep it literal.
        assert_eq!(ELEVATED_PREFIX, "elevated target:");
    }
}
