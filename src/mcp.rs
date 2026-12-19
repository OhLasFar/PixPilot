//! MCP stdio server (rmcp) for agent mouse and keyboard control.
//!
//! Disabled by consent, not by a flag: every input tool fails closed with
//! `NOT_AUTHORIZED` until the local user grants a session in the `PixPilot`
//! window. The server itself runs from process start in `mcp` mode (so
//! `initialize`, `tools/list` and `status` always answer), including in
//! `--headless` where granting is impossible by construction.
//!
//! stdout is reserved for the MCP protocol; diagnostics go to stderr.

use std::sync::atomic::Ordering;
use std::sync::{Arc, TryLockError};
use std::time::Instant;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::{Value, json};

use crate::input::{self, Action};
use crate::session::ActiveGrant;
use crate::state::{self, Shared};

/// Server instructions sent at `initialize`.
const INSTRUCTIONS: &str = "PixPilot gives you mouse and keyboard control of ONE window, only \
while the local user keeps it authorized in the PixPilot window (Ctrl+Alt+F10 stops you \
instantly). Call status first. If state is \"disabled\", stop: you cannot request consent \
yourself; only the user can grant it, for one window and a limited time. All positions are \
client-relative pixels inside the authorized window's client area. Never type secrets.";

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

/// Buttons accepted by `click`.
const BUTTONS: [&str; 3] = ["left", "right", "double"];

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
            // torn down: no grant may land from now on, revoke any live
            // session, then give an in-flight action a bounded window to
            // release held buttons or keys.
            shared.connected.store(false, Ordering::SeqCst);
            if let Ok(mut s) = shared.session.lock() {
                s.revoke();
            }
            state::drain_actions(&shared);
        });
        0
    }

    /// `status`: `{"state":"disabled"}` or, only while a grant lives,
    /// `{"state":"active",window,client:{width,height},remaining_seconds}`.
    /// No other windows are ever exposed.
    fn status(&self) -> CallToolResult {
        let grant = self
            .shared
            .session
            .lock()
            .ok()
            .and_then(|s| s.authorized(Instant::now()));
        let Some(g) = grant else {
            return json_result(&json!({"state": "disabled"}));
        };
        if let Ok(w) = input::lookup(&g.window_id) {
            let client = json!({"width": w.width, "height": w.height});
            json_result(&json!({
                "state": "active",
                "window": w,
                "client": client,
                "remaining_seconds": g.remaining.as_secs(),
            }))
        } else {
            // The authorized window went away: revoke (target loss)
            // and report disabled.
            revoke_and_notify(&self.shared);
            json_result(&json!({"state": "disabled"}))
        }
    }

    /// `stop`: the agent ends the session early. Always succeeds.
    fn stop(&self) -> CallToolResult {
        revoke_and_notify(&self.shared);
        json_result(&json!({"state": "disabled"}))
    }

    /// Run one input action against the authorized window. The grant is
    /// captured before scheduling so a stale consent can never be revived;
    /// on the blocking thread the action is serialized via `action_lock`
    /// so a UI/hotkey revocation can interleave with a drag or a text
    /// injection.
    async fn perform(&self, action: Action) -> CallToolResult {
        // Fail fast before queueing: no live grant, no scheduled input.
        let grant = self
            .shared
            .session
            .lock()
            .ok()
            .and_then(|s| s.authorized(Instant::now()));
        let Some(grant) = grant else {
            return error_result("NOT_AUTHORIZED", "no active consent session");
        };
        let shared = Arc::clone(&self.shared);
        match tokio::task::spawn_blocking(move || run_action(&shared, grant, action)).await {
            Ok(Ok(())) => json_result(&json!({"ok": true})),
            Ok(Err((code, msg))) => error_result(&code, &msg),
            Err(e) => error_result("INTERNAL", &e.to_string()),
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

/// Serialized input path. Only ever targets the single authorized window.
///
/// `grant` was captured before scheduling; it is revalidated here, after
/// serialization, by exact generation so a stop plus a re-grant (even to
/// the same window) cannot revive this action. Concurrent actions are
/// rejected as busy rather than queued across a possible grant boundary.
fn run_action(shared: &Shared, grant: ActiveGrant, action: Action) -> Result<(), (String, String)> {
    let _guard = match shared.action_lock.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::WouldBlock) => {
            return Err((
                "BUSY".to_string(),
                "another input action is in progress".to_string(),
            ));
        }
        Err(TryLockError::Poisoned(_)) => return Err(internal()),
    };
    let generation = grant.generation;
    if !shared
        .session
        .lock()
        .map_err(|_| internal())?
        .is_live(generation, Instant::now())
    {
        return Err((
            "NOT_AUTHORIZED".to_string(),
            "the consent session ended or was replaced".to_string(),
        ));
    }
    let id = grant.window_id;
    // The callback lets perform abort mid-drag / mid-text the instant the
    // exact captured grant is revoked, replaced or expires.
    input::perform(&id, action, &|| {
        shared
            .session
            .lock()
            .is_ok_and(|s| s.is_live(generation, Instant::now()))
    })
    .map_err(|e| ("INPUT_FAILED".to_string(), e))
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

/// Validate arguments into an [`Action`]. Returns a readable message on
/// any rejection; the error reaches the model as `INVALID_ARGUMENT`.
fn parse_action(name: &str, args: &Value) -> Result<Action, String> {
    match name {
        "move_mouse" => Ok(Action::Move(int(args, "x")?, int(args, "y")?)),
        "click" => {
            let button = args.get("button").and_then(Value::as_str).unwrap_or("left");
            if !BUTTONS.contains(&button) {
                return Err(format!(
                    "invalid button `{button}`; expected left, right or double"
                ));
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
            if KEYS.contains(&key) {
                Ok(Action::Key(key.to_string()))
            } else {
                Err(format!(
                    "invalid key `{key}`; expected one of {}",
                    KEYS.join(", ")
                ))
            }
        }
        _ => Err(format!("unknown action {name}")),
    }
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
        "x": {"type": "integer", "description": "Client-relative x in pixels."},
        "y": {"type": "integer", "description": "Client-relative y in pixels."},
    })
}

fn window_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string"},
            "title": {"type": "string"},
            "app": {"type": "string"},
            "width": {"type": "integer"},
            "height": {"type": "integer"},
        },
        "required": ["id", "title", "app", "width", "height"],
    })
}

/// One catalogue entry.
struct Def {
    name: &'static str,
    title: &'static str,
    desc: &'static str,
    input: Value,
    output: Option<Value>,
    read_only: bool,
}

#[allow(clippy::too_many_lines)] // declarative catalogue, not logic
fn catalogue() -> Vec<Def> {
    let size = json!({
        "type": "object",
        "properties": {"width": {"type": "integer"}, "height": {"type": "integer"}},
        "required": ["width", "height"],
    });
    let status_out = json!({
        "type": "object",
        "properties": {
            "state": {"type": "string", "enum": ["disabled", "active"]},
            "window": window_schema(),
            "client": size,
            "remaining_seconds": {"type": "integer"},
        },
        "required": ["state"],
    });
    vec![
        Def {
            name: "status",
            title: "Consent status",
            desc: "Whether an input session is active. While active, also returns the \
                   authorized window, its client size in physical pixels, and the seconds \
                   remaining. While disabled, input tools fail; ask the user to grant \
                   access in the PixPilot window instead of retrying.",
            input: obj(json!({}), &[]),
            output: Some(status_out.clone()),
            read_only: true,
        },
        Def {
            name: "stop",
            title: "Stop session",
            desc: "End the authorized input session immediately.",
            input: obj(json!({}), &[]),
            output: Some(status_out),
            read_only: false,
        },
        Def {
            name: "move_mouse",
            title: "Move mouse",
            desc: "Move the pointer to a client-relative position in the authorized window.",
            input: obj(point_props(), &["x", "y"]),
            output: None,
            read_only: false,
        },
        Def {
            name: "click",
            title: "Click",
            desc: "Click a client-relative position. `button`: left (default), right or double.",
            input: obj(
                json!({
                    "x": {"type": "integer", "description": "Client-relative x in pixels."},
                    "y": {"type": "integer", "description": "Client-relative y in pixels."},
                    "button": {"type": "string", "enum": BUTTONS, "default": "left"},
                }),
                &["x", "y"],
            ),
            output: None,
            read_only: false,
        },
        Def {
            name: "drag",
            title: "Drag",
            desc: "Drag with the left button held, from (x1,y1) to (x2,y2), client-relative.",
            input: obj(
                json!({
                    "x1": {"type": "integer"}, "y1": {"type": "integer"},
                    "x2": {"type": "integer"}, "y2": {"type": "integer"},
                }),
                &["x1", "y1", "x2", "y2"],
            ),
            output: None,
            read_only: false,
        },
        Def {
            name: "scroll",
            title: "Scroll",
            desc: "Scroll at a client-relative position; `steps` is wheel steps \
                   (negative scrolls down).",
            input: obj(
                json!({
                    "x": {"type": "integer", "description": "Client-relative x in pixels."},
                    "y": {"type": "integer", "description": "Client-relative y in pixels."},
                    "steps": {"type": "integer", "description": "Wheel steps (negative = down)."},
                }),
                &["x", "y", "steps"],
            ),
            output: None,
            read_only: false,
        },
        Def {
            name: "type_text",
            title: "Type text",
            desc: "Type Unicode text into the authorized window at the focus.",
            input: obj(
                json!({"text": {"type": "string", "description": "Text to type."}}),
                &["text"],
            ),
            output: None,
            read_only: false,
        },
        Def {
            name: "press_key",
            title: "Press key",
            desc: "Press a named key. One of: enter, tab, escape, backspace, delete, \
                   left, right, up, down, home, end, space.",
            input: obj(json!({"key": {"type": "string", "enum": KEYS}}), &["key"]),
            output: None,
            read_only: false,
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
                        .destructive(false)
                        .open_world(false),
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
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let args = Value::Object(request.arguments.unwrap_or_default());
        let result = match request.name.as_ref() {
            "status" => self.status(),
            "stop" => self.stop(),
            "move_mouse" | "click" | "drag" | "scroll" | "type_text" | "press_key" => {
                match parse_action(&request.name, &args) {
                    Ok(action) => self.perform(action).await,
                    Err(e) => error_result("INVALID_ARGUMENT", &e),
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
            "move_mouse",
            "click",
            "drag",
            "scroll",
            "type_text",
            "press_key",
        ] {
            assert!(names.contains(&n.to_string()), "missing tool {n}");
        }
    }

    #[test]
    fn parse_validates_keys_and_buttons() {
        assert!(parse_action("press_key", &json!({"key": "enter"})).is_ok());
        assert!(parse_action("press_key", &json!({"key": "f1"})).is_err());
        assert!(parse_action("click", &json!({"x": 1, "y": 2})).is_ok());
        assert!(parse_action("click", &json!({"x": 1, "y": 2, "button": "middle"})).is_err());
        assert!(parse_action("type_text", &json!({"text": ""})).is_err());
        assert!(parse_action("move_mouse", &json!({"x": "1", "y": 2})).is_err());
    }

    #[test]
    fn status_is_disabled_without_consent() {
        let server = PilotServer::new(Shared::new(true, false));
        let r = server.status();
        assert_ne!(r.is_error, Some(true));
        let s = r.structured_content.unwrap();
        assert_eq!(s["state"], "disabled");
    }

    fn grant(shared: &Shared) -> ActiveGrant {
        let mut s = shared.session.lock().unwrap();
        s.grant("0x1", std::time::Duration::from_secs(60), Instant::now());
        s.authorized(Instant::now()).unwrap()
    }

    #[test]
    fn concurrent_action_is_rejected_as_busy() {
        let shared = Shared::new(true, false);
        let captured = grant(&shared);
        let _in_flight = shared.action_lock.lock().unwrap();
        let err = run_action(&shared, captured, Action::Move(0, 0)).unwrap_err();
        assert_eq!(err.0, "BUSY");
    }

    #[test]
    fn captured_grant_dies_on_revoke() {
        let shared = Shared::new(true, false);
        let captured = grant(&shared);
        shared.session.lock().unwrap().revoke();
        let err = run_action(&shared, captured, Action::Move(0, 0)).unwrap_err();
        assert_eq!(err.0, "NOT_AUTHORIZED");
    }

    #[test]
    fn stop_and_regrant_same_window_cannot_revive_a_captured_grant() {
        let shared = Shared::new(true, false);
        let captured = grant(&shared);
        {
            let mut s = shared.session.lock().unwrap();
            s.revoke();
            s.grant("0x1", std::time::Duration::from_secs(300), Instant::now());
        }
        let err = run_action(&shared, captured, Action::Move(0, 0)).unwrap_err();
        assert_eq!(err.0, "NOT_AUTHORIZED");
    }

    #[test]
    fn perform_fails_fast_when_disabled() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let server = PilotServer::new(Shared::new(true, false));
            let r = server.perform(Action::Move(0, 0)).await;
            assert_eq!(r.is_error, Some(true));
        });
    }

    #[test]
    fn stop_revokes_and_reports_disabled() {
        let shared = Shared::new(true, false);
        {
            let mut s = shared.session.lock().unwrap();
            s.grant("0x1", std::time::Duration::from_secs(60), Instant::now());
        }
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
