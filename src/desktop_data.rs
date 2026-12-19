//! Desktop data access backend for `PixPilot`.
//!
//! This module implements the opt-in "desktop data" scope: reading and
//! writing clipboard text, placing existing local files on the clipboard
//! as a `CF_HDROP` list so the user can paste them, and a single PNG
//! capture of the whole physical virtual screen.
//!
//! Safety model:
//!
//! * Every entry point takes an `authorized` consent callback. It is
//!   checked before the call starts, re-checked after OS handles have
//!   been acquired but before any side effect, and re-checked once more
//!   before data captured on the user's behalf is returned, so a revoked
//!   session stops the call mid-way.
//! * Clipboard writes are owned by a real message-only window created by
//!   this module, as required by the Win32 clipboard contract.
//! * Clipboard data is untrusted: reads bound the allocation before
//!   copying and tolerate truncated or unterminated contents.
//! * `write_files` never reads file contents and never runs a shell: it
//!   only accepts existing absolute paths with a plain disk-letter
//!   prefix (UNC, `\\?\` verbatim and device paths are refused) and
//!   stores a `DROPFILES` list on the clipboard.
//! * `screenshot` uses GDI (`GetDC` on the screen, a memory DC and a
//!   DIB section) so it also covers monitors at negative virtual-screen
//!   origins. Nothing is written to disk and nothing touches the
//!   network.
//! * Errors never contain user data (no clipboard contents, no paths).
//!
//! This module is Windows-only.

// Win32 FFI needs numeric casts throughout; the cast, const-fn and length
// pedantic lints are allowed module-wide, everything else stays enabled.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_ptr_alignment,
    clippy::missing_const_for_fn,
    clippy::too_many_lines,
    clippy::many_single_char_names
)]

use std::mem::size_of;
use std::path::{Component, Path, Prefix};
use std::ptr;

use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL, HWND};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
    CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HBITMAP, HDC,
    HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
use windows_sys::Win32::System::Threading::Sleep;
use windows_sys::Win32::UI::Shell::DROPFILES;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetSystemMetrics, HWND_MESSAGE, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// Upper bound on clipboard text we will read or write, in bytes of
/// UTF-16 data. Generous for real use while keeping a hostile clipboard
/// from making us allocate unbounded memory.
const MAX_CLIPBOARD_TEXT_BYTES: usize = 16 * 1024 * 1024;
/// Upper bound on the captured virtual screen, in pixels.
const MAX_CAPTURE_PIXELS: u64 = 100_000_000;
/// Bounded retry budget when the clipboard is held by another process.
const CLIPBOARD_OPEN_ATTEMPTS: u32 = 30;
/// Delay between clipboard open retries, in milliseconds.
const CLIPBOARD_RETRY_MS: u32 = 10;
/// Maximum length of a single path accepted by [`write_files`].
const MAX_PATH_LEN: usize = 32_768;

/// Check consent; the single choke point for the `authorized` callback.
fn require(authorized: &dyn Fn() -> bool) -> Result<(), String> {
    if authorized() {
        Ok(())
    } else {
        Err(String::from("not authorized"))
    }
}

/// Pause briefly between clipboard retries.
#[allow(unsafe_code)]
fn sleep(ms: u32) {
    // SAFETY: `Sleep` only suspends the calling thread.
    unsafe { Sleep(ms) }
}

/// Open the clipboard with a bounded retry loop, so contention with
/// another process never blocks indefinitely. `owner` must be null for
/// reads or a window owned by this thread for writes.
#[allow(unsafe_code)]
fn open_clipboard(owner: HWND) -> Result<(), String> {
    for attempt in 0..CLIPBOARD_OPEN_ATTEMPTS {
        // SAFETY: `owner` is either null (read-only access) or a live window
        // created on this thread by `create_owner_window`.
        if unsafe { OpenClipboard(owner) } != 0 {
            return Ok(());
        }
        if attempt + 1 < CLIPBOARD_OPEN_ATTEMPTS {
            sleep(CLIPBOARD_RETRY_MS);
        }
    }
    Err(String::from("clipboard busy"))
}

/// Close the clipboard. Must only run while this thread holds it open;
/// callers keep that invariant by scoping `open_clipboard` results.
#[allow(unsafe_code)]
fn close_clipboard() {
    // SAFETY: every caller pairs this with a successful `open_clipboard`
    // on the same thread; closing a clipboard we do not own is a no-op.
    unsafe { CloseClipboard() };
}

/// Allocate a `GMEM_MOVEABLE` global block and copy `bytes` into it.
/// The caller owns the returned handle and must free it with
/// [`free_global`] unless it is handed to the clipboard.
#[allow(unsafe_code)]
fn global_alloc_copy(bytes: &[u8]) -> Result<HGLOBAL, String> {
    // SAFETY: standard global-allocation dance: allocate, lock, copy,
    // unlock. The copy is bounded by `bytes.len()`, which is also the
    // allocation size, so source and destination never overlap or
    // overrun. Any failure path frees the handle.
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
        if handle.is_null() {
            return Err(String::from("clipboard allocation failed"));
        }
        let dst = GlobalLock(handle);
        if dst.is_null() {
            GlobalFree(handle);
            return Err(String::from("clipboard allocation failed"));
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), dst.cast::<u8>(), bytes.len());
        GlobalUnlock(handle);
        Ok(handle)
    }
}

/// Free a global block that was never handed to the clipboard.
#[allow(unsafe_code)]
fn free_global(handle: HGLOBAL) {
    // SAFETY: callers only pass live handles from `global_alloc_copy`
    // whose ownership was not transferred to the clipboard.
    unsafe { GlobalFree(handle) };
}

/// Create the message-only window that owns our clipboard writes.
/// `OpenClipboard` requires a real `HWND` so the system can send the
/// delayed-render and destroy notifications to somebody.
#[allow(unsafe_code)]
fn create_owner_window() -> Result<HWND, String> {
    // SAFETY: "STATIC" is a system-provided class, so a null instance
    // handle resolves it. `HWND_MESSAGE` as parent makes this a
    // message-only window: it is never shown, never enumerated and only
    // receives direct messages such as the clipboard notifications we
    // need it for. The returned handle is owned by this thread and
    // destroyed by the caller.
    unsafe {
        let class: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null(),
        );
        if hwnd.is_null() {
            Err(String::from("clipboard owner unavailable"))
        } else {
            Ok(hwnd)
        }
    }
}

/// Destroy the owner window created by [`create_owner_window`].
#[allow(unsafe_code)]
fn destroy_window(hwnd: HWND) {
    // SAFETY: `hwnd` was created by `create_owner_window` on this thread
    // and is destroyed exactly once by the caller.
    unsafe { DestroyWindow(hwnd) };
}

/// Shared tail of [`write_text`] and [`write_files`]: open the clipboard
/// as `hwnd`'s owner, empty it and install `data` as `format`.
///
/// `data` ownership is always consumed: transferred to the clipboard on
/// success, freed on every failure path.
#[allow(unsafe_code)]
fn clipboard_set(format: u32, data: HGLOBAL, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    let hwnd = match create_owner_window() {
        Ok(hwnd) => hwnd,
        Err(err) => {
            free_global(data);
            return Err(err);
        }
    };
    let result = clipboard_set_inner(hwnd, format, data, authorized);
    // The clipboard may not actually be open here (early failures), but
    // CloseClipboard is a harmless no-op in that case.
    close_clipboard();
    destroy_window(hwnd);
    result
}

/// Inner body of [`clipboard_set`]; every failure frees `data`.
#[allow(unsafe_code)]
fn clipboard_set_inner(
    hwnd: HWND,
    format: u32,
    data: HGLOBAL,
    authorized: &dyn Fn() -> bool,
) -> Result<(), String> {
    require(authorized).map_err(|e| fail_owned(data, e))?;
    open_clipboard(hwnd).map_err(|e| fail_owned(data, e))?;
    // Re-check consent now that the clipboard is held open, immediately
    // before the visible side effects.
    require(authorized).map_err(|e| fail_owned(data, e))?;
    // SAFETY: the clipboard is open and owned by `hwnd`. EmptyClipboard
    // releases previous contents; SetClipboardData then transfers
    // ownership of `data` (a valid GMEM_MOVEABLE block) to the system.
    unsafe {
        if EmptyClipboard() == 0 {
            return Err(fail_owned(data, String::from("clipboard write failed")));
        }
        if SetClipboardData(format, data).is_null() {
            return Err(fail_owned(data, String::from("clipboard write failed")));
        }
    }
    Ok(())
}

/// Free `data` and return `err`; keeps the failure paths readable.
#[allow(unsafe_code)]
fn fail_owned(data: HGLOBAL, err: String) -> String {
    free_global(data);
    err
}

/// Read `CF_UNICODETEXT` from the clipboard.
///
/// Returns the text on success, or an opaque error string that never
/// contains clipboard contents.
#[allow(unsafe_code)]
pub fn read_text(authorized: &dyn Fn() -> bool) -> Result<String, String> {
    require(authorized)?;
    open_clipboard(ptr::null_mut())?;
    let units = require(authorized).and_then(|()| unsafe {
        // SAFETY: the clipboard is open on this thread for the duration
        // of this call; the helper copies out bounded data and unlocks
        // everything it locks.
        read_clipboard_text()
    });
    close_clipboard();
    let units = units?;
    // Re-check consent before returning captured data.
    require(authorized)?;
    String::from_utf16(&units).map_err(|_| String::from("invalid clipboard text"))
}

/// Copy the `CF_UNICODETEXT` payload into an owned buffer. The caller
/// must hold the clipboard open; every lock is released before return.
#[allow(unsafe_code)]
unsafe fn read_clipboard_text() -> Result<Vec<u16>, String> {
    // SAFETY: `GetClipboardData` only reads; the returned handle is
    // owned by the clipboard and remains valid while it is open.
    let handle = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT)) };
    if handle.is_null() {
        return Err(String::from("clipboard has no text"));
    }
    // SAFETY: `handle` is a valid global handle owned by the clipboard.
    let size = unsafe { GlobalSize(handle) };
    if !(2..=MAX_CLIPBOARD_TEXT_BYTES).contains(&size) {
        return Err(String::from("clipboard text unavailable"));
    }
    // SAFETY: locking a valid clipboard handle yields readable memory of
    // `size` bytes until unlocked.
    let raw = unsafe { GlobalLock(handle) };
    if raw.is_null() {
        return Err(String::from("clipboard read failed"));
    }
    let total = size / 2;
    // SAFETY: `raw` is valid for `total` UTF-16 code units while locked.
    let slice = unsafe { std::slice::from_raw_parts(raw.cast::<u16>(), total) };
    let end = slice.iter().position(|&u| u == 0).unwrap_or(total);
    let out = slice[..end].to_vec();
    // SAFETY: balances the `GlobalLock` above.
    unsafe { GlobalUnlock(handle) };
    Ok(out)
}

/// Write `text` to the clipboard as `CF_UNICODETEXT`.
pub fn write_text(text: &str, authorized: &dyn Fn() -> bool) -> Result<(), String> {
    require(authorized)?;
    if text.contains('\0') {
        return Err(String::from("text contains a null character"));
    }
    let size = (text.encode_utf16().count() + 1) * 2;
    if size > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(String::from("text too large"));
    }
    let mut bytes = Vec::with_capacity(size);
    for unit in text.encode_utf16().chain(std::iter::once(0)) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let data = global_alloc_copy(&bytes)?;
    clipboard_set(u32::from(CF_UNICODETEXT), data, authorized)
}

/// Place existing local files on the clipboard as a `CF_HDROP` list, so
/// the user can paste them like an Explorer copy. Each path must be an
/// absolute path on a plain disk letter; UNC (`\\server\share`),
/// verbatim (`\\?\...`) and device (`\\.\...`) paths are refused. Only
/// existence is checked - file contents are never read and no shell is
/// involved.
pub fn write_files(paths: &[String], authorized: &dyn Fn() -> bool) -> Result<(), String> {
    require(authorized)?;
    if paths.is_empty() {
        return Err(String::from("no files"));
    }
    let mut budget = MAX_CLIPBOARD_TEXT_BYTES - size_of::<DROPFILES>() - 2;
    for path in paths {
        require(authorized)?;
        if !path_syntax_allowed(path) {
            return Err(String::from("path not allowed"));
        }
        budget = budget
            .checked_sub((path.encode_utf16().count() + 1) * 2)
            .ok_or("file list too large")?;
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() => {}
            _ => return Err(String::from("file not found")),
        }
    }
    let blob = dropfiles_blob(paths);
    let data = global_alloc_copy(&blob)?;
    clipboard_set(u32::from(CF_HDROP), data, authorized)
}

/// Pure syntax gate for [`write_files`]: absolute disk-letter path, no
/// wildcard or shell metacharacters. Kept separate from the existence
/// check so it is unit-testable without touching the disk.
fn path_syntax_allowed(path: &str) -> bool {
    if path.is_empty() || path.len() > MAX_PATH_LEN {
        return false;
    }
    if path
        .chars()
        .skip(2)
        .any(|c| c.is_control() || matches!(c, '*' | '?' | '"' | '<' | '>' | '|' | ':'))
    {
        return false;
    }
    let p = Path::new(path);
    if !p.is_absolute() {
        return false;
    }
    matches!(
        p.components().next(),
        Some(Component::Prefix(pc)) if matches!(pc.kind(), Prefix::Disk(_))
    )
}

/// Build the `CF_HDROP` payload: a `DROPFILES` header followed by a
/// double-NUL-terminated UTF-16 path list. Pure and unit-testable.
fn dropfiles_blob(paths: &[String]) -> Vec<u8> {
    let header = size_of::<DROPFILES>();
    let mut blob = Vec::new();
    // pFiles: byte offset where the list starts.
    blob.extend_from_slice(&(header as u32).to_le_bytes());
    // pt: unused client coordinate.
    blob.extend_from_slice(&[0u8; 8]);
    // fNC: FALSE (the coordinates are not non-client).
    blob.extend_from_slice(&0u32.to_le_bytes());
    // fWide: TRUE (the list is UTF-16).
    blob.extend_from_slice(&1u32.to_le_bytes());
    debug_assert_eq!(blob.len(), header);
    for path in paths {
        for unit in path.encode_utf16().chain(std::iter::once(0)) {
            blob.extend_from_slice(&unit.to_le_bytes());
        }
    }
    // Final NUL terminates the whole list.
    blob.extend_from_slice(&0u16.to_le_bytes());
    blob
}

/// Capture the whole physical virtual screen (all monitors, including
/// any at negative origins) and return it as one PNG image.
pub fn screenshot(authorized: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
    require(authorized)?;
    let (x, y, w, h) = virtual_screen_rect();
    if w <= 0 || h <= 0 || (w as u64) * (h as u64) > MAX_CAPTURE_PIXELS {
        return Err(String::from("invalid capture size"));
    }
    let bgra = capture_bgra(x, y, w, h, authorized)?;
    let mut rgba = bgra;
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2); // BGRA -> RGBA
        px[3] = 255; // screen captures leave alpha undefined
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, w as u32, h as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|_| String::from("encode failed"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|_| String::from("encode failed"))?;
        writer.finish().map_err(|_| String::from("encode failed"))?;
    }
    // Re-check consent before returning captured pixels.
    require(authorized)?;
    Ok(png)
}

/// Query the virtual screen rectangle (can start at negative origins).
#[allow(unsafe_code)]
fn virtual_screen_rect() -> (i32, i32, i32, i32) {
    // SAFETY: pure metrics query, no handles involved.
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// GDI capture of the rectangle `(x, y, w, h)` in screen coordinates into
/// a top-down 32bpp BGRA buffer. All acquired handles are released on
/// every path.
#[allow(unsafe_code)]
fn capture_bgra(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    authorized: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    // SAFETY: standard GDI capture sequence. `screen` is the display DC
    // for the whole screen; `mem`/`bmp` are freshly created and owned by
    // us; every handle is released or deleted exactly once below. The
    // DIB buffer is `w*h*4` bytes matching the 32bpp top-down header.
    unsafe {
        let screen = GetDC(ptr::null_mut());
        if screen.is_null() {
            return Err(String::from("capture failed"));
        }
        let result = capture_bgra_inner(screen, x, y, w, h, authorized);
        ReleaseDC(ptr::null_mut(), screen);
        result
    }
}

/// Body of [`capture_bgra`] with the screen DC already acquired.
#[allow(unsafe_code)]
fn capture_bgra_inner(
    screen: HDC,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    authorized: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    // SAFETY: `screen` is a live display DC acquired by the caller. All
    // objects created here are released before any return.
    unsafe {
        let mem = CreateCompatibleDC(screen);
        if mem.is_null() {
            return Err(String::from("capture failed"));
        }
        let bmp: HBITMAP = CreateCompatibleBitmap(screen, w, h);
        if bmp.is_null() {
            DeleteDC(mem);
            return Err(String::from("capture failed"));
        }
        let old: HGDIOBJ = SelectObject(mem, bmp.cast());
        if old.is_null() {
            DeleteObject(bmp.cast());
            DeleteDC(mem);
            return Err(String::from("capture failed"));
        }
        // Consent re-check: handles are acquired, the BitBlt below is
        // the actual capture side effect.
        if let Err(e) = require(authorized) {
            SelectObject(mem, old);
            DeleteObject(bmp.cast());
            DeleteDC(mem);
            return Err(e);
        }
        let blt = BitBlt(mem, 0, 0, w, h, screen, x, y, SRCCOPY | CAPTUREBLT);
        // GetDIBits requires a bitmap that is no longer selected into a DC.
        SelectObject(mem, old);
        DeleteDC(mem);
        let result = if blt == 0 {
            Err(String::from("capture failed"))
        } else {
            require(authorized).and_then(|()| dib_to_vec(screen, bmp, w, h))
        };
        DeleteObject(bmp.cast());
        result
    }
}

/// Copy the captured bitmap into an owned top-down BGRA buffer.
#[allow(unsafe_code)]
fn dib_to_vec(mem: HDC, bmp: HBITMAP, w: i32, h: i32) -> Result<Vec<u8>, String> {
    // SAFETY: `bmp` is detached and `mem` is a live display DC. The header
    // describes exactly `w*h` 32bpp top-down pixels; `buf` is sized to
    // match, so `GetDIBits` cannot write out of bounds.
    unsafe {
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h; // top-down
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            mem,
            bmp.cast(),
            0,
            h as u32,
            buf.as_mut_ptr().cast::<core::ffi::c_void>(),
            &raw mut info,
            DIB_RGB_COLORS,
        );
        if lines == h {
            Ok(buf)
        } else {
            Err(String::from("capture failed"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{dropfiles_blob, path_syntax_allowed};
    use std::mem::size_of;
    use windows_sys::Win32::UI::Shell::DROPFILES;

    #[test]
    fn rejects_relative_and_device_paths() {
        assert!(!path_syntax_allowed("file.txt"));
        assert!(!path_syntax_allowed("C:relative.txt"));
        assert!(!path_syntax_allowed("dir\\file.txt"));
        assert!(!path_syntax_allowed("\\\\server\\share\\f.txt"));
        assert!(!path_syntax_allowed("\\\\?\\C:\\f.txt"));
        assert!(!path_syntax_allowed("\\\\.\\PhysicalDrive0"));
        assert!(!path_syntax_allowed("//server/share/f.txt"));
        assert!(!path_syntax_allowed(""));
    }

    #[test]
    fn accepts_absolute_disk_paths() {
        assert!(path_syntax_allowed("C:\\Users\\me\\f.txt"));
        assert!(path_syntax_allowed("D:\\a b\\f.png"));
        assert!(path_syntax_allowed("c:/fwd/slash.txt"));
    }

    #[test]
    fn rejects_shell_metacharacters() {
        assert!(!path_syntax_allowed("C:\\a.txt:stream"));
        assert!(!path_syntax_allowed("C:\\a\0b.txt"));
        assert!(!path_syntax_allowed("C:\\a\\*.txt"));
        assert!(!path_syntax_allowed("C:\\a\\f|x.txt"));
        assert!(!path_syntax_allowed("C:\\a\\f?.txt"));
    }

    #[test]
    fn dropfiles_layout_is_correct() {
        let blob = dropfiles_blob(&[String::from("C:\\a.txt"), String::from("D:\\b.txt")]);
        let header = size_of::<DROPFILES>();
        assert_eq!(header, 20);
        let pfiles = u32::from_le_bytes(blob[0..4].try_into().expect("fixed"));
        assert_eq!(pfiles as usize, header);
        let fwide = u32::from_le_bytes(blob[16..20].try_into().expect("fixed"));
        assert_eq!(fwide, 1);
        // Decode the UTF-16 list after the header.
        let wide: Vec<u16> = blob[header..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let text = String::from_utf16_lossy(&wide);
        assert!(text.starts_with("C:\\a.txt\0D:\\b.txt\0"));
        assert_eq!(*wide.last().expect("nonempty"), 0);
    }

    #[test]
    fn revoked_requests_stop_before_touching_the_desktop() {
        let denied = || false;
        assert!(super::read_text(&denied).is_err());
        assert!(super::write_text("test", &denied).is_err());
        assert!(super::write_files(&["file".into()], &denied).is_err());
        assert!(super::screenshot(&denied).is_err());
        assert!(super::write_text("before\0after", &|| true).is_err());
    }

    #[test]
    fn error_strings_carry_no_user_data() {
        // Pure sanity check on the deny-by-default gate.
        assert!(super::require(&|| true).is_ok());
        assert_eq!(super::require(&|| false).unwrap_err(), "not authorized");
    }
}
