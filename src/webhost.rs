//! Local `WebView2` window host for the PixPilot control window.
//! Adapted from PixTray's `webhost.rs` (GPL-3.0-or-later,
//! <https://github.com/OhLasFar/pixtray>): one window per process, created
//! on the calling (STA) thread.
//!
//! Compared to the PixTray original this host is standalone and strictly
//! local: no `WM_COPYDATA`, no single-instance forwarding, no IPC payloads
//! from other processes, no navigation, no popups and no untrusted content.
//! The page is embedded HTML loaded with `NavigateToString`, every
//! navigation away is cancelled, new windows are refused, background
//! networking is off, and no folder mappings are declared by default.
//!
//! SAFETY (whole module): Win32/WebView2 calls run on the single STA UI
//! thread that created the window; pointers passed are stack-owned or
//! live until the call returns; `lparam` casts follow the documented
//! layout of each message.

#![allow(
    unsafe_code,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::doc_markdown,
    clippy::format_collect
)]

use std::cell::RefCell;
use std::path::PathBuf;

use serde_json::Value;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, COREWEBVIEW2_HOST_RESOURCE_ACCESS_KIND_DENY_CORS,
    COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC, CreateCoreWebView2EnvironmentWithOptions,
    GetAvailableCoreWebView2BrowserVersionString, ICoreWebView2, ICoreWebView2_3,
    ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Environment,
    ICoreWebView2EnvironmentOptions, ICoreWebView2Settings3,
};
use webview2_com::{
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, WebMessageReceivedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetMessageW, IDC_ARROW, LoadCursorW, LoadIconW, MINMAXINFO, MSG, PostMessageW,
    RegisterClassExW, SW_MAXIMIZE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow,
    SetWindowPos, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_DPICHANGED, WM_GETMINMAXINFO, WM_HOTKEY, WM_KILLFOCUS, WM_MOVE, WM_SETFOCUS, WM_SIZE,
    WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};
use windows::core::{Interface, PCWSTR, PWSTR};

/// Posted by worker threads (see [`post_app`]); handled by `on_app`.
pub const WM_APP_EVENT: u32 = WM_APP + 1;

// Dispattern type stack, embedded (no network). Licences: web/fonts/OFL.txt.
const FONTS: [(&str, &[u8]); 3] = [
    (
        "Figtree",
        include_bytes!("web/fonts/figtree-latin-wght-normal.woff2"),
    ),
    (
        "Syne",
        include_bytes!("web/fonts/syne-latin-wght-normal.woff2"),
    ),
    (
        "JetBrains Mono",
        include_bytes!("web/fonts/jetbrains-mono-latin-wght-normal.woff2"),
    ),
];

/// `page` with its `/*@FONTS@*/` marker replaced by the embedded fonts.
#[must_use]
pub fn with_fonts(page: &str) -> String {
    use base64::Engine as _;
    let faces: String = FONTS
        .iter()
        .map(|(name, bytes)| {
            format!(
                "@font-face{{font-family:\"{name}\";font-weight:100 900;font-display:block;\
                 src:url(data:font/woff2;base64,{}) format(\"woff2\")}}\n",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )
        })
        .collect();
    page.replacen("/*@FONTS@*/", &faces, 1)
}

/// Everything a window needs. Handlers run on the UI thread.
pub struct Spec {
    /// Window class.
    pub class: &'static str,
    /// Window title.
    pub title: String,
    /// Initial client size in 96-dpi pixels.
    pub size: (i32, i32),
    /// Minimum client size in 96-dpi pixels.
    pub min: (i32, i32),
    /// Start maximized.
    pub maximized: bool,
    /// Start with a light theme (title bar + background).
    pub light: bool,
    /// Full page HTML (fonts already injected).
    pub page: String,
    /// `(host, folder)` pairs served at `https://<host>/`.
    pub mappings: Vec<(String, PathBuf)>,
    /// `WebView2` user data folder (a dedicated local profile).
    pub data_dir: PathBuf,
    /// JSON message from the page.
    pub on_message: Box<dyn Fn(&str)>,
    /// [`WM_APP_EVENT`] from a worker thread.
    pub on_app: Box<dyn Fn()>,
    /// Emergency stop hotkey (`WM_HOTKEY`), when registered.
    pub on_hotkey: Option<Box<dyn Fn()>>,
    /// Focus change of the control window (`true` = focused).
    pub on_focus: Option<Box<dyn Fn(bool)>>,
    /// Close requested: `true` lets the window close.
    pub on_close: Box<dyn Fn() -> bool>,
    /// `WebView2` could not start (the caller fails closed).
    pub on_fail: Box<dyn Fn()>,
}

struct Host {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
}

thread_local! {
    static SPEC: RefCell<Option<Spec>> = const { RefCell::new(None) };
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
    static HWND_V: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Is a usable WebView2 runtime installed?
#[must_use]
pub fn runtime_available() -> bool {
    let mut ver = PWSTR::null();
    // SAFETY: out pointer to a stack PWSTR, freed by take_pwstr.
    let ok = unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &raw mut ver) }
        .is_ok()
        && !ver.is_null();
    if !ver.is_null() {
        let _ = take_pwstr(ver);
    }
    ok
}

/// Create the window and start `WebView2` (asynchronously); then call
/// [`run_loop`]. Returns the window handle.
pub fn open(spec: Spec) -> Result<isize, String> {
    // SAFETY: COM init for this (UI) thread; WebView2 requires an STA.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let hwnd = create_window(&spec).ok_or("cannot create the window")?;
    HWND_V.with(|v| v.set(hwnd.0 as isize));
    let data_dir = spec.data_dir.clone();
    SPEC.with(|s| *s.borrow_mut() = Some(spec));
    start_webview(hwnd, &data_dir).map_err(|e| format!("WebView2: {e:?}"))?;
    Ok(hwnd.0 as isize)
}

/// Pump messages until the window is destroyed.
pub fn run_loop() {
    let mut msg = MSG::default();
    // SAFETY: standard message loop on the thread owning the window.
    unsafe {
        while GetMessageW(&raw mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }
}

/// Send a JSON message to the page.
pub fn post(v: &Value) {
    let s = wide(&v.to_string());
    HOST.with(|h| {
        if let Some(h) = h.borrow().as_ref() {
            // SAFETY: `s` outlives the call; the webview is ours.
            unsafe {
                let _ = h.webview.PostWebMessageAsJson(PCWSTR(s.as_ptr()));
            }
        }
    });
}

/// Wake the UI thread from a worker (`on_app`). Thread-safe.
pub fn post_app(hwnd: isize) {
    // SAFETY: posting to a window handle is thread-safe; a stale handle
    // just fails.
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd as *mut _)),
            WM_APP_EVENT,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

/// Close our window (from the UI thread), skipping `on_close`.
pub fn destroy() {
    let h = HWND_V.with(std::cell::Cell::get);
    if h != 0 {
        // SAFETY: our own window.
        unsafe {
            let _ = DestroyWindow(HWND(h as *mut _));
        }
    }
}

/// Light or dark title bar (follows the page theme).
fn title_bar(hwnd: HWND, light: bool) {
    let dark: i32 = i32::from(!light);
    // SAFETY: our own window; the attribute is a 4-byte BOOL.
    unsafe {
        let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            4,
        );
    }
}

/// The page switched theme (`{"type":"theme","light":bool}`): match the
/// title bar and the background shown while resizing.
fn on_theme(light: bool) {
    let h = HWND_V.with(std::cell::Cell::get);
    if h != 0 {
        title_bar(HWND(h as *mut _), light);
    }
    HOST.with(|h| {
        if let Some(h) = h.borrow().as_ref()
            && let Ok(c2) = h.controller.cast::<ICoreWebView2Controller2>()
        {
            // SAFETY: plain setter on our controller, UI thread.
            unsafe {
                let _ = c2.SetDefaultBackgroundColor(background(light));
            }
        }
    });
}

fn background(light: bool) -> COREWEBVIEW2_COLOR {
    if light {
        COREWEBVIEW2_COLOR {
            A: 255,
            R: 0xf6,
            G: 0xf3,
            B: 0xf7,
        }
    } else {
        COREWEBVIEW2_COLOR {
            A: 255,
            R: 0x09,
            G: 0x08,
            B: 0x0b,
        }
    }
}

fn create_window(spec: &Spec) -> Option<HWND> {
    let light = spec.light;
    // The class name must outlive the registration: leak it (one per
    // process).
    let class: &'static [u16] = Box::leak(wide(spec.class).into_boxed_slice());
    let title = wide(&spec.title);
    // SAFETY: see module docs.
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class.as_ptr()),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            // The exe's icon (resource 1), also in the taskbar.
            hIcon: LoadIconW(Some(hinst.into()), PCWSTR(std::ptr::without_provenance(1)))
                .unwrap_or_default(),
            // Page background: no white flash before the first paint.
            hbrBackground: windows::Win32::Graphics::Gdi::CreateSolidBrush(
                windows::Win32::Foundation::COLORREF(if light { 0x00f7_f3f6 } else { 0x000b_0809 }),
            ),
            ..Default::default()
        };
        RegisterClassExW(&raw const wc);
        let dpi = windows::Win32::UI::HiDpi::GetDpiForSystem().max(96) as i32;
        let scale = |v: i32| v * dpi / 96;
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale(spec.size.0),
            scale(spec.size.1),
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;
        title_bar(hwnd, light);
        let _ = ShowWindow(hwnd, if spec.maximized { SW_MAXIMIZE } else { SW_SHOW });
        let _ = SetForegroundWindow(hwnd);
        Some(hwnd)
    }
}

fn start_webview(hwnd: HWND, data_dir: &std::path::Path) -> windows::core::Result<()> {
    let options = CoreWebView2EnvironmentOptions::default();
    // Local page only: keep the browser from phoning home.
    // SAFETY: plain setter on an options object we own.
    unsafe {
        options.set_additional_browser_arguments(
            "--disable-background-networking --disable-component-update --disable-sync \
             --no-first-run --disable-features=msSmartScreenProtection"
                .to_string(),
        );
    }
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let dir = wide(&data_dir.to_string_lossy());
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |hr: windows::core::Result<()>, env: Option<ICoreWebView2Environment>| {
            let (Ok(()), Some(env)) = (hr, env) else {
                fail();
                return Ok(());
            };
            let ch = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                move |hr: windows::core::Result<()>, ctl: Option<ICoreWebView2Controller>| {
                    match (hr, ctl) {
                        (Ok(()), Some(ctl)) => {
                            if let Err(e) = attach(hwnd, ctl) {
                                eprintln!("PixPilot: webview attach failed: {e:?}");
                                fail();
                            }
                        }
                        _ => fail(),
                    }
                    Ok(())
                },
            ));
            // SAFETY: `hwnd` is our live window on this thread.
            if unsafe { env.CreateCoreWebView2Controller(hwnd, &ch) }.is_err() {
                fail();
            }
            Ok(())
        },
    ));
    // SAFETY: `dir` lives until the call returns (the API copies it).
    unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            PCWSTR(dir.as_ptr()),
            &options,
            &handler,
        )
    }
}

/// `WebView2` could not start: no consent UI, so fail closed.
fn fail() {
    eprintln!("PixPilot: WebView2 failed to start");
    destroy();
    SPEC.with(|s| {
        if let Some(s) = s.borrow().as_ref() {
            (s.on_fail)();
        }
    });
}

fn attach(hwnd: HWND, controller: ICoreWebView2Controller) -> windows::core::Result<()> {
    let light = SPEC.with(|s| s.borrow().as_ref().is_some_and(|s| s.light));
    // SAFETY: see module docs; every interface is used on this thread.
    unsafe {
        if let Ok(c2) = controller.cast::<ICoreWebView2Controller2>() {
            let _ = c2.SetDefaultBackgroundColor(background(light));
        }
        let webview = controller.CoreWebView2()?;
        let settings = webview.Settings()?;
        let _ = settings.SetIsStatusBarEnabled(false);
        let _ = settings.SetIsZoomControlEnabled(false);
        let _ = settings.SetAreDefaultContextMenusEnabled(false);
        let _ = settings.SetAreDevToolsEnabled(cfg!(debug_assertions));
        let _ = settings.SetIsBuiltInErrorPageEnabled(false);
        if let Ok(s3) = settings.cast::<ICoreWebView2Settings3>() {
            let _ = s3.SetAreBrowserAcceleratorKeysEnabled(false);
        }
        if let Ok(w3) = webview.cast::<ICoreWebView2_3>() {
            let maps = SPEC.with(|s| {
                s.borrow()
                    .as_ref()
                    .map(|s| s.mappings.clone())
                    .unwrap_or_default()
            });
            for (host, dir) in maps {
                let _ = std::fs::create_dir_all(&dir);
                let h = wide(&host);
                let d = wide(&dir.to_string_lossy());
                let _ = w3.SetVirtualHostNameToFolderMapping(
                    PCWSTR(h.as_ptr()),
                    PCWSTR(d.as_ptr()),
                    COREWEBVIEW2_HOST_RESOURCE_ACCESS_KIND_DENY_CORS,
                );
            }
        }

        let mut token = 0i64;
        // Allow the initial NavigateToString only. A later data URL must
        // never inherit the consent page's native message bridge.
        let initial = std::cell::Cell::new(true);
        webview.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let mut uri = PWSTR::null();
                    args.Uri(&raw mut uri)?;
                    let uri = take_pwstr(uri);
                    if !initial.replace(false)
                        || !(uri.starts_with("data:") || uri == "about:blank")
                    {
                        args.SetCancel(true)?;
                    }
                }
                Ok(())
            })),
            &raw mut token,
        )?;
        webview.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetHandled(true)?;
                }
                Ok(())
            })),
            &raw mut token,
        )?;
        webview.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    let mut json = PWSTR::null();
                    args.WebMessageAsJson(&raw mut json)?;
                    let json = take_pwstr(json);
                    if let Ok(v) = serde_json::from_str::<Value>(&json)
                        && v["type"] == "theme"
                    {
                        on_theme(v["light"].as_bool().unwrap_or(false));
                        return Ok(());
                    }
                    SPEC.with(|s| {
                        if let Some(s) = s.borrow().as_ref() {
                            (s.on_message)(&json);
                        }
                    });
                }
                Ok(())
            })),
            &raw mut token,
        )?;

        resize(hwnd, &controller);
        controller.SetIsVisible(true)?;
        let page = SPEC.with(|s| {
            s.borrow()
                .as_ref()
                .map(|s| wide(&s.page))
                .unwrap_or_default()
        });
        webview.NavigateToString(PCWSTR(page.as_ptr()))?;
        let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        HOST.with(|h| {
            *h.borrow_mut() = Some(Host {
                controller,
                webview,
            });
        });
    }
    Ok(())
}

fn resize(hwnd: HWND, controller: &ICoreWebView2Controller) {
    let mut rc = RECT::default();
    // SAFETY: out pointer to a stack RECT.
    unsafe {
        let _ = GetClientRect(hwnd, &raw mut rc);
        let _ = controller.SetBounds(rc);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let with_host = |f: &dyn Fn(&Host)| {
        HOST.with(|h| {
            if let Some(h) = h.borrow().as_ref() {
                f(h);
            }
        });
    };
    let with_spec = |f: &dyn Fn(&Spec)| {
        SPEC.with(|s| {
            if let Some(s) = s.borrow().as_ref() {
                f(s);
            }
        });
    };
    // SAFETY: see module docs.
    unsafe {
        match msg {
            WM_SIZE => {
                with_host(&|h| resize(hwnd, &h.controller));
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
                let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as i32;
                let min = SPEC.with(|s| s.borrow().as_ref().map_or((680, 520), |s| s.min));
                mmi.ptMinTrackSize.x = min.0 * dpi / 96;
                mmi.ptMinTrackSize.y = min.1 * dpi / 96;
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                LRESULT(0)
            }
            WM_MOVE => {
                with_host(&|h| {
                    let _ = h.controller.NotifyParentWindowPositionChanged();
                });
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_SETFOCUS => {
                with_spec(&|s| {
                    if let Some(f) = &s.on_focus {
                        f(true);
                    }
                });
                with_host(&|h| {
                    let _ = h
                        .controller
                        .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
                });
                LRESULT(0)
            }
            WM_KILLFOCUS => {
                with_spec(&|s| {
                    if let Some(f) = &s.on_focus {
                        f(false);
                    }
                });
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_HOTKEY => {
                with_spec(&|s| {
                    if let Some(f) = &s.on_hotkey {
                        f();
                    }
                });
                LRESULT(0)
            }
            WM_APP_EVENT => {
                with_spec(&|s| (s.on_app)());
                LRESULT(0)
            }
            WM_CLOSE => {
                let allow = SPEC.with(|s| s.borrow().as_ref().is_none_or(|s| (s.on_close)()));
                if allow {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                // Tear WebView2 down: browser processes exit with the
                // window. The process keeps running (tray mode): the
                // caller decides when to quit via its own message loop.
                if let Some(h) = HOST.with(|h| h.borrow_mut().take()) {
                    let _ = h.controller.Close();
                }
                HWND_V.with(|v| v.set(0));
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fonts_are_injected() {
        let p = super::with_fonts("<style>/*@FONTS@*/</style>");
        assert_eq!(p.matches("@font-face").count(), 3);
        assert!(!p.contains("/*@FONTS@*/"));
    }
}
