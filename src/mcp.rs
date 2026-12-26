//! MCP stdio server (rmcp) for scoped agent mouse and keyboard control.
//!
//! Disabled by consent, not by a flag: every input tool fails closed with
//! `NOT_AUTHORIZED` until the local user grants a window or desktop session
//! in the `PixPilot` window - or until `bypass_all` in `config.json` arms
//! it automatically ([`crate::state::auto_arm`], still refused without the
//! emergency stop). The server itself runs from process start in `mcp` mode (so
//! `initialize`, `tools/list` and `status` always answer), including in
//! `--headless` where granting is impossible by construction.
//!
//! stdout is reserved for the MCP protocol; diagnostics go to stderr.

use std::sync::atomic::Ordering;
use std::sync::{Arc, TryLockError};
use std::time::Instant;

use base64::Engine as _;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::{Value, json};

use crate::desktop_data;
use crate::input::{self, Action};
use crate::session::{ActiveGrant, GrantScope};
use crate::state::{self, Shared};

/// Server instructions sent at `initialize`.
const INSTRUCTIONS: &str = "PixPilot gives you mouse and keyboard control only while the local user keeps agent control enabled (the PixPilot tray icon, the control window or `bypass_all` in config.json, which arms it automatically; Ctrl+Alt+F10, the banner or the `stop` tool ends it instantly). You have your own on-screen cursor that the user watches glide to each action (their pointer stays theirs): call set_cursor once with your name. You work on the user's desktop by default; use_desktop \"agent\" moves you to a hidden agent desktop the user watches in a viewer. launch_app starts apps on the active desktop and, by default, focuses the window the app already has there - even one minimized to tray or running elevated - instead of opening a new one. Call status first: when `state` is \"active\" with `scope` \"desktop\", positions are absolute virtual-screen pixels across all monitors and clipboard_read, clipboard_write, clipboard_files and screenshot are unlocked. Action tools also take `window` (an id from the `windows` tool, or a raw handle in hex like 0xF01E4) or `background` to act on a window without moving the cursor or taking focus; `backend` in the result reports how the action was delivered and `window` the title of the window that received it - check it when windows overlap, since a bare x,y click lands on whatever is topmost at the point and goes stale the instant an app reflows its layout. For dynamic or web content prefer `elements` + `click` with `element` (#N or a unique name substring), which activates that exact control even after it moved. Keyboard actions go to the current focus (or the window's focused control with `window`); posted modifier chords are reported via modifier_delivery because Chromium-family apps may ignore them. If you cannot use `screenshot`, call `elements` for a numbered text tree of a window's controls and `click` its #N index. If state is \"disabled\", stop: you cannot request consent yourself; only the user can enable it, or auto-arm it with `bypass_all` in config.json. The grant survives client disconnects. Two Windows walls are reported, not bypassed: an elevated (admin) target answers ELEVATED_TARGET - approve it by hand or relaunch PixPilot as administrator; while a UAC consent or the lock screen owns the secure desktop every read and action answers SECURE_DESKTOP and status reports secure_desktop:true. If PixPilot itself misbehaves, prepare a report with report_bug and offer to file it with the user's OK. Never type or read secrets.";

/// Keys accepted by `press_key`.
const KEYS: [&str; 12] = [
    "enter",
    "tab",
    "escape",
    "backspace",
    "delete",
    "left",
    "right",
    "up",
    "down",
    "home",
    "end",
    "space",
];

/// Buttons accepted by `click` for a window grant.
const BUTTONS: [&str; 3] = ["left", "right", "double"];

/// Buttons accepted by `click` for a desktop grant.
const DESKTOP_BUTTONS: [&str; 4] = ["left", "right", "double", "middle"];

/// The MCP server bound to this process's shared consent state.
#[derive(Clone)]
pub struct PilotServer {
    shared: Arc<Shared>,
}

impl PilotServer {
    /// New server over the shared state.
    #[must_use]
    pub fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    /// Serve MCP on stdio until the client disconnects. Blocking; run on a
    /// dedicated thread when a UI is up (`mcp`), or on the main thread for
    /// `--headless`. Returns the process exit code.
    pub fn run(shared: Arc<Shared>) -> i32 {
        if shared.headless {
            // `bypass_all`: a headless server has no UI thread to arm
            // from, so it arms here. Still fails closed while no
            // interactive PixPilot holds the emergency stop. (The
            // `mcp` sidecar arms in `control::run` instead.)
            crate::state::auto_arm(&shared, crate::control::emergency_stop_held());
        } else {
            crate::cursor::enable();
        }
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("PixPilot mcp: tokio runtime: {e}");
                return 1;
            }
        };
        rt.block_on(async move {
            use rmcp::ServiceExt as _;
            // `serve` returns only after the protocol handshake succeeded,
            // which is the earliest moment the UI may allow a grant.
            match Self::new(Arc::clone(&shared))
                .serve(rmcp::transport::stdio())
                .await
            {
                Ok(running) => {
                    shared.connected.store(true, Ordering::SeqCst);
                    crate::control::notify_ui(&shared);
                    if let Err(e) = running.waiting().await {
                        eprintln!("PixPilot mcp: service task ended: {e}");
                    }
                }
                Err(e) => eprintln!("PixPilot mcp: serve: {e}"),
            }
            // Disconnect (or a failed handshake), before the runtime is
            // torn down: no action may land from now on. The armed grant
            // in session.json survives: it is the user's consent, not
            // the client's session; a new mcp process picks it right up.
            // Give an in-flight action a bounded window to release held
            // buttons or keys.
            shared.connected.store(false, Ordering::SeqCst);
            state::drain_actions(&shared);
        });
        0
    }

    /// The currently live grant, if any.
    fn current_grant(&self) -> Option<ActiveGrant> {
        self.shared
            .session
            .lock()
            .ok()
            .and_then(|s| s.authorized(Instant::now()))
    }

    /// A currently live whole-desktop grant, or a tool-level error.
    fn desktop_grant(&self) -> Result<ActiveGrant, (String, String)> {
        match self.current_grant() {
            Some(g) if g.scope.is_desktop() => Ok(g),
            _ => Err((
                "NOT_AUTHORIZED".to_string(),
                "desktop consent is not active".to_string(),
            )),
        }
    }

    /// `status`: `{"state":"disabled","scope":null}` or, while a grant
    /// lives, the active desktop scope plus the virtual-screen geometry
    /// across all monitors. `remaining_seconds` is null for a grant that
    /// lasts until the user stops it.
    fn status(&self) -> CallToolResult {
        let Some(g) = self.current_grant() else {
            return json_result(&json!({"state": "disabled", "scope": null}));
        };
        if !g.scope.is_desktop() {
            return json_result(&json!({"state": "disabled", "scope": null}));
        }
        let remaining = g.remaining.map(|r| r.as_secs());
        json_result(&json!({
            "state": "active",
            "scope": "desktop",
            "desktop": input::desktop_bounds(),
            "remaining_seconds": remaining,
            "cursor": crate::cursor::identity().to_json(),
            "workspace": desktop_state(),
            "secure_desktop": crate::integrity::secure_desktop_active(),
        }))
    }

    /// `use_desktop`: act on the user's desktop or on the hidden agent
    /// desktop. Needs the desktop grant (it decides where input goes).
    fn use_desktop(&self, args: &Value) -> CallToolResult {
        if let Err((code, msg)) = self.desktop_grant() {
            return error_result(&code, &msg);
        }
        let agent = match args.get("desktop").and_then(Value::as_str) {
            Some("agent") => true,
            Some("user") => false,
            _ => {
                return error_result(
                    "INVALID_ARGUMENT",
                    "`desktop` must be \"user\" or \"agent\"",
                );
            }
        };
        if let Err(e) = crate::agentdesk::set_active(agent) {
            return error_result("DESKTOP_FAILED", &e);
        }
        crate::cursor::set_virtual(agent);
        if agent {
            crate::viewer::open();
        } else {
            crate::agentdesk::show_user();
        }
        json_result(&desktop_state())
    }

    /// `launch_app`: start an app on the active desktop - the user's
    /// own desktop by default, the agent desktop while `use_desktop
    /// agent` is set - or focus the window it already has there
    /// (`reuse`, on by default), and report the desktop's windows.
    async fn launch_app(&self, args: &Value) -> CallToolResult {
        if let Err((code, msg)) = self.desktop_grant() {
            return error_result(&code, &msg);
        }
        let (app, app_args, reuse) = match parse_launch(args) {
            Ok(v) => v,
            Err(e) => return error_result("INVALID_ARGUMENT", &e),
        };
        let launched = tokio::task::spawn_blocking(move || {
            let agent = crate::agentdesk::active();
            crate::agentdesk::launch_or_focus(&app, &app_args, reuse).map(|o| (agent, o))
        })
        .await;
        match launched {
            Ok(Ok((agent, outcome))) => json_result(&launch_json(outcome, agent)),
            Ok(Err(e)) => error_result("LAUNCH_FAILED", &e),
            Err(e) => error_result("INTERNAL", &e.to_string()),
        }
    }

    /// `set_cursor`: the agent names and styles its own cursor. Works
    /// without a grant (it changes nothing on the desktop); the user's
    /// `cursor.json` pins still win.
    fn set_cursor(args: &Value) -> CallToolResult {
        match parse_cursor_request(args) {
            Ok(req) => json_result(&crate::cursor::configure(req).to_json()),
            Err(e) => error_result("INVALID_ARGUMENT", &e),
        }
    }

    /// `stop`: the agent ends the session early. Always succeeds.
    fn stop(&self) -> CallToolResult {
        revoke_and_notify(&self.shared);
        json_result(&json!({"state": "disabled", "scope": null}))
    }

    /// Run one input action against the captured grant. The grant is
    /// captured before argument validation and scheduling so a later grant
    /// can never widen or revive this action.
    async fn perform(
        &self,
        grant: ActiveGrant,
        action: Action,
        target: Option<input::MessageTarget>,
    ) -> CallToolResult {
        let shared = Arc::clone(&self.shared);
        // A `window`-posted modifier chord is easy to mistake for real
        // delivery; report it so the caller knows to verify (issue #25).
        let posted_chord = matches!(&action, Action::Key(spec) if spec.contains('+'));
        let job = move || {
            if crate::agentdesk::active() {
                crate::agentdesk::run(move || run_action(&shared, &grant, action, target))
                    .unwrap_or_else(|e| Err(("INPUT_FAILED".to_string(), e)))
            } else {
                run_action(&shared, &grant, action, target)
            }
        };
        match tokio::task::spawn_blocking(job).await {
            Ok(Ok(outcome)) => {
                let mut v = json!({"ok": true, "backend": outcome.backend});
                if let Some(w) = outcome.window {
                    v["window"] = json!(w);
                }
                if let Some(e) = outcome.element {
                    v["element"] = json!(e);
                }
                if posted_chord && outcome.backend == "message" {
                    v["modifier_delivery"] = json!("posted");
                }
                json_result(&v)
            }
            Ok(Err((code, msg))) => error_result(&code, &msg),
            Err(e) => error_result("INTERNAL", &e.to_string()),
        }
    }

    /// `windows`: list the eligible top-level windows for background
    /// targeting. Same grant discipline as other desktop reads.
    async fn windows(&self) -> CallToolResult {
        match self
            .desktop_call(true, |authorized| {
                let _ = authorized;
                Ok(input::windows())
            })
            .await
        {
            Ok(list) => json_result(&json!({"windows": list})),
            Err((code, msg)) => error_result(&code, &msg),
        }
    }

    /// `elements`: the numbered UIA tree of a window (or the screen) as
    /// text - the `windows` -> `elements` -> `click` flow for models
    /// without vision (issue #12). Same grant discipline as `windows`.
    async fn elements(&self, args: &Value) -> CallToolResult {
        let (root, key) = match elements_scope(args) {
            Ok(s) => s,
            Err(e) => return error_result("INVALID_ARGUMENT", &e),
        };
        match self
            .desktop_call(true, move |authorized| {
                let _ = authorized;
                input::elements::dump(&root, &key)
            })
            .await
        {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err((code, msg)) => error_result(&code, &msg),
        }
    }

    /// Run one desktop data call under the same action lock and exact
    /// grant generation as input. Sensitive results are checked again
    /// before they are returned; side-effect calls pass the live callback
    /// through to the backend so it can stop before each OS mutation.
    async fn desktop_call<T, F>(&self, sensitive: bool, f: F) -> Result<T, (String, String)>
    where
        T: Send + 'static,
        F: FnOnce(&dyn Fn() -> bool) -> Result<T, String> + Send + 'static,
    {
        let grant = self.desktop_grant()?;
        let shared = Arc::clone(&self.shared);
        let job = move || {
            if crate::agentdesk::active() {
                // On the agent desktop's own thread, window and UIA calls
                // see the agent desktop.
                crate::agentdesk::run(move || run_desktop_data(&shared, &grant, sensitive, f))
                    .unwrap_or_else(|e| Err(("DESKTOP_FAILED".to_string(), e)))
            } else {
                run_desktop_data(&shared, &grant, sensitive, f)
            }
        };
        tokio::task::spawn_blocking(job)
            .await
            .map_err(|e| ("INTERNAL".to_string(), e.to_string()))?
    }

    async fn clipboard_read(&self) -> CallToolResult {
        match self
            .desktop_call(true, |authorized| {
                let text = desktop_data::read_text(authorized)?;
                Ok(json_result(&json!({"text": text})))
            })
            .await
        {
            Ok(result) => result,
            Err((code, msg)) => error_result(&code, &msg),
        }
    }

    async fn clipboard_write(&self, text: String) -> CallToolResult {
        match self
            .desktop_call(false, move |authorized| {
                desktop_data::write_text(&text, authorized)
            })
            .await
        {
            Ok(()) => json_result(&json!({"ok": true})),
            Err((code, msg)) => error_result(&code, &msg),
        }
    }

    async fn clipboard_files(&self, paths: Vec<String>) -> CallToolResult {
        let count = paths.len();
        match self
            .desktop_call(false, move |authorized| {
                desktop_data::write_files(&paths, authorized)
            })
            .await
        {
            Ok(()) => json_result(&json!({"ok": true, "count": count})),
            Err((code, msg)) => error_result(&code, &msg),
        }
    }

    async fn screenshot(&self) -> CallToolResult {
        match self
            .desktop_call(true, |authorized| {
                let png = if crate::agentdesk::active() {
                    crate::agentdesk::screenshot_png()?
                } else {
                    desktop_data::screenshot(authorized)?
                };
                Ok(base64::engine::general_purpose::STANDARD.encode(png))
            })
            .await
        {
            Ok(image) => CallToolResult::success(vec![ContentBlock::image(image, "image/png")]),
            Err((code, msg)) => error_result(&code, &msg),
        }
    }
}

/// Revoke the grant (if any) and tell the UI to refresh.
fn revoke_and_notify(shared: &Shared) {
    if let Ok(mut s) = shared.session.lock() {
        s.revoke();
    }
    crate::control::notify_ui(shared);
}

fn internal() -> (String, String) {
    ("INTERNAL".to_string(), "poisoned lock".to_string())
}

/// `true` while the exact granting act is still active.
fn grant_is_live(shared: &Shared, generation: u64) -> bool {
    shared
        .session
        .lock()
        .is_ok_and(|s| s.is_live(generation, Instant::now()))
}

fn stale_grant() -> (String, String) {
    (
        "NOT_AUTHORIZED".to_string(),
        "the consent session ended or was replaced".to_string(),
    )
}

fn action_guard(shared: &Shared) -> Result<std::sync::MutexGuard<'_, ()>, (String, String)> {
    match shared.action_lock.try_lock() {
        Ok(guard) => Ok(guard),
        Err(TryLockError::WouldBlock) => Err((
            "BUSY".to_string(),
            "another input action is in progress".to_string(),
        )),
        Err(TryLockError::Poisoned(_)) => Err(internal()),
    }
}

/// Serialized input path. It only targets the exact scope captured before
/// argument validation and scheduling.
///
/// `grant` is revalidated here, after serialization, by exact generation
/// so a stop plus a re-grant (even to the same target) cannot revive this
/// action. Concurrent actions are rejected as busy rather than queued
/// across a possible grant boundary.
fn run_action(
    shared: &Shared,
    grant: &ActiveGrant,
    action: Action,
    target: Option<input::MessageTarget>,
) -> Result<input::Outcome, (String, String)> {
    let _guard = action_guard(shared)?;
    let generation = grant.generation;
    if !grant_is_live(shared, generation) {
        return Err(stale_grant());
    }
    secure_desktop_gate()?;
    // The callback lets perform abort mid-drag / mid-text the instant the
    // exact captured grant is revoked, replaced or expires.
    let authorized = || grant_is_live(shared, generation);
    let cursor_at = cursor_point(&grant.scope, target.as_ref(), &action);
    if let Some((x, y)) = cursor_at {
        crate::cursor::glide_to(x, y);
        if !grant_is_live(shared, generation) {
            return Err(stale_grant());
        }
    }
    let pulse = cursor_pulse(&action);
    if let Action::Drag(_, _, x2, y2) = &action
        && let Some((sx, sy)) = cursor_at
    {
        // Glide the cursor along the drag while the button is held.
        let (dx, dy) = drag_delta(&grant.scope, target.as_ref(), (*x2, *y2), (sx, sy));
        crate::cursor::click();
        crate::cursor::glide_async(dx, dy);
    }
    // A hover on the whole desktop must not take the user's pointer:
    // deliver it in the background to the window under the point.
    let hover = matches!(
        (&grant.scope, &target, &action),
        (GrantScope::Desktop, None, Action::Move(..))
    ) && crate::cursor::preserve_pointer();
    // The hidden agent desktop never receives SendInput: route every
    // action to the background backend there.
    let target = if crate::agentdesk::active() && target.is_none() {
        Some(agent_target(&action)?)
    } else {
        target
    };
    let result = match (&grant.scope, target) {
        (GrantScope::Window(id), _) => input::perform(id, action, &authorized),
        (GrantScope::Desktop, Some(target)) => {
            input::perform_message(&target, &action, &authorized)
        }
        (GrantScope::Desktop, None) if hover => {
            if let Action::Move(x, y) = action {
                input::perform_message(&input::MessageTarget::Point(x, y), &action, &authorized)
            } else {
                Err(String::from("unreachable hover"))
            }
        }
        (GrantScope::Desktop, None) => input::perform_desktop(action, &authorized),
    }
    .map_err(|e| (tool_error_code(&e, "INPUT_FAILED"), e));
    if result.is_ok() {
        pulse();
    }
    result
}

/// `SECURE_DESKTOP` while the Windows secure desktop (UAC consent, lock
/// screen) owns input: no user-mode tool can see or click it, and every
/// desktop read would return a stale frame (issue #32). The agent
/// desktop is exempt: its posted-message backend still works there.
fn secure_desktop_gate() -> Result<(), (String, String)> {
    if !crate::agentdesk::active() && crate::integrity::secure_desktop_active() {
        return Err((
            String::from("SECURE_DESKTOP"),
            String::from(
                "the Windows secure desktop (UAC consent or lock screen) is active: \
it cannot be captured or clicked by any user-mode tool - approve it by hand",
            ),
        ));
    }
    Ok(())
}

/// Tool error code for an action failure; messages starting with
/// [`integrity::ELEVATED_PREFIX`] map to `ELEVATED_TARGET` so an agent
/// can tell UIPI refusals apart from generic failures (issue #33).
fn tool_error_code(message: &str, fallback: &str) -> String {
    if message.starts_with(crate::integrity::ELEVATED_PREFIX) {
        String::from("ELEVATED_TARGET")
    } else {
        String::from(fallback)
    }
}

/// Background target for an action on the agent desktop: the window
/// under the point for pointer actions, the topmost app window for
/// keyboard actions. Runs on the agent desktop's thread.
fn agent_target(action: &Action) -> Result<input::MessageTarget, (String, String)> {
    match action {
        Action::Move(x, y) | Action::Click(x, y, _) | Action::Scroll(x, y, _) => {
            Ok(input::MessageTarget::Point(*x, *y))
        }
        Action::Drag(x1, y1, _, _) => Ok(input::MessageTarget::Point(*x1, *y1)),
        Action::Text(_) | Action::Key(_) => input::windows()
            .into_iter()
            .next()
            .map(|w| input::MessageTarget::Window(w.id))
            .ok_or_else(|| {
                (
                    "INPUT_FAILED".to_string(),
                    "no app window on the agent desktop to type into: launch_app first".to_string(),
                )
            }),
    }
}

/// `{"active": "user"|"agent", "available": [...], "shown": bool}`.
fn desktop_state() -> Value {
    json!({
        "active": if crate::agentdesk::active() { "agent" } else { "user" },
        // The hidden agent desktop is Windows-only for now.
        "available": if cfg!(target_os = "windows") { json!(["user", "agent"]) } else { json!(["user"]) },
        "shown": crate::agentdesk::shown(),
    })
}

/// `launch_app` arguments: `app`, optional string `args` and `reuse`
/// (default true).
fn parse_launch(args: &Value) -> Result<(String, Vec<String>, bool), String> {
    let app = str_arg(args, "app")?.trim().to_string();
    if app.is_empty() {
        return Err(String::from("empty `app`"));
    }
    let list = match args.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or("`args` must be strings")
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(String::from("`args` must be an array of strings")),
    };
    let reuse = match args.get("reuse") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(String::from("`reuse` must be a boolean")),
    };
    Ok((app, list, reuse))
}

/// The `launch_app` reply: one shape for a fresh spawn and for a
/// focused existing window; `reused` tells them apart.
fn launch_json(outcome: crate::agentdesk::LaunchOutcome, agent: bool) -> Value {
    match outcome {
        crate::agentdesk::LaunchOutcome::Reused {
            exe,
            window,
            windows,
            note,
        } => {
            let mut out = json!({
                "reused": true,
                "exe": exe,
                "window": window,
                "windows": windows,
            });
            if let Some(n) = note {
                out["note"] = json!(format!(
                    "the existing window could not take the foreground: {n}"
                ));
            }
            out
        }
        crate::agentdesk::LaunchOutcome::Started {
            pid,
            exe,
            appeared,
            windows,
        } => {
            let mut out = json!({
                "reused": false,
                "pid": pid,
                "exe": exe,
                "windows": windows,
            });
            if !appeared {
                out["note"] = json!(if agent {
                    "no new window appeared on the agent desktop: a single-instance app (a browser that is already running, Office, Explorer) may have opened it on the user's desktop instead; start it with its own profile, e.g. a browser with --user-data-dir"
                } else {
                    "no new window appeared: the app may still be starting, or a single-instance app reused an existing window (check `windows`)"
                });
            }
            out
        }
    }
}

/// Screen point the agent cursor glides to before `action`, if any.
/// Window-relative coordinates are mapped through the window's live
/// client origin; element clicks already carry the element's centre.
fn cursor_point(
    scope: &GrantScope,
    target: Option<&input::MessageTarget>,
    action: &Action,
) -> Option<(i32, i32)> {
    let (x, y) = match action {
        Action::Move(x, y) | Action::Click(x, y, _) | Action::Scroll(x, y, _) => (*x, *y),
        Action::Drag(x1, y1, _, _) => (*x1, *y1),
        Action::Text(_) | Action::Key(_) => return None,
    };
    let window = match (scope, target) {
        (GrantScope::Window(id), _) | (_, Some(input::MessageTarget::Window(id))) => Some(id),
        _ => None,
    };
    match window {
        Some(id) => input::lookup(id)
            .ok()
            .map(|w| (w.x.saturating_add(x), w.y.saturating_add(y))),
        None => Some((x, y)),
    }
}

/// End of a drag in screen space, given its screen-space start.
fn drag_delta(
    scope: &GrantScope,
    target: Option<&input::MessageTarget>,
    end: (i32, i32),
    start_screen: (i32, i32),
) -> (i32, i32) {
    let probe = Action::Move(end.0, end.1);
    cursor_point(scope, target, &probe).unwrap_or(start_screen)
}

/// The feedback played once an action landed.
fn cursor_pulse(action: &Action) -> fn() {
    match action {
        Action::Click(..) => crate::cursor::click,
        Action::Text(_) | Action::Key(_) => crate::cursor::typing,
        Action::Move(..) | Action::Drag(..) | Action::Scroll(..) => || {},
    }
}

/// `set_cursor` arguments -> request. Unknown colours/styles are
/// refused with the accepted values.
fn parse_cursor_request(args: &Value) -> Result<crate::cursor::Request, String> {
    let mut req = crate::cursor::Request::default();
    if let Some(v) = args.get("name") {
        let raw = v.as_str().ok_or("`name` must be a string")?;
        req.name = Some(crate::cursor::clean_name(raw).ok_or("`name` is empty")?);
    }
    if let Some(v) = args.get("color") {
        let raw = v.as_str().ok_or("`color` must be a string")?;
        req.color = Some(crate::cursor::parse_color(raw).ok_or_else(|| {
            let names: Vec<_> = crate::cursor::PALETTE.iter().map(|(n, _)| *n).collect();
            format!(
                "unknown color `{raw}`: use one of {} or #rrggbb",
                names.join(", ")
            )
        })?);
    }
    if let Some(v) = args.get("style") {
        let raw = v.as_str().ok_or("`style` must be a string")?;
        req.style = Some(
            crate::cursor::Style::parse(raw)
                .ok_or_else(|| format!("unknown style `{raw}`: use arrow, pointer or dot"))?,
        );
    }
    Ok(req)
}

/// Serialized desktop clipboard / screenshot path. The exact grant is
/// checked before the call; sensitive results are dropped if the grant
/// ended while the backend was reading the screen or clipboard.
fn run_desktop_data<T, F>(
    shared: &Shared,
    grant: &ActiveGrant,
    sensitive: bool,
    f: F,
) -> Result<T, (String, String)>
where
    F: FnOnce(&dyn Fn() -> bool) -> Result<T, String>,
{
    let _guard = action_guard(shared)?;
    let generation = grant.generation;
    if !grant.scope.is_desktop() || !grant_is_live(shared, generation) {
        return Err(stale_grant());
    }
    secure_desktop_gate()?;
    let authorized = || grant_is_live(shared, generation);
    let result = f(&authorized).map_err(|e| (tool_error_code(&e, "DESKTOP_FAILED"), e))?;
    if sensitive && !grant_is_live(shared, generation) {
        return Err(stale_grant());
    }
    Ok(result)
}

/// Tool-level error the agent can read (`isError` set).
fn error_result(code: &str, message: &str) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!("{code}: {message}"))])
}

/// Successful structured result; the same JSON is repeated as text for
/// clients that only show content.
fn json_result(v: &Value) -> CallToolResult {
    let mut r = CallToolResult::success(vec![ContentBlock::text(v.to_string())]);
    r.structured_content = Some(v.clone());
    r
}

/// int argument, or a readable error.
fn int(args: &Value, name: &str) -> Result<i32, String> {
    args.get(name)
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .ok_or_else(|| format!("missing or invalid integer `{name}`"))
}

fn str_arg<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    args.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing or invalid string `{name}`"))
}

/// Validate arguments into an [`Action`] plus its optional background
/// [`MessageTarget`] for the already-captured grant scope. Returns a
/// readable message on any rejection; the error reaches the model as
/// `INVALID_ARGUMENT`. The scope is fixed before validation, so a later
/// grant cannot widen this request.
fn parse_action(
    name: &str,
    args: &Value,
    scope: &GrantScope,
) -> Result<(Action, Option<input::MessageTarget>), String> {
    let desktop = scope.is_desktop();
    let target = parse_target(name, args, desktop)?;
    let background = target.is_some();
    let action = match name {
        "move_mouse" => Ok(Action::Move(int(args, "x")?, int(args, "y")?)),
        "click" => {
            let button = args.get("button").and_then(Value::as_str).unwrap_or("left");
            let allowed: &[&str] = if desktop || background {
                &DESKTOP_BUTTONS
            } else {
                &BUTTONS
            };
            if !allowed.contains(&button) {
                return Err(format!(
                    "invalid button `{button}`; expected {}",
                    allowed.join(", ")
                ));
            }
            if let Some(el) = args.get("element") {
                // #N or a name substring of a fresh `elements` snapshot
                // on the same scope.
                if !desktop {
                    return Err(String::from("`element` needs an active desktop grant"));
                }
                let k = input::elements::key(
                    args.get("window").and_then(Value::as_str),
                    args.get("x").and_then(Value::as_i64),
                    args.get("y").and_then(Value::as_i64),
                );
                let sel = match el {
                    Value::String(s) => {
                        let s = s.trim();
                        match s.parse::<u64>() {
                            Ok(n) => input::elements::Selector::Index(n),
                            Err(_) => input::elements::Selector::Name(s),
                        }
                    }
                    v => match v.as_u64() {
                        Some(n) => input::elements::Selector::Index(n),
                        None => {
                            return Err(String::from(
                                "`element` must be a #N index or an element name",
                            ));
                        }
                    },
                };
                let (t, x, y) = input::elements::resolve_item(&k, sel)?;
                return Ok((Action::Click(x, y, button.to_string()), Some(t)));
            }
            Ok(Action::Click(
                int(args, "x")?,
                int(args, "y")?,
                button.to_string(),
            ))
        }
        "drag" => Ok(Action::Drag(
            int(args, "x1")?,
            int(args, "y1")?,
            int(args, "x2")?,
            int(args, "y2")?,
        )),
        "scroll" => Ok(Action::Scroll(
            int(args, "x")?,
            int(args, "y")?,
            int(args, "steps")?,
        )),
        "type_text" => {
            let text = str_arg(args, "text")?;
            if text.is_empty() {
                Err("empty `text`".to_string())
            } else {
                Ok(Action::Text(text.to_string()))
            }
        }
        "press_key" => {
            let key = str_arg(args, "key")?;
            if desktop || background {
                input::validate_desktop_key(key)?;
            } else if !KEYS.contains(&key) {
                return Err(format!(
                    "invalid key `{key}`; expected one of {}",
                    KEYS.join(", ")
                ));
            }
            Ok(Action::Key(key.to_string()))
        }
        _ => Err(format!("unknown action {name}")),
    };
    action.map(|a| (a, target))
}

/// Parse the optional `window`/`background` targeting arguments into a
/// [`MessageTarget`] for the background (postmsg/UIA) backends.
///
/// * `window` takes an id from the `windows` tool; pointer coordinates
///   then mean client-area pixels of that window.
/// * `background` alone resolves whatever window sits under the
///   action's own (x, y) point - and therefore only exists on the
///   pointer actions.
fn parse_target(
    name: &str,
    args: &Value,
    desktop_scope: bool,
) -> Result<Option<input::MessageTarget>, String> {
    let window = args.get("window").and_then(Value::as_str);
    let background = args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if window.is_none() && !background {
        return Ok(None);
    }
    if !desktop_scope {
        return Err(String::from(
            "`window`/`background` need an active desktop grant",
        ));
    }
    if let Some(id) = window {
        if id.is_empty() {
            return Err(String::from("empty `window` id"));
        }
        return Ok(Some(input::MessageTarget::Window(id.to_string())));
    }
    match name {
        "move_mouse" | "click" | "scroll" => Ok(Some(input::MessageTarget::Point(
            int(args, "x")?,
            int(args, "y")?,
        ))),
        "drag" => Ok(Some(input::MessageTarget::Point(
            int(args, "x1")?,
            int(args, "y1")?,
        ))),
        _ => Err(format!("`background` on {name} needs a `window` id")),
    }
}

/// The `elements` scope: `window` id, `x`+`y` screen point, or the
/// whole desktop when neither is given; plus the snapshot key `click`
/// must send back to reuse its indexes.
fn elements_scope(args: &Value) -> Result<(input::elements::ElementRoot, String), String> {
    let window = args.get("window").and_then(Value::as_str);
    let x = args.get("x").and_then(Value::as_i64);
    let y = args.get("y").and_then(Value::as_i64);
    let root = if let Some(id) = window {
        if id.is_empty() {
            return Err(String::from("empty `window` id"));
        }
        input::elements::ElementRoot::Window(id.to_string())
    } else if x.is_some() || y.is_some() {
        match (x, y) {
            (Some(x), Some(y)) => input::elements::ElementRoot::Point(
                i32::try_from(x).map_err(|_| String::from("`x` out of range"))?,
                i32::try_from(y).map_err(|_| String::from("`y` out of range"))?,
            ),
            _ => return Err(String::from("`x` and `y` go together")),
        }
    } else {
        input::elements::ElementRoot::Screen
    };
    Ok((root, input::elements::key(window, x, y)))
}

/// Decode `paths` for `clipboard_files`. Entries must be non-empty
/// absolute local paths; the backend performs the final OS validation.
fn paths_arg(args: &Value) -> Result<Vec<String>, String> {
    let paths = args
        .get("paths")
        .and_then(Value::as_array)
        .ok_or_else(|| String::from("missing or invalid `paths` array"))?;
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let path = path
            .as_str()
            .ok_or_else(|| String::from("`paths` entries must be strings"))?;
        if path.is_empty() || !std::path::Path::new(path).is_absolute() {
            return Err(String::from("`paths` entries must be absolute local paths"));
        }
        out.push(path.to_string());
    }
    if out.is_empty() {
        return Err(String::from("`paths` must contain at least one path"));
    }
    Ok(out)
}

#[allow(clippy::needless_pass_by_value)] // called with json! literals
fn obj(props: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

fn point_props() -> Value {
    json!({
        "x": {"type": "integer", "description": "X in absolute virtual-screen pixels (client-relative when `window` is set)."},
        "y": {"type": "integer", "description": "Y in absolute virtual-screen pixels (client-relative when `window` is set)."},
    })
}

/// `window`/`background` targeting arguments for pointer actions.
fn target_props() -> Value {
    json!({
        "window": {"type": "string", "description": "Window id from `windows` (a raw handle in hex like 0xF01E4 also works, e.g. from PixTray's list_windows): act on that window in the background - no cursor move, no focus change; x,y become client-relative pixels."},
        "background": {"type": "boolean", "default": false, "description": "Act on the window under (x,y) in the background - no cursor move, no focus change."},
    })
}

/// `window` targeting for keyboard actions (no point to resolve).
fn window_prop() -> Value {
    json!({
        "window": {"type": "string", "description": "Window id from `windows` (a raw handle in hex like 0xF01E4 also works): post the input to that window's focused control in the background - no focus change."},
    })
}

/// Merge two schema property objects.
fn merge_props(a: Value, b: Value) -> Value {
    match (a, b) {
        (Value::Object(mut a), Value::Object(b)) => {
            a.extend(b);
            Value::Object(a)
        }
        (a, _) => a,
    }
}

/// `{"ok": true, "backend": ...}` shared by every action result.
fn action_out() -> Value {
    obj(
        json!({
            "ok": {"type": "boolean"},
            "backend": {"type": "string", "enum": ["input", "message", "uia"],
                "description": "input = synthesized OS events; message/uia = background delivery into the target window."},
            "window": {"type": "string",
                "description": "Title of the window the action was delivered to - check it against the window you meant; coordinate clicks land on whatever window is topmost at the point."},
            "element": {"type": "string",
                "description": "`type \"name\"` of the element an `element` click activated, or of the control under a coordinate click - check it to catch a stale coordinate landing on the wrong control."},
            "modifier_delivery": {"type": "string", "enum": ["posted"],
                "description": "present when a modifier chord was posted as messages: apps that poll real key state (Chromium, Electron, games) may not have seen it - verify the effect."},
        }),
        &["ok"],
    )
}

fn desktop_schema() -> Value {
    let rect = json!({
        "type": "object",
        "properties": {
            "x": {"type": "integer"},
            "y": {"type": "integer"},
            "width": {"type": "integer"},
            "height": {"type": "integer"},
        },
        "required": ["x", "y", "width", "height"],
    });
    json!({
        "type": "object",
        "properties": {
            "x": {"type": "integer"},
            "y": {"type": "integer"},
            "width": {"type": "integer"},
            "height": {"type": "integer"},
            "monitors": {"type": "array", "items": rect},
        },
        "required": ["x", "y", "width", "height", "monitors"],
    })
}

fn workspace_schema() -> Value {
    obj(
        json!({
            "active": {"type": "string", "enum": ["user", "agent"]},
            "available": {"type": "array", "items": {"type": "string"}},
            "shown": {"type": "boolean"},
        }),
        &["active", "available", "shown"],
    )
}

fn cursor_schema() -> Value {
    obj(
        json!({
            "name": {"type": "string"},
            "color": {"type": "string"},
            "style": {"type": "string", "enum": ["arrow", "pointer", "dot"]},
            "show_name": {"type": "boolean"},
        }),
        &["name", "color", "style", "show_name"],
    )
}

/// One catalogue entry.
struct Def {
    name: &'static str,
    title: &'static str,
    desc: &'static str,
    input: Value,
    output: Option<Value>,
    read_only: bool,
    destructive: bool,
    open_world: bool,
}

#[allow(clippy::too_many_lines)] // declarative catalogue, not logic
fn catalogue() -> Vec<Def> {
    let status_out = json!({
        "type": "object",
        "properties": {
            "state": {"type": "string", "enum": ["disabled", "active"]},
            "scope": {"type": ["string", "null"], "enum": ["desktop", null]},
            "desktop": {"anyOf": [desktop_schema(), {"type": "null"}]},
            "remaining_seconds": {"type": ["integer", "null"]},
            "cursor": cursor_schema(),
            "workspace": workspace_schema(),
            "secure_desktop": {"type": "boolean", "description": "true while the UAC/lock secure desktop owns input: reads are stale and actions answer SECURE_DESKTOP."},
        },
        "required": ["state", "scope"],
    });
    vec![
        Def {
            name: "status",
            title: "Consent status",
            desc: "Check the session, scope and geometry before acting. A null remaining_seconds means until the user stops it. Only the user can grant access in PixPilot (or auto-arm it via `bypass_all` in config.json). secure_desktop:true means a UAC consent or the lock screen owns input: reads are stale and every action answers SECURE_DESKTOP.",
            input: obj(json!({}), &[]),
            output: Some(status_out.clone()),
            read_only: true,
            destructive: false,
            open_world: false,
        },
        Def {
            name: "set_cursor",
            title: "Name and style your cursor",
            desc: "The user watches your own on-screen cursor (never their pointer) glide to each action, with a name tag. Call this once at the start with your agent name so the user knows which agent is working; optionally pick `color` and `style`. The user's own pinned preferences win. Needs no consent.",
            input: obj(
                json!({
                    "name": {"type": "string", "maxLength": 24, "description": "Name tag shown next to your cursor, e.g. your product or task name."},
                    "color": {"type": "string", "description": "pink, blue, violet, green, orange, teal, red, yellow or #rrggbb."},
                    "style": {"type": "string", "enum": ["arrow", "pointer", "dot"]},
                }),
                &[],
            ),
            output: Some(cursor_schema()),
            read_only: false,
            destructive: false,
            open_world: false,
        },
        Def {
            name: "use_desktop",
            title: "Choose the desktop",
            desc: "Pick where you work. \"user\" (default) is the user's own desktop. \"agent\" is a hidden desktop in the same session where you work out of the user's way: the user watches it in a live viewer window and their pointer, keyboard and apps stay theirs. launch_app starts apps on whichever desktop is active; on the agent desktop every action is delivered in the background (UIA, posted messages), screenshot captures the agent desktop, and apps that need real mouse or keyboard input (games) do not work there. Stay on the user's desktop unless the user asked for the agent desktop or the task benefits from it. Requires active consent.",
            input: obj(
                json!({"desktop": {"type": "string", "enum": ["user", "agent"]}}),
                &["desktop"],
            ),
            output: Some(workspace_schema()),
            read_only: false,
            destructive: false,
            open_world: false,
        },
        Def {
            name: "launch_app",
            title: "Launch or focus an app",
            desc: "Start an app on the active desktop - the user's own desktop by default, the agent desktop after use_desktop agent - and return its windows. `app` is a full path or a name like notepad, msedge or code; `args` are passed as separate arguments. `reuse` defaults to true: when the resolved app already has a window on that desktop it is focused and returned instead of a new process being spawned; pass reuse:false to force a fresh process. The reuse scan sees every top-level window, so an app minimized to tray or running elevated is also found and raised - the result's `note` then says input to it answers ELEVATED_TARGET. When the user refers to an app or screen they already have open, prefer listing it with `windows` and letting this reuse focus it over starting a second instance. If the exe itself needs elevation and no running window exists, the call fails explicitly. On the agent desktop a single-instance app already open on the user's desktop (a running browser, Office, Explorer) may still open there: give browsers their own profile, e.g. args [\"--user-data-dir=C:\\\\Temp\\\\agent-profile\"]. Requires active consent.",
            input: obj(
                json!({
                    "app": {"type": "string"},
                    "args": {"type": "array", "items": {"type": "string"}},
                    "reuse": {"type": "boolean", "default": true, "description": "Reuse an already-open window of the same executable on the active desktop (focus it, no new process). Set false to force a fresh process."},
                }),
                &["app"],
            ),
            output: None,
            read_only: false,
            destructive: true,
            open_world: true,
        },
        Def {
            name: "stop",
            title: "Stop session",
            desc: "End the authorized input session immediately.",
            input: obj(json!({}), &[]),
            output: Some(status_out),
            read_only: false,
            destructive: false,
            open_world: false,
        },
        Def {
            name: "windows",
            title: "List windows",
            desc: "List eligible top-level windows for background targeting: `id` (pass it as `window` on the action tools; a raw window handle in hex like 0xF01E4 - e.g. a PixTray list_windows id - is also accepted), title, owning app, client-area origin (x,y) and size in virtual-screen pixels, and whether the window is foreground. Elevated (admin) windows are absent: their processes cannot be opened and input to them would be dropped - clicking their coordinates answers ELEVATED_TARGET. When the user refers to an app or screen they already have open, find its window here and act on it instead of launching a new copy (launch_app's reuse focuses it). Requires active consent.",
            input: obj(json!({}), &[]),
            output: Some(json!({
                "type": "object",
                "properties": {"windows": {"type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"}, "title": {"type": "string"},
                        "app": {"type": "string"},
                        "x": {"type": "integer"}, "y": {"type": "integer"},
                        "width": {"type": "integer"}, "height": {"type": "integer"},
                        "focused": {"type": "boolean"},
                    },
                    "required": ["id", "title", "app", "x", "y", "width", "height", "focused"],
                }}},
                "required": ["windows"],
            })),
            read_only: true,
            destructive: false,
            open_world: false,
        },
        Def {
            name: "elements",
            title: "List UI elements",
            desc: "Dump the UI Automation tree as numbered text lines - `#N Type \"name\" [x,y wxh] [patterns] = \"value\"` - for agents that cannot use `screenshot`. With no argument it dumps the whole desktop, with `window` (id from `windows`, or a raw handle in hex like 0xF01E4) one window's tree, with `x`+`y` the window under that screen point. Click a listed element with `click` + `element` = #N (or a name substring matching exactly one element) plus the same scope arguments; indexes expire after 30s. Requires active consent. Limits: Chromium needs accessibility enabled; owner-drawn and game content is invisible to UIA; some actionable unnamed controls may still not appear.",
            input: obj(
                json!({
                    "window": {"type": "string", "description": "Window id from `windows` (or a raw handle in hex like 0xF01E4): dump that window's element tree."},
                    "x": {"type": "integer", "description": "Screen X; with `y`, dump the tree of the window under that point."},
                    "y": {"type": "integer", "description": "Screen Y; see `x`."},
                }),
                &[],
            ),
            output: None,
            read_only: true,
            destructive: false,
            open_world: false,
        },
        Def {
            name: "move_mouse",
            title: "Move mouse",
            desc: "Move the pointer to absolute virtual-screen coordinates (see status for the desktop bounds). With `window`/`background` it posts a hover message instead - the real cursor never moves.",
            input: obj(merge_props(point_props(), target_props()), &["x", "y"]),
            output: Some(action_out()),
            read_only: false,
            destructive: true,
            open_world: true,
        },
        Def {
            name: "click",
            title: "Click",
            desc: "Click at absolute virtual-screen coordinates - or at `element` from a fresh `elements` snapshot: #N or a name substring like \"Send\" (pass the same `window` or `x`+`y` scope the dump used). Prefer `element`/`window` targeting for web and dynamic layouts: an absolute point lands on whatever window is topmost there and goes stale the instant the app reflows, while an element click activates that exact control even after it moved; `window`/`element`/`background` deliver in the background without moving the cursor or taking focus. `button`: left (default), right, double or middle. The result reports the title of the window that received the click. Windows walls are explicit: an elevated (admin) target answers ELEVATED_TARGET, and while a UAC prompt or lock screen holds the secure desktop the call answers SECURE_DESKTOP - neither can be reached by user-mode input.",
            input: json!({
                "type": "object",
                "properties": merge_props(
                    merge_props(
                        point_props(),
                        json!({
                            "button": {"type": "string", "enum": DESKTOP_BUTTONS, "default": "left"},
                            "element": {"description": "Click an element of a fresh `elements` snapshot instead of x,y: its #N index, or a case-insensitive substring of its name when exactly one element matches. Pass the same scope arguments (`window` or `x`+`y`) the dump used. Indexes expire after 30s.", "anyOf": [{"type": "integer", "minimum": 1}, {"type": "string"}]},
                        }),
                    ),
                    target_props(),
                ),
                "anyOf": [{"required": ["x", "y"]}, {"required": ["element"]}],
                "additionalProperties": false,
            }),
            output: Some(action_out()),
            read_only: false,
            destructive: true,
            open_world: true,
        },
        Def {
            name: "drag",
            title: "Drag",
            desc: "Drag with the left button held, from (x1,y1) to (x2,y2), in absolute virtual-screen pixels. With `window`/`background` (resolved at the start point) the drag is posted in the background.",
            input: obj(
                merge_props(
                    json!({
                        "x1": {"type": "integer"}, "y1": {"type": "integer"},
                        "x2": {"type": "integer"}, "y2": {"type": "integer"},
                    }),
                    target_props(),
                ),
                &["x1", "y1", "x2", "y2"],
            ),
            output: Some(action_out()),
            read_only: false,
            destructive: true,
            open_world: true,
        },
        Def {
            name: "scroll",
            title: "Scroll",
            desc: "Scroll at absolute virtual-screen coordinates; `steps` is wheel steps \
                   (negative scrolls down).",
            input: obj(
                merge_props(
                    point_props(),
                    json!({
                        "steps": {"type": "integer", "description": "Wheel steps (negative = down)."},
                        "window": {"type": "string", "description": "Window id from `windows` (a raw handle in hex like 0xF01E4 also works): act on that window in the background; x,y become client-relative pixels."},
                        "background": {"type": "boolean", "default": false, "description": "Act on the window under (x,y) in the background - no cursor move, no focus change."},
                    }),
                ),
                &["x", "y", "steps"],
            ),
            output: Some(action_out()),
            read_only: false,
            destructive: true,
            open_world: true,
        },
        Def {
            name: "type_text",
            title: "Type text",
            desc: "Type Unicode text wherever the keyboard focus currently is; inserts at the caret like a keyboard and never clears existing text. Without `window` the text goes to the app holding focus - which may not be the window in your screenshot, so prefer `window` when windows overlap; with `window` the text is posted to that window's focused control in the background. A focus or target held by an elevated (admin) app answers ELEVATED_TARGET; a UAC prompt or lock screen answers SECURE_DESKTOP.",
            input: obj(
                merge_props(
                    json!({"text": {"type": "string", "description": "Text to type."}}),
                    window_prop(),
                ),
                &["text"],
            ),
            output: Some(action_out()),
            read_only: false,
            destructive: true,
            open_world: true,
        },
        Def {
            name: "press_key",
            title: "Press key",
            desc: "Press a key or a modifier chord. Accepts enter, tab, escape, backspace, delete, arrows, home, end, space, letters, digits, function keys and chords like ctrl+a, ctrl+shift+s, alt+tab, win+e. With `window` the key messages are posted to that window's focused control in the background: apps that poll real key state (Chromium, Electron, games) usually ignore posted modifier chords - the result then reports modifier_delivery:\"posted\", and for a reliable chord prefer delivery without `window` while that window holds the focus. A focus or target held by an elevated (admin) app answers ELEVATED_TARGET; a UAC prompt or lock screen answers SECURE_DESKTOP.",
            input: obj(
                merge_props(
                    json!({"key": {"type": "string", "description": "Key name or chord, e.g. `f5`, `a`, `ctrl+a`, `ctrl+shift+s`."}}),
                    window_prop(),
                ),
                &["key"],
            ),
            output: Some(action_out()),
            read_only: false,
            destructive: true,
            open_world: true,
        },
        Def {
            name: "clipboard_read",
            title: "Read clipboard",
            desc: "Read clipboard text. Requires active consent.",
            input: obj(json!({}), &[]),
            output: Some(obj(
                json!({"text": {"type": "string", "description": "Clipboard text."}}),
                &["text"],
            )),
            read_only: true,
            destructive: false,
            open_world: false,
        },
        Def {
            name: "clipboard_write",
            title: "Write clipboard",
            desc: "Replace the clipboard with text. Requires active consent.",
            input: obj(
                json!({"text": {"type": "string", "description": "Text to place on the clipboard."}}),
                &["text"],
            ),
            output: Some(obj(json!({"ok": {"type": "boolean"}}), &["ok"])),
            read_only: false,
            destructive: true,
            open_world: false,
        },
        Def {
            name: "clipboard_files",
            title: "Copy files to clipboard",
            desc: "Put absolute local file paths on the clipboard as a file drop. Requires active consent; use press_key ctrl+v to paste.",
            input: obj(
                json!({"paths": {"type": "array", "minItems": 1, "items": {"type": "string"}}}),
                &["paths"],
            ),
            output: Some(obj(
                json!({"ok": {"type": "boolean"}, "count": {"type": "integer"}}),
                &["ok", "count"],
            )),
            read_only: false,
            destructive: true,
            open_world: false,
        },
        Def {
            name: "screenshot",
            title: "Screenshot desktop",
            desc: "Capture all monitors as one PNG image. Requires active consent. While a UAC prompt or the lock screen owns the secure desktop the call answers SECURE_DESKTOP instead of returning a stale frame.",
            input: obj(json!({}), &[]),
            output: None,
            read_only: true,
            destructive: false,
            open_world: false,
        },
        Def {
            name: "report_bug",
            title: "Prepare a PixPilot bug report",
            desc: "When PixPilot itself misbehaves (a tool errors, hangs or returns something wrong), prepare a GitHub issue for its maintainers. Give your agent name and model so the maintainers know which agent found it. Returns a title and an English Markdown body with your description, your agent and model, PixPilot and system versions. PixPilot sends nothing: show the report to the user and, with their OK, file it with the returned gh command (body on stdin) or let them open the returned URL. Reports must be in English.",
            input: obj(
                json!({
                    "title": {"type": "string", "maxLength": 120, "description": "Short English summary, e.g. \"move_mouse lands on the wrong monitor\""},
                    "what_happened": {"type": "string", "maxLength": 4000, "description": "English: what you were doing, what PixPilot did, what you expected"},
                    "tool": {"type": "string", "description": "The PixPilot tool that failed, if any"},
                    "error": {"type": "string", "maxLength": 2000, "description": "Error code and message you got"},
                    "agent": {"type": "string", "maxLength": 64, "description": "Your product name, e.g. \"Claude Code\", \"Devin\", \"Cursor\", \"Codex\""},
                    "model": {"type": "string", "maxLength": 64, "description": "The exact model id you run on"}
                }),
                &["title", "what_happened", "agent", "model"],
            ),
            output: Some(json!({"type": "object", "properties": {
                    "repo": {"type": "string"},
                    "title": {"type": "string"},
                    "body": {"type": "string"},
                    "labels": {"type": "array", "items": {"type": "string"}},
                    "gh_command": {"type": "string"},
                    "new_issue_url": {"type": "string"}
                }, "required": ["repo", "title", "body", "gh_command", "new_issue_url"]})),
            read_only: true,
            destructive: false,
            open_world: false,
        },
    ]
}

/// rmcp tool list built from the catalogue.
fn tool_list() -> Vec<Tool> {
    catalogue()
        .into_iter()
        .map(|d| {
            let input: JsonObject = match d.input {
                Value::Object(m) => m,
                _ => JsonObject::new(),
            };
            let mut tool = Tool::new(d.name, d.desc, Arc::new(input))
                .with_title(d.title)
                .with_annotations(
                    ToolAnnotations::with_title(d.title)
                        .read_only(d.read_only)
                        .destructive(d.destructive)
                        .open_world(d.open_world),
                );
            if let Some(Value::Object(o)) = d.output {
                tool = tool.with_raw_output_schema(Arc::new(o));
            }
            tool
        })
        .collect()
}

impl ServerHandler for PilotServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("PixPilot", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> {
        std::future::ready(Ok(ListToolsResult::with_all_items(tool_list())))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let args = Value::Object(request.arguments.unwrap_or_default());
        if let Some(info) = context.peer.peer_info() {
            crate::cursor::adopt_client(&info.client_info.name);
        }
        let result = match request.name.as_ref() {
            "status" => self.status(),
            "set_cursor" => Self::set_cursor(&args),
            "use_desktop" => self.use_desktop(&args),
            "launch_app" => self.launch_app(&args).await,
            "stop" => self.stop(),
            "windows" => self.windows().await,
            "elements" => self.elements(&args).await,
            "move_mouse" | "click" | "drag" | "scroll" | "type_text" | "press_key" => {
                match self.current_grant() {
                    Some(grant) => match parse_action(&request.name, &args, &grant.scope) {
                        Ok((action, target)) => self.perform(grant, action, target).await,
                        Err(e) => error_result("INVALID_ARGUMENT", &e),
                    },
                    None => error_result("NOT_AUTHORIZED", "no active consent session"),
                }
            }
            "clipboard_read" => self.clipboard_read().await,
            "clipboard_write" => match str_arg(&args, "text") {
                Ok(text) => self.clipboard_write(text.to_string()).await,
                Err(e) => error_result("INVALID_ARGUMENT", &e),
            },
            "clipboard_files" => match paths_arg(&args) {
                Ok(paths) => self.clipboard_files(paths).await,
                Err(e) => error_result("INVALID_ARGUMENT", &e),
            },
            "screenshot" => self.screenshot().await,
            "report_bug" => {
                let (name, version) = context.peer.peer_info().map_or_else(
                    || (String::from("mcp-client"), String::new()),
                    |i| (i.client_info.name.clone(), i.client_info.version.clone()),
                );
                match crate::report::build(&name, &version, &args) {
                    Ok(v) => json_result(&v),
                    Err((code, msg)) => error_result(&code, &msg),
                }
            }
            // Unknown tool: a protocol error, as the MCP spec says.
            other => {
                return Err(McpError::invalid_params(
                    format!("unknown tool {other}"),
                    None,
                ));
            }
        };
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_covers_the_contract() {
        let names: Vec<_> = tool_list()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        for n in [
            "status",
            "stop",
            "windows",
            "elements",
            "move_mouse",
            "click",
            "drag",
            "scroll",
            "type_text",
            "press_key",
            "clipboard_read",
            "clipboard_write",
            "clipboard_files",
            "screenshot",
            "report_bug",
            "set_cursor",
            "use_desktop",
            "launch_app",
        ] {
            assert!(names.contains(&n.to_string()), "missing tool {n}");
        }
    }

    #[test]
    fn launch_arguments_are_validated() {
        let (app, args, reuse) =
            parse_launch(&json!({"app": " notepad ", "args": ["a b", "c"]})).expect("valid");
        assert_eq!(app, "notepad");
        assert_eq!(args, vec!["a b".to_string(), "c".to_string()]);
        assert!(reuse);
        let (_, _, reuse) = parse_launch(&json!({"app": "x", "reuse": false})).expect("valid");
        assert!(!reuse);
        let (_, _, reuse) = parse_launch(&json!({"app": "x", "reuse": true})).expect("valid");
        assert!(reuse);
        assert!(parse_launch(&json!({"app": ""})).is_err());
        assert!(parse_launch(&json!({"app": "x", "args": "nope"})).is_err());
        assert!(parse_launch(&json!({"app": "x", "args": [1]})).is_err());
        assert!(parse_launch(&json!({"app": "x", "reuse": "yes"})).is_err());
        assert!(parse_launch(&json!({})).is_err());
    }

    #[test]
    fn cursor_requests_are_validated() {
        let ok = parse_cursor_request(&json!({"name": " Scout ", "color": "teal", "style": "dot"}))
            .expect("valid");
        assert_eq!(ok.name.as_deref(), Some("Scout"));
        assert_eq!(ok.style, Some(crate::cursor::Style::Dot));
        assert!(parse_cursor_request(&json!({})).is_ok_and(|r| r.name.is_none()));
        assert!(parse_cursor_request(&json!({"color": "mauve"})).is_err());
        assert!(parse_cursor_request(&json!({"style": "blob"})).is_err());
        assert!(parse_cursor_request(&json!({"name": "  "})).is_err());
        assert!(parse_cursor_request(&json!({"name": 3})).is_err());
    }

    #[test]
    fn keyboard_actions_never_move_the_cursor() {
        let scope = GrantScope::Desktop;
        assert_eq!(cursor_point(&scope, None, &Action::Text("hi".into())), None);
        assert_eq!(
            cursor_point(&scope, None, &Action::Key("enter".into())),
            None
        );
        assert_eq!(
            cursor_point(&scope, None, &Action::Click(-40, 900, "left".into())),
            Some((-40, 900))
        );
        assert_eq!(
            cursor_point(
                &scope,
                Some(&input::MessageTarget::Point(5, 6)),
                &Action::Drag(5, 6, 9, 9)
            ),
            Some((5, 6))
        );
    }

    #[test]
    fn parse_validates_window_keys_and_buttons_strictly() {
        let scope = GrantScope::window("0x1");
        assert!(parse_action("press_key", &json!({"key": "enter"}), &scope).is_ok());
        assert!(parse_action("press_key", &json!({"key": "f1"}), &scope).is_err());
        assert!(parse_action("press_key", &json!({"key": "ctrl+s"}), &scope).is_err());
        assert!(parse_action("click", &json!({"x": 1, "y": 2}), &scope).is_ok());
        assert!(
            parse_action(
                "click",
                &json!({"x": 1, "y": 2, "button": "middle"}),
                &scope
            )
            .is_err()
        );
        assert!(parse_action("type_text", &json!({"text": ""}), &scope).is_err());
        assert!(parse_action("move_mouse", &json!({"x": "1", "y": 2}), &scope).is_err());
    }

    #[test]
    fn parse_desktop_allows_middle_click_and_multiline_text() {
        let scope = GrantScope::Desktop;
        assert!(
            parse_action(
                "click",
                &json!({"x": 1, "y": 2, "button": "middle"}),
                &scope
            )
            .is_ok()
        );
        assert!(parse_action("type_text", &json!({"text": "one\ntwo"}), &scope).is_ok());
    }

    #[test]
    fn parse_background_targets() {
        let scope = GrantScope::Desktop;
        // `window` gives a window target on every action tool.
        for (name, args) in [
            ("click", json!({"x": 1, "y": 2, "window": "a.b.c.00000001"})),
            (
                "type_text",
                json!({"text": "hi", "window": "a.b.c.00000001"}),
            ),
            (
                "press_key",
                json!({"key": "ctrl+s", "window": "a.b.c.00000001"}),
            ),
        ] {
            let (_a, target) =
                parse_action(name, &args, &scope).expect("{name} must accept `window`");
            assert!(
                matches!(target, Some(input::MessageTarget::Window(_))),
                "{name} must produce a window target"
            );
        }
        // `background` resolves the window under the action point.
        let (_a, target) = parse_action(
            "click",
            &json!({"x": 10, "y": 20, "background": true}),
            &scope,
        )
        .expect("click must accept `background`");
        assert!(matches!(target, Some(input::MessageTarget::Point(10, 20))));
        // Keyboard actions have no point; `background` alone is invalid.
        assert!(
            parse_action(
                "type_text",
                &json!({"text": "hi", "background": true}),
                &scope
            )
            .is_err()
        );
        // Chords stay allowed in background mode (message backend), but
        // `background` alone cannot aim a keyboard action.
        assert!(
            parse_action(
                "press_key",
                &json!({"key": "ctrl+shift+s", "background": true}),
                &scope
            )
            .is_err()
        );
        // `window`/`background` need a desktop grant.
        let wscope = GrantScope::window("0x1");
        assert!(
            parse_action(
                "click",
                &json!({"x": 1, "y": 2, "window": "a.b.c.00000001"}),
                &wscope
            )
            .is_err()
        );
    }

    #[test]
    fn elements_scope_parses_window_point_and_screen() {
        let (root, key) = elements_scope(&json!({"window": "a.b.c.00000001"})).unwrap();
        assert!(
            matches!(root, input::elements::ElementRoot::Window(ref id) if id == "a.b.c.00000001")
        );
        assert_eq!(key, "a.b.c.00000001");
        let (root, key) = elements_scope(&json!({"x": 5, "y": -7})).unwrap();
        assert!(matches!(root, input::elements::ElementRoot::Point(5, -7)));
        assert_eq!(key, "point:5,-7");
        let (root, key) = elements_scope(&json!({})).unwrap();
        assert!(matches!(root, input::elements::ElementRoot::Screen));
        assert_eq!(key, "screen");
        assert!(elements_scope(&json!({"x": 5})).is_err());
        assert!(elements_scope(&json!({"window": ""})).is_err());
    }

    #[test]
    fn click_element_needs_desktop_and_fresh_snapshot() {
        let wscope = GrantScope::window("0x1");
        assert!(parse_action("click", &json!({"element": 1}), &wscope).is_err());
        let scope = GrantScope::Desktop;
        // No snapshot yet: a clean error, not a panic.
        assert!(
            parse_action(
                "click",
                &json!({"element": 1, "window": "a.b.c.00000001"}),
                &scope
            )
            .is_err()
        );
        // A numeric string is an index; a name is looked up in the
        // snapshot. Both need a fresh dump, so both error here. A
        // non-string, non-integer `element` is rejected outright.
        assert!(parse_action("click", &json!({"element": "3"}), &scope).is_err());
        assert!(
            parse_action("click", &json!({"element": "Subject"}), &scope).is_err(),
            "no snapshot means a clean error, not a panic"
        );
        assert!(parse_action("click", &json!({"element": true}), &scope).is_err());
    }

    #[test]
    fn clipboard_files_requires_absolute_paths() {
        let absolute = if cfg!(windows) {
            "C:/tmp/a.txt"
        } else {
            "/tmp/a.txt"
        };
        assert!(paths_arg(&json!({"paths": [absolute]})).is_ok());
        assert!(paths_arg(&json!({"paths": ["tmp/a.txt"]})).is_err());
        assert!(paths_arg(&json!({"paths": []})).is_err());
    }

    #[test]
    fn status_is_disabled_without_consent() {
        let server = PilotServer::new(shared());
        let r = server.status();
        assert_ne!(r.is_error, Some(true));
        let s = r.structured_content.unwrap();
        assert_eq!(s["state"], "disabled");
        assert_eq!(s["scope"], Value::Null);
    }

    /// An isolated `Shared` on a temp session file: tests never touch the
    /// real user consent state.
    fn shared() -> Arc<Shared> {
        let dir = tempfile::tempdir().unwrap().keep();
        Shared::with_session(
            crate::session::SessionManager::at(dir.join("session.json")),
            true,
            false,
            false,
        )
    }

    /// Arm the shared consent file (desktop, until stop) and return the
    /// live grant.
    fn grant(shared: &Shared) -> ActiveGrant {
        let mut s = shared.session.lock().unwrap();
        s.grant(&GrantScope::Desktop, None, Instant::now());
        s.authorized(Instant::now()).unwrap()
    }

    #[test]
    fn concurrent_action_is_rejected_as_busy() {
        let shared = shared();
        let captured = grant(&shared);
        let _in_flight = shared.action_lock.lock().unwrap();
        let err = run_action(&shared, &captured, Action::Move(0, 0), None).unwrap_err();
        assert_eq!(err.0, "BUSY");
    }

    #[test]
    fn captured_grant_dies_on_revoke() {
        let shared = shared();
        let captured = grant(&shared);
        shared.session.lock().unwrap().revoke();
        let err = run_action(&shared, &captured, Action::Move(0, 0), None).unwrap_err();
        assert_eq!(err.0, "NOT_AUTHORIZED");
    }

    #[test]
    fn stop_and_regrant_cannot_revive_a_captured_grant() {
        let shared = shared();
        let captured = grant(&shared);
        {
            let mut s = shared.session.lock().unwrap();
            s.revoke();
            s.grant(&GrantScope::Desktop, None, Instant::now());
        }
        let err = run_action(&shared, &captured, Action::Move(0, 0), None).unwrap_err();
        assert_eq!(err.0, "NOT_AUTHORIZED");
    }

    #[test]
    fn desktop_data_requires_desktop_grant() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let server = PilotServer::new(shared());
            let r = server.clipboard_read().await;
            assert_eq!(r.is_error, Some(true));
        });
    }

    #[test]
    fn revoked_during_read_discards_result() {
        let shared = shared();
        let captured = grant(&shared);
        let result = run_desktop_data(&shared, &captured, true, |_| {
            shared.session.lock().unwrap().revoke();
            Ok("sample")
        });
        assert_eq!(result.unwrap_err().0, "NOT_AUTHORIZED");
    }

    #[test]
    fn stale_desktop_data_grant_is_dropped() {
        let shared = shared();
        let captured = grant(&shared);
        shared.session.lock().unwrap().revoke();
        let err = run_desktop_data(&shared, &captured, true, |_| Ok(())).unwrap_err();
        assert_eq!(err.0, "NOT_AUTHORIZED");
    }

    #[test]
    fn armed_status_reports_the_desktop() {
        let shared = shared();
        grant(&shared);
        let server = PilotServer::new(Arc::clone(&shared));
        let s = server.status().structured_content.unwrap();
        assert_eq!(s["state"], "active");
        assert_eq!(s["scope"], "desktop");
        assert_eq!(s["remaining_seconds"], Value::Null);
    }

    #[test]
    fn stop_revokes_and_reports_disabled() {
        let shared = shared();
        grant(&shared);
        let server = PilotServer::new(Arc::clone(&shared));
        let r = server.stop();
        assert_eq!(r.structured_content.unwrap()["state"], "disabled");
        assert!(
            shared
                .session
                .lock()
                .unwrap()
                .authorized(Instant::now())
                .is_none()
        );
    }
}
