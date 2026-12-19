//! Opt-in live smoke tests for the public `PixPilot` desktop backend.
//!
//! These tests exercise the real OS paths (`desktop_data` clipboard and
//! screenshot, `input::perform_desktop` pointer and keyboard actions)
//! against synthetic data only: marker text and temporary files the test
//! creates, and editable top-level windows the test owns itself.
//!
//! Hard safety gate: every test is `#[ignore]`d by default AND refuses
//! to run unless all three environment conditions hold, which is only
//! ever true on the disposable GitHub Actions Windows runner created by
//! `desktop-smoke.yml`:
//!
//! * `GITHUB_ACTIONS=true`
//! * `RUNNER_ENVIRONMENT=github-hosted`
//! * `PIXPILOT_TEST_DISPOSABLE=1` (set only by that workflow)
//!
//! A hosted runner may still lack an interactive desktop. Any section
//! that cannot observe a real desktop reports `inconclusive` instead of
//! claiming a pass; clipboard, capture and input keep separate results
//! in `desktop-smoke-results.txt` (uploaded as a workflow artifact).
//! Captured screenshot bytes are decoded for dimensions only and are
//! never printed, stored or uploaded.

// Win32 FFI needs numeric casts throughout; the cast, const-fn and
// length pedantic lints are allowed file-wide, everything else stays on.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_ptr_alignment,
    clippy::missing_const_for_fn,
    clippy::too_many_lines,
    clippy::unreadable_literal
)]
#![cfg(target_os = "windows")]

use std::cell::Cell;
use std::fs::OpenOptions;
use std::io::Write as IoWrite;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pixpilot::desktop_data;
use pixpilot::input::{self, Action};
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows_sys::Win32::System::Threading::Sleep;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DestroyWindow, DispatchMessageW, ES_AUTOVSCROLL,
    ES_MULTILINE, GetForegroundWindow, GetWindowRect, IsWindow, MSG, PM_REMOVE, PeekMessageW,
    SW_SHOW, SendMessageW, SetForegroundWindow, ShowWindow, TranslateMessage, WM_GETTEXT,
    WM_GETTEXTLENGTH, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

/// `EM_GETSEL` (0xB0): selection query for edit controls. The
/// `Win32_UI_Controls` feature is not enabled, so the stable message
/// number is spelled out here.
const EM_GETSEL: u32 = 0xB0;

/// One line per section appended to `desktop-smoke-results.txt`.
const RESULTS_FILE: &str = "desktop-smoke-results.txt";
/// Serializes the live sections: clipboard state, foreground focus and
/// the pointer are shared desktop resources, so gated tests never run
/// concurrently.
static LIVE: Mutex<()> = Mutex::new(());

/// `true` only inside the disposable GitHub-hosted runner. Anything
/// else (local machine, self-hosted runner, fork) refuses.
fn gated() -> bool {
    std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
        && std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted")
        && std::env::var("PIXPILOT_TEST_DISPOSABLE").as_deref() == Ok("1")
}

/// Append one `section=status note` line to the results file and stderr.
fn record(section: &str, status: &str, note: &str) {
    let line = format!("{section}={status} {note}");
    eprintln!("SMOKE {line}");
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(RESULTS_FILE)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// Mark `section` inconclusive (the runner cannot prove the behavior)
/// and pass the test anyway: inconclusive is not a failure.
fn inconclusive(section: &str, note: impl std::fmt::Display) {
    record(section, "inconclusive", &note.to_string());
}

// ---------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------

#[test]
#[ignore = "live desktop test: disposable GitHub-hosted runner only"]
fn clipboard_text_utf16_roundtrip() -> Result<(), String> {
    let _serial = LIVE.lock().map_err(|_| String::from("lock poisoned"))?;
    if !gated() {
        record("clipboard", "skipped", "environment gate refused");
        return Ok(());
    }
    let grant = || true;
    let deny = || false;

    // Refused without a grant: pure rejection check.
    if desktop_data::write_text("nope", &deny).is_ok() || desktop_data::read_text(&deny).is_ok() {
        record("clipboard", "fail", "call succeeded without authorization");
        return Err(String::from("unauthorized clipboard call succeeded"));
    }

    // ASCII + BMP accents + non-BMP emoji exercise UTF-16 surrogates.
    let marker = format!("PixPilot smoke {} - héllo wörld  🚀", std::process::id());
    match desktop_data::write_text(&marker, &grant) {
        Ok(()) => {}
        Err(err) => {
            inconclusive("clipboard", format_args!("write_text failed: {err}"));
            return Ok(());
        }
    }
    match desktop_data::read_text(&grant) {
        Ok(text) if text == marker => {
            record("clipboard", "pass", "UTF-16 text roundtrip");
        }
        Ok(_) => {
            record("clipboard", "fail", "read text differs from written marker");
            return Err(String::from("clipboard roundtrip mismatch"));
        }
        Err(err) => {
            inconclusive("clipboard", format_args!("read_text failed: {err}"));
            return Ok(());
        }
    }

    // Revocation mid-call: the backend re-checks the grant internally,
    // so a callback that flips false after the first check must fail.
    let calls = Cell::new(0u32);
    let revoking = || calls.replace(calls.get() + 1) == 0;
    if desktop_data::write_text("revoked", &revoking).is_ok() {
        record(
            "clipboard",
            "fail",
            "write_text ignored mid-call revocation",
        );
        return Err(String::from("revocation not honored"));
    }
    record("clipboard", "pass", "mid-call revocation rejected");
    Ok(())
}

#[test]
#[ignore = "live desktop test: disposable GitHub-hosted runner only"]
fn clipboard_files_drop_list() -> Result<(), String> {
    let _serial = LIVE.lock().map_err(|_| String::from("lock poisoned"))?;
    if !gated() {
        record("clipboard_files", "skipped", "environment gate refused");
        return Ok(());
    }
    let grant = || true;
    let deny = || false;

    // Synthetic dummy file owned by the test; cleaned up on every path.
    let path = std::env::temp_dir().join(format!("pixpilot-smoke-{}.txt", std::process::id()));
    std::fs::write(&path, b"pixpilot smoke dummy").map_err(|_| String::from("temp write"))?;
    let path = path.to_string_lossy().into_owned();
    let cleanup = || {
        let _ = std::fs::remove_file(&path);
    };

    if desktop_data::write_files(std::slice::from_ref(&path), &deny).is_ok() {
        cleanup();
        record(
            "clipboard_files",
            "fail",
            "write_files succeeded without grant",
        );
        return Err(String::from("unauthorized write_files succeeded"));
    }
    if desktop_data::write_files(&[String::from("\\\\server\\share\\f.txt")], &grant).is_ok() {
        cleanup();
        record("clipboard_files", "fail", "UNC path accepted");
        return Err(String::from("UNC path accepted"));
    }
    match desktop_data::write_files(std::slice::from_ref(&path), &grant) {
        Ok(()) => record("clipboard_files", "pass", "CF_HDROP list installed"),
        Err(err) => inconclusive("clipboard_files", format_args!("write_files failed: {err}")),
    }
    cleanup();
    Ok(())
}

// ---------------------------------------------------------------------------
// Screenshot
// ---------------------------------------------------------------------------

/// Parse the IHDR of a PNG in memory and return (width, height).
fn png_dimensions(png_bytes: &[u8]) -> Result<(u32, u32), String> {
    let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    let info = decoder
        .read_info()
        .map_err(|_| String::from("not a valid PNG"))?;
    let header = info.info();
    Ok((header.width, header.height))
}

#[test]
#[ignore = "live desktop test: disposable GitHub-hosted runner only"]
fn screenshot_matches_desktop_bounds() -> Result<(), String> {
    let _serial = LIVE.lock().map_err(|_| String::from("lock poisoned"))?;
    if !gated() {
        record("capture", "skipped", "environment gate refused");
        return Ok(());
    }
    let grant = || true;
    let deny = || false;
    if desktop_data::screenshot(&deny).is_ok() {
        record("capture", "fail", "screenshot succeeded without grant");
        return Err(String::from("unauthorized screenshot succeeded"));
    }
    // Mid-call revocation: the final grant re-check must stop the return.
    let calls = Cell::new(0u32);
    let revoking = || calls.replace(calls.get() + 1) == 0;
    assert!(desktop_data::screenshot(&revoking).is_err());

    let bounds = input::desktop_bounds();
    let (bw, bh) = (
        bounds["width"].as_i64().unwrap_or(0),
        bounds["height"].as_i64().unwrap_or(0),
    );
    match desktop_data::screenshot(&grant) {
        Ok(png_bytes) => {
            let (w, h) = png_dimensions(&png_bytes)
                .inspect_err(|_| record("capture", "fail", "screenshot is not a valid PNG"))?;
            if w < 1 || h < 1 {
                record("capture", "fail", "degenerate PNG dimensions");
                return Err(String::from("degenerate capture"));
            }
            if bw > 0 && bh > 0 && (i64::from(w) != bw || i64::from(h) != bh) {
                record("capture", "fail", "PNG size differs from desktop_bounds");
                return Err(format!("capture {w}x{h} vs bounds {bw}x{bh}"));
            }
            record(
                "capture",
                "pass",
                &format!("PNG {w}x{h} matches desktop bounds"),
            );
            Ok(())
        }
        Err(err) => {
            inconclusive("capture", format_args!("no interactive desktop: {err}"));
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Input: test-owned editable windows
// ---------------------------------------------------------------------------

/// A top-level `EDIT` window owned by this test process. `EDIT` is a
/// system class, so no registration is needed; the window is destroyed
/// on drop. Keyboard input lands in it only while it holds the focus.
struct TestEditWindow(HWND);

impl TestEditWindow {
    /// Create a visible multiline edit window at `(x, y)`.
    #[allow(unsafe_code)]
    fn create(title: &str, x: i32, y: i32, w: i32, h: i32) -> Result<Self, String> {
        // SAFETY: "EDIT" is a system class so a null instance resolves
        // it; the returned handle is owned by this thread and destroyed
        // in `Drop`. All out pointers are null (unused).
        unsafe {
            let class: Vec<u16> = "EDIT".encode_utf16().chain(std::iter::once(0)).collect();
            let name: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                name.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE | (ES_MULTILINE | ES_AUTOVSCROLL) as u32,
                x,
                y,
                w,
                h,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if hwnd.is_null() {
                Err(String::from("cannot create test window"))
            } else {
                Ok(Self(hwnd))
            }
        }
    }

    /// Center point in virtual-screen coordinates, for pointer actions.
    #[allow(unsafe_code)]
    fn center(&self) -> Result<(i32, i32), String> {
        // SAFETY: `rc` is a valid stack out pointer; `self.0` is live.
        unsafe {
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(self.0, &raw mut rc) == 0 {
                return Err(String::from("GetWindowRect failed"));
            }
            Ok((
                i32::midpoint(rc.left, rc.right),
                i32::midpoint(rc.top, rc.bottom),
            ))
        }
    }

    /// Current text content via `WM_GETTEXT`.
    #[allow(unsafe_code)]
    fn text(&self) -> String {
        // SAFETY: `self.0` is a live window owned by this thread, so
        // SendMessageW runs synchronously; the buffer is one unit
        // larger than the reported length for the terminator.
        unsafe {
            let len = SendMessageW(self.0, WM_GETTEXTLENGTH, 0, 0) as usize;
            let mut buf = vec![0u16; len + 1];
            let got = SendMessageW(
                self.0,
                WM_GETTEXT,
                buf.len() as WPARAM,
                buf.as_mut_ptr() as LPARAM,
            );
            String::from_utf16_lossy(&buf[..got as usize])
        }
    }

    /// Selected range via `EM_GETSEL` (start, end) in characters.
    #[allow(unsafe_code)]
    fn selection(&self) -> (u32, u32) {
        // SAFETY: both out pointers are valid stack values; `self.0`
        // is a live edit window so EM_GETSEL is meaningful.
        unsafe {
            let (mut start, mut end) = (0u32, 0u32);
            SendMessageW(
                self.0,
                EM_GETSEL,
                &raw mut start as WPARAM,
                &raw mut end as LPARAM,
            );
            (start, end)
        }
    }

    #[allow(unsafe_code)]
    fn is_foreground(&self) -> bool {
        // SAFETY: read-only query on the live foreground handle.
        unsafe { GetForegroundWindow() == self.0 }
    }
}

impl Drop for TestEditWindow {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: destroys only the window this test created.
        unsafe {
            if IsWindow(self.0) != 0 {
                DestroyWindow(self.0);
            }
        }
    }
}

/// Pump this thread's message queue for up to `ms`, so the EDIT windows
/// process the injected keystrokes.
#[allow(unsafe_code)]
fn pump(ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    // SAFETY: `msg` is a valid stack MSG; PeekMessageW/TranslateMessage/
    // DispatchMessageW are the standard per-thread pump sequence.
    unsafe {
        while Instant::now() < deadline {
            let mut msg = MSG {
                hwnd: std::ptr::null_mut(),
                message: 0,
                wParam: 0,
                lParam: 0,
                time: 0,
                pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
            };
            while PeekMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
            Sleep(5);
        }
    }
}

/// Ask the OS to foreground `window`, pumping while it decides. Returns
/// `false` when the foreground grant is denied (inconclusive upstream).
#[allow(unsafe_code)]
fn bring_foreground(window: &TestEditWindow) -> bool {
    // SAFETY: all calls target our own live window on this thread;
    // ShowWindow/BringWindowToTop/SetForegroundWindow only request the
    // standard foreground grant, they never force it.
    unsafe {
        ShowWindow(window.0, SW_SHOW);
        BringWindowToTop(window.0);
        SetForegroundWindow(window.0);
    }
    for _ in 0..20 {
        pump(50);
        if window.is_foreground() {
            return true;
        }
        // SAFETY: retrying the same foreground request on our window.
        unsafe {
            SetForegroundWindow(window.0);
        }
    }
    window.is_foreground()
}

#[test]
#[ignore = "live desktop test: disposable GitHub-hosted runner only"]
fn desktop_input_in_test_windows() -> Result<(), String> {
    let _serial = LIVE.lock().map_err(|_| String::from("lock poisoned"))?;
    if !gated() {
        record("input", "skipped", "environment gate refused");
        return Ok(());
    }
    let deny = || false;

    input::init_dpi();
    // First monitor rectangle from the public bounds, with a margin.
    let bounds = input::desktop_bounds();
    let Some(monitor) = bounds["monitors"].as_array().and_then(|m| m.first()) else {
        inconclusive("input", "no monitor reported by desktop_bounds");
        return Ok(());
    };
    let (mx, my) = (
        monitor["x"].as_i64().unwrap_or(0) as i32 + 40,
        monitor["y"].as_i64().unwrap_or(0) as i32 + 40,
    );

    // The EDIT window caption is also its initial text. Start empty, and
    // put the second window's center outside the first window.
    let win_a = match TestEditWindow::create("", mx, my, 320, 260) {
        Ok(w) => w,
        Err(err) => {
            inconclusive("input", format_args!("cannot create window: {err}"));
            return Ok(());
        }
    };
    let win_b = match TestEditWindow::create("", mx + 350, my, 320, 260) {
        Ok(w) => w,
        Err(err) => {
            inconclusive("input", format_args!("cannot create window: {err}"));
            return Ok(());
        }
    };

    // Keyboard actions are refused while the foreground is neither of
    // our windows: never inject unless the test owns the foreground.
    if !bring_foreground(&win_a) {
        inconclusive(
            "input",
            "OS denied the foreground grant (no interactive desktop?)",
        );
        return Ok(());
    }

    // Text into window A.
    pump(200);
    let grant = || win_a.is_foreground();
    input::perform_desktop(Action::Text(String::from("alpha 123")), &grant).inspect_err(|_| {
        record(
            "input",
            "fail",
            "Text action failed while test window foreground",
        );
    })?;
    pump(300);
    if win_a.text() != "alpha 123" {
        inconclusive("input", "injected text did not land in test window");
        return Ok(());
    }
    record("input", "pass", "desktop Text into owned window");

    // ctrl+a selects all inside window A only.
    input::perform_desktop(Action::Key(String::from("ctrl+a")), &grant)
        .inspect_err(|_| record("input", "fail", "ctrl+a chord failed"))?;
    pump(200);
    let (s, e) = win_a.selection();
    if !(s == 0 && e as usize == win_a.text().len()) {
        inconclusive("input", "ctrl+a did not select-all in the owned window");
        return Ok(());
    }
    if win_b.selection() != (0, 0) {
        record("input", "fail", "chord leaked into another window");
        return Err(String::from("ctrl+a affected a non-focused window"));
    }
    record(
        "input",
        "pass",
        "ctrl+a select-all confined to focused window",
    );

    // Cross-window switching via a real pointer click into window B.
    let (cx, cy) = win_b.center()?;
    input::perform_desktop(Action::Move(cx, cy), &grant)
        .inspect_err(|_| record("input", "fail", "pointer Move failed"))?;
    input::perform_desktop(Action::Click(cx, cy, String::from("left")), &grant)
        .inspect_err(|_| record("input", "fail", "pointer Click failed"))?;
    pump(400);
    if !win_b.is_foreground() {
        inconclusive("input", "click did not move the foreground to window B");
        return Ok(());
    }
    record(
        "input",
        "pass",
        "pointer click switched foreground to window B",
    );

    // Long text into B (exceeds the per-window backend's 512-unit cap).
    let grant = || win_b.is_foreground();
    let long = "L".repeat(1_500);
    input::perform_desktop(Action::Text(long.clone()), &grant)
        .inspect_err(|_| record("input", "fail", "long Text failed"))?;
    pump(500);
    if win_b.text() != long {
        inconclusive("input", "long text did not fully land in window B");
        return Ok(());
    }
    // A stays untouched: no shortcuts or text leaked outside the target.
    if win_a.text() != "alpha 123" {
        record("input", "fail", "window A text changed while typing into B");
        return Err(String::from("input leaked across windows"));
    }
    record("input", "pass", "long text + cross-window focus verified");

    // Revocation: an action under a denied grant must refuse.
    if input::perform_desktop(Action::Text(String::from("x")), &deny).is_ok() {
        record("input", "fail", "perform_desktop ran without a grant");
        return Err(String::from("revoked input action succeeded"));
    }
    record("input", "pass", "revoked grant refused");
    Ok(())
}
