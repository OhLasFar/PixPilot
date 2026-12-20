//! Text-mode UIA dump behind the `elements` MCP tool (issue #12): a
//! numbered tree of a window's controls for agents that cannot see a
//! `screenshot`. `#N` indexes stay usable for a `click` on the same
//! scope for [`SNAP_TTL`].
//!
//! Known limits, by design: Chromium/Edge surfaces need accessibility
//! enabled (`chrome://accessibility`), and owner-drawn, D3D or game
//! content is invisible to UIA. This is a fallback for vision-less
//! models, not a replacement for looking.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Accessibility::{
    IUIAutomation, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationScrollItemPattern, IUIAutomationSelectionItemPattern,
    IUIAutomationTogglePattern, IUIAutomationValuePattern, UIA_AppBarControlTypeId,
    UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID, UIA_CalendarControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_CustomControlTypeId,
    UIA_DataGridControlTypeId, UIA_DataItemControlTypeId, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_ExpandCollapsePatternId, UIA_GroupControlTypeId,
    UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId, UIA_HyperlinkControlTypeId,
    UIA_ImageControlTypeId, UIA_InvokePatternId, UIA_ListControlTypeId, UIA_ListItemControlTypeId,
    UIA_MenuBarControlTypeId, UIA_MenuControlTypeId, UIA_MenuItemControlTypeId,
    UIA_PaneControlTypeId, UIA_ProgressBarControlTypeId, UIA_RadioButtonControlTypeId,
    UIA_ScrollBarControlTypeId, UIA_ScrollItemPatternId, UIA_SelectionItemPatternId,
    UIA_SemanticZoomControlTypeId, UIA_SeparatorControlTypeId, UIA_SliderControlTypeId,
    UIA_SpinnerControlTypeId, UIA_SplitButtonControlTypeId, UIA_StatusBarControlTypeId,
    UIA_TabControlTypeId, UIA_TabItemControlTypeId, UIA_TableControlTypeId, UIA_TextControlTypeId,
    UIA_ThumbControlTypeId, UIA_TitleBarControlTypeId, UIA_TogglePatternId,
    UIA_ToolBarControlTypeId, UIA_ToolTipControlTypeId, UIA_TreeControlTypeId,
    UIA_TreeItemControlTypeId, UIA_ValuePatternId, UIA_WindowControlTypeId,
};

use super::{MessageTarget, client_origin, resolve, uia};

/// `element` indexes expire fast: the tree shifts under the agent.
const SNAP_TTL: Duration = Duration::from_secs(30);
/// Hard caps keep a heavy tree (a browser page) a quick bounded answer.
const MAX_ITEMS: usize = 400;
const MAX_DEPTH: usize = 10;
const MAX_TIME: Duration = Duration::from_secs(2);

/// What `elements` dumps: one window's tree, the tree of the window
/// under a screen point, or the whole desktop.
pub enum ElementRoot {
    /// A `window` id produced by the `windows` tool.
    Window(String),
    /// A virtual-screen point; the dump climbs to its top-level window.
    Point(i32, i32),
    /// The desktop root: every top-level window.
    Screen,
}

/// The snapshot key `click` sends back: the `window` id, `point:x,y`
/// for a screen point, `screen` with no scope.
#[must_use]
pub fn key(window: Option<&str>, x: Option<i64>, y: Option<i64>) -> String {
    match (window, x, y) {
        (Some(w), _, _) => w.to_owned(),
        (None, Some(x), Some(y)) => format!("point:{x},{y}"),
        _ => "screen".to_owned(),
    }
}

/// One numbered line: a screen-space centre for a later `click`.
struct SnapItem {
    cx: i32,
    cy: i32,
}

/// The last dump, kept for [`SNAP_TTL`]: `click` resolves `element` #N
/// against it for the same scope only.
struct Snapshot {
    key: String,
    /// `true` when `key` is a `window` id (centres re-base to client).
    window: bool,
    items: Vec<SnapItem>,
    at: Instant,
}

static SNAP: Mutex<Option<Snapshot>> = Mutex::new(None);

/// The `elements` tool body: dump `root` as numbered text and remember
/// the centres for a `click element:N` while the snapshot is fresh.
///
/// # Errors
/// Readable message when UIA is unavailable or the root resolves to
/// nothing.
#[allow(unsafe_code)]
pub fn dump(root: &ElementRoot, key: &str) -> Result<String, String> {
    let uia = uia::automation().map_err(|e| e.to_string())?;
    let start = Instant::now();
    let (top, scope) = unsafe { scope_root(&uia, root)? };
    let walker = unsafe { uia.ControlViewWalker() }.map_err(|e| e.to_string())?;

    let mut out = vec![format!(
        "scope: {scope} - click a #N via `click` + `element` while fresh ({}s)",
        SNAP_TTL.as_secs()
    )];
    let mut items: Vec<SnapItem> = Vec::new();
    let mut stack = vec![(top, 0usize)];
    let mut note = String::new();
    while let Some((el, depth)) = stack.pop() {
        if items.len() >= MAX_ITEMS {
            note = format!("truncated: stopped at {MAX_ITEMS} elements");
            break;
        }
        if start.elapsed() > MAX_TIME {
            note = String::from("truncated: 2s budget spent (UIA tree too slow)");
            break;
        }
        // Children first so a disabled/offscreen parent still reveals
        // usable content, then decide whether the element itself prints.
        let mut kids = Vec::new();
        if depth < MAX_DEPTH {
            let mut next = unsafe { walker.GetFirstChildElement(&el) }.ok();
            while let Some(kid) = next {
                next = unsafe { walker.GetNextSiblingElement(&kid) }.ok();
                kids.push(kid);
            }
        }
        if let Some(line) = unsafe { describe(&el) } {
            items.push(SnapItem {
                cx: line.cx,
                cy: line.cy,
            });
            out.push(format!("#{} {}", items.len(), line.text));
        }
        for kid in kids.into_iter().rev() {
            stack.push((kid, depth + 1));
        }
    }
    if !note.is_empty() {
        out.push(format!("note: {note}"));
    }

    let window = matches!(root, ElementRoot::Window(_));
    *SNAP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Snapshot {
        key: key.to_owned(),
        window,
        items,
        at: Instant::now(),
    });
    Ok(out.join("\n"))
}

/// Resolve `#N` of a fresh snapshot into `click` args: the scope's
/// target plus coordinates (client coords for a `window` scope).
///
/// # Errors
/// Readable message when the snapshot is gone, expired, belongs to
/// another scope, or has no `#N`.
pub fn resolve_item(key: &str, index: u64) -> Result<(MessageTarget, i32, i32), String> {
    let mut guard = SNAP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let snap = guard
        .as_ref()
        .filter(|s| s.key == key && s.at.elapsed() <= SNAP_TTL);
    let Some(snap) = snap else {
        *guard = None;
        return Err(String::from(
            "no fresh `elements` snapshot for that scope; call `elements` again",
        ));
    };
    let Some(item) = snap
        .items
        .get(usize::try_from(index.saturating_sub(1)).unwrap_or(usize::MAX))
    else {
        return Err(format!(
            "no element #{index} in the last `elements` snapshot ({} items)",
            snap.items.len()
        ));
    };
    let (cx, cy) = (item.cx, item.cy);
    if snap.window {
        let (hwnd, _w) = resolve(key)?;
        let (ox, oy) = client_origin(hwnd);
        Ok((MessageTarget::Window(key.to_owned()), cx - ox, cy - oy))
    } else {
        Ok((MessageTarget::Point(cx, cy), cx, cy))
    }
}

struct Line {
    text: String,
    cx: i32,
    cy: i32,
}

/// One element's printed line, `None` when it is not worth listing
/// (disabled or fully offscreen - it cannot be clicked anyway).
#[allow(unsafe_code)]
unsafe fn describe(el: &IUIAutomationElement) -> Option<Line> {
    // SAFETY: UIA calls on a live element; every failure degrades to a
    // default instead of failing the whole dump.
    unsafe {
        if !el.CurrentIsEnabled().ok()?.as_bool() || el.CurrentIsOffscreen().ok()?.as_bool() {
            return None;
        }
        let r = el.CurrentBoundingRectangle().ok()?;
        let ctype = el.CurrentControlType().unwrap_or(UIA_CustomControlTypeId);
        let name = clean(
            &el.CurrentName().map(|b| b.to_string()).unwrap_or_default(),
            80,
        );
        let mut pats = Vec::new();
        if el
            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            .is_ok()
        {
            pats.push("invoke".to_owned());
        }
        if let Ok(t) = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
            pats.push(
                match t.CurrentToggleState().map(|s| s.0).unwrap_or(0) {
                    1 => "toggle:on",
                    2 => "toggle:~",
                    _ => "toggle:off",
                }
                .to_owned(),
            );
        }
        if el
            .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            .is_ok()
        {
            pats.push("select".to_owned());
        }
        if el
            .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
            .is_ok()
        {
            pats.push("expand".to_owned());
        }
        if el
            .GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
            .is_ok()
        {
            pats.push("scroll".to_owned());
        }
        let mut text = format!(
            "{:<11} \"{name}\" [{},{} {}x{}]",
            type_name(ctype),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
        );
        if !pats.is_empty() {
            use std::fmt::Write as _;
            let _ = write!(text, " [{}]", pats.join(" "));
        }
        if let Ok(v) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            && let Ok(val) = v.CurrentValue()
        {
            use std::fmt::Write as _;
            let _ = write!(text, " = \"{}\"", clean(&val.to_string(), 60));
        }
        Some(Line {
            text,
            cx: r.left + (r.right - r.left) / 2,
            cy: r.top + (r.bottom - r.top) / 2,
        })
    }
}

/// The element the dump hangs on plus its one-line scope description:
/// a `point` root climbs to its top-level window so indexes match what
/// `windows`/`click` see.
#[allow(unsafe_code)]
unsafe fn scope_root(
    uia: &IUIAutomation,
    root: &ElementRoot,
) -> Result<(IUIAutomationElement, String), String> {
    unsafe {
        match root {
            ElementRoot::Window(id) => {
                let (hwnd, w) = resolve(id)?;
                let el = uia
                    .ElementFromHandle(windows::Win32::Foundation::HWND(hwnd))
                    .map_err(|e| e.to_string())?;
                Ok((
                    el,
                    format!("window \"{}\" ({})", clean(&w.title, 60), w.app),
                ))
            }
            ElementRoot::Point(x, y) => {
                let pt = POINT { x: *x, y: *y };
                let hit = uia
                    .ElementFromPoint(pt)
                    .map_err(|_| format!("no element at {x},{y}"))?;
                let top = top_window(uia, &hit)?;
                let name = clean(
                    &top.CurrentName().map(|b| b.to_string()).unwrap_or_default(),
                    60,
                );
                Ok((top, format!("point {x},{y} -> window \"{name}\"")))
            }
            ElementRoot::Screen => Ok((
                uia.GetRootElement().map_err(|e| e.to_string())?,
                "screen".to_owned(),
            )),
        }
    }
}

/// The top-level ancestor below the desktop root.
#[allow(unsafe_code)]
unsafe fn top_window(
    uia: &IUIAutomation,
    el: &IUIAutomationElement,
) -> Result<IUIAutomationElement, String> {
    unsafe {
        let root = uia.GetRootElement().map_err(|e| e.to_string())?;
        let walker = uia.RawViewWalker().map_err(|e| e.to_string())?;
        let mut cur = el.clone();
        loop {
            let parent = walker.GetParentElement(&cur).map_err(|e| e.to_string())?;
            if uia
                .CompareElements(&parent, &root)
                .map_err(|e| e.to_string())?
                .as_bool()
            {
                return Ok(cur);
            }
            cur = parent;
        }
    }
}

/// One line of text: whitespace collapsed, capped at `max` chars.
fn clean(s: &str, max: usize) -> String {
    let s: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s,
    }
}

/// A short label for a UIA control type id.
fn type_name(id: UIA_CONTROLTYPE_ID) -> &'static str {
    const NAMES: &[(i32, &str)] = &[
        (UIA_ButtonControlTypeId.0, "Button"),
        (UIA_CalendarControlTypeId.0, "Calendar"),
        (UIA_CheckBoxControlTypeId.0, "CheckBox"),
        (UIA_ComboBoxControlTypeId.0, "ComboBox"),
        (UIA_DataGridControlTypeId.0, "DataGrid"),
        (UIA_DataItemControlTypeId.0, "DataItem"),
        (UIA_DocumentControlTypeId.0, "Document"),
        (UIA_EditControlTypeId.0, "Edit"),
        (UIA_GroupControlTypeId.0, "Group"),
        (UIA_HeaderControlTypeId.0, "Header"),
        (UIA_HeaderItemControlTypeId.0, "HeaderItem"),
        (UIA_HyperlinkControlTypeId.0, "Hyperlink"),
        (UIA_ImageControlTypeId.0, "Image"),
        (UIA_ListControlTypeId.0, "List"),
        (UIA_ListItemControlTypeId.0, "ListItem"),
        (UIA_MenuControlTypeId.0, "Menu"),
        (UIA_MenuBarControlTypeId.0, "MenuBar"),
        (UIA_MenuItemControlTypeId.0, "MenuItem"),
        (UIA_PaneControlTypeId.0, "Pane"),
        (UIA_ProgressBarControlTypeId.0, "ProgressBar"),
        (UIA_RadioButtonControlTypeId.0, "RadioButton"),
        (UIA_ScrollBarControlTypeId.0, "ScrollBar"),
        (UIA_SemanticZoomControlTypeId.0, "SemanticZoom"),
        (UIA_SeparatorControlTypeId.0, "Separator"),
        (UIA_SliderControlTypeId.0, "Slider"),
        (UIA_SpinnerControlTypeId.0, "Spinner"),
        (UIA_SplitButtonControlTypeId.0, "SplitButton"),
        (UIA_StatusBarControlTypeId.0, "StatusBar"),
        (UIA_TabControlTypeId.0, "Tab"),
        (UIA_TabItemControlTypeId.0, "TabItem"),
        (UIA_TableControlTypeId.0, "Table"),
        (UIA_TextControlTypeId.0, "Text"),
        (UIA_ThumbControlTypeId.0, "Thumb"),
        (UIA_TitleBarControlTypeId.0, "TitleBar"),
        (UIA_ToolBarControlTypeId.0, "ToolBar"),
        (UIA_ToolTipControlTypeId.0, "ToolTip"),
        (UIA_TreeControlTypeId.0, "Tree"),
        (UIA_TreeItemControlTypeId.0, "TreeItem"),
        (UIA_WindowControlTypeId.0, "Window"),
        (UIA_AppBarControlTypeId.0, "AppBar"),
    ];
    NAMES
        .iter()
        .find(|(k, _)| *k == id.0)
        .map_or("Control", |(_, n)| n)
}
