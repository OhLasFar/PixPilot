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
    IUIAutomationTogglePattern, IUIAutomationValuePattern, TreeScope_Children, TreeScope_Element,
    UIA_AppBarControlTypeId, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId,
    UIA_CONTROLTYPE_ID, UIA_CalendarControlTypeId, UIA_CheckBoxControlTypeId,
    UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId, UIA_CustomControlTypeId,
    UIA_DataGridControlTypeId, UIA_DataItemControlTypeId, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_ExpandCollapsePatternId, UIA_GroupControlTypeId,
    UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId, UIA_HyperlinkControlTypeId,
    UIA_ImageControlTypeId, UIA_InvokePatternId, UIA_IsEnabledPropertyId,
    UIA_IsKeyboardFocusablePropertyId, UIA_IsOffscreenPropertyId, UIA_ListControlTypeId,
    UIA_ListItemControlTypeId, UIA_MenuBarControlTypeId, UIA_MenuControlTypeId,
    UIA_MenuItemControlTypeId, UIA_NamePropertyId, UIA_PaneControlTypeId,
    UIA_ProgressBarControlTypeId, UIA_RadioButtonControlTypeId, UIA_ScrollBarControlTypeId,
    UIA_ScrollItemPatternId, UIA_SelectionItemPatternId, UIA_SemanticZoomControlTypeId,
    UIA_SeparatorControlTypeId, UIA_SliderControlTypeId, UIA_SpinnerControlTypeId,
    UIA_SplitButtonControlTypeId, UIA_StatusBarControlTypeId, UIA_TabControlTypeId,
    UIA_TabItemControlTypeId, UIA_TableControlTypeId, UIA_TextControlTypeId,
    UIA_ThumbControlTypeId, UIA_TitleBarControlTypeId, UIA_TogglePatternId,
    UIA_ToggleToggleStatePropertyId, UIA_ToolBarControlTypeId, UIA_ToolTipControlTypeId,
    UIA_TreeControlTypeId, UIA_TreeItemControlTypeId, UIA_ValuePatternId, UIA_ValueValuePropertyId,
    UIA_WindowControlTypeId,
};
use windows::core::BOOL;

use super::{MessageTarget, resolve, uia};

/// `element` indexes expire fast: the tree shifts under the agent.
const SNAP_TTL: Duration = Duration::from_secs(30);
/// Hard caps keep a heavy tree (a browser page) a bounded answer.
const MAX_ITEMS: usize = 600;
/// Browsers nest a dozen containers before the first real control.
const MAX_DEPTH: usize = 12;
const MAX_TIME: Duration = Duration::from_secs(4);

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

/// One numbered line: the child-index path from the scope's root
/// element plus the centre at dump time. `click` re-walks the path so
/// an occluded or re-laid-out control still activates (issue #15) -
/// COM elements are `!Send` and cannot live in the snapshot.
struct SnapItem {
    path: Box<[i32]>,
    /// The element's name at dump time, for `element:"..."` lookups.
    name: String,
    /// The printed line, reported back in the click result.
    label: String,
    cx: i32,
    cy: i32,
}

/// The last dump, kept for [`SNAP_TTL`]: `click` resolves `element` #N
/// against it for the same scope only.
struct Snapshot {
    key: String,
    /// `true` when `key` is a `window` id (its id stays the target).
    window: bool,
    /// HWND the dump's root element was built from, `null` when the
    /// scope root is the desktop itself (screen dumps).
    root_hwnd: isize,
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
    let (top, scope, root_hwnd) = unsafe { scope_root(&uia, root)? };
    let (cond, req) = unsafe { cache_request(&uia)? };

    let mut out = vec![format!(
        "scope: {scope} - click a #N via `click` + `element` while fresh ({}s)",
        SNAP_TTL.as_secs()
    )];
    let mut items: Vec<SnapItem> = Vec::new();
    let mut stack = vec![(top, 0usize, Vec::new())];
    let mut note = String::new();
    let mut depth_capped = false;
    while let Some((el, depth, path)) = stack.pop() {
        if items.len() >= MAX_ITEMS {
            note = format!("truncated: stopped at {MAX_ITEMS} elements");
            break;
        }
        if start.elapsed() > MAX_TIME {
            note = String::from("truncated: time budget spent (UIA tree too slow)");
            break;
        }
        // Children in one cached `FindAll` per parent: walker calls cost
        // a cross-process round-trip each (issue #16) and, unlike a
        // single `FindAll(Subtree)`, a query issued on a child reaches
        // into hosted UIA fragments (Chromium's render widget).
        if depth >= MAX_DEPTH {
            depth_capped = true;
        } else if let Ok(kids) = unsafe { el.FindAllBuildCache(TreeScope_Children, &cond, &req) } {
            let n = unsafe { kids.Length() }.unwrap_or(0);
            let mut v = Vec::with_capacity(usize::try_from(n).unwrap_or(0).min(256));
            for i in 0..n {
                if let Ok(kid) = unsafe { kids.GetElement(i) } {
                    v.push((kid, i));
                }
            }
            for (kid, i) in v.into_iter().rev() {
                let mut p = path.clone();
                p.push(i);
                stack.push((kid, depth + 1, p));
            }
        }
        if let Some(line) = unsafe { describe(&el) } {
            items.push(SnapItem {
                path: path.into_boxed_slice(),
                name: line.name,
                label: line.text.clone(),
                cx: line.cx,
                cy: line.cy,
            });
            out.push(format!("#{} {}", items.len(), line.text));
        }
    }
    if depth_capped {
        use std::fmt::Write as _;
        if !note.is_empty() {
            note.push_str("; ");
        }
        let _ = write!(note, "truncated: depth cap {MAX_DEPTH} reached");
    }
    if !note.is_empty() {
        out.push(format!(
            "note: {note}; actionable elements beyond these limits may be missing"
        ));
    }

    let window = matches!(root, ElementRoot::Window(_));
    *SNAP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Snapshot {
        key: key.to_owned(),
        window,
        root_hwnd,
        items,
        at: Instant::now(),
    });
    Ok(out.join("\n"))
}

/// What `element` on `click` selects in a snapshot.
#[derive(Clone, Copy)]
pub enum Selector<'a> {
    /// The `#N` line number.
    Index(u64),
    /// A case-insensitive substring of the element's name.
    Name(&'a str),
}

/// Resolve `element` of a fresh snapshot into `click` args: an
/// [`MessageTarget::Element`] carrying the child-index path (plus the
/// printed label for the result) and the screen-space centre stored at
/// dump time (the fallback click point). A `Name` selector must match
/// exactly one element.
///
/// # Errors
/// Readable message when the snapshot is gone, expired, belongs to
/// another scope, has no `#N`, or a name selects nothing or several
/// elements.
pub fn resolve_item(key: &str, sel: Selector<'_>) -> Result<(MessageTarget, i32, i32), String> {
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
    let item = match sel {
        Selector::Index(index) => {
            let Some(item) = snap
                .items
                .get(usize::try_from(index.saturating_sub(1)).unwrap_or(usize::MAX))
            else {
                return Err(format!(
                    "no element #{index} in the last `elements` snapshot ({} items)",
                    snap.items.len()
                ));
            };
            item
        }
        Selector::Name(name) => {
            let needle = name.trim().to_lowercase();
            if needle.is_empty() {
                return Err(String::from("empty `element` name"));
            }
            let found: Vec<(usize, &SnapItem)> = snap
                .items
                .iter()
                .enumerate()
                .filter(|(_, it)| it.name.to_lowercase().contains(&needle))
                .collect();
            match found.len() {
                0 => {
                    return Err(format!(
                        "no element named like `{name}` in the last `elements` snapshot ({} items); unnamed controls are matched by index only",
                        snap.items.len()
                    ));
                }
                1 => found[0].1,
                _ => {
                    let list: Vec<String> = found
                        .iter()
                        .take(5)
                        .map(|(i, it)| format!("#{} {}", i + 1, it.label))
                        .collect();
                    return Err(format!(
                        "`{name}` matches {} elements ({}): click by index instead",
                        found.len(),
                        list.join("; ")
                    ));
                }
            }
        }
    };
    let id = snap.window.then(|| key.to_owned());
    Ok((
        MessageTarget::Element {
            id,
            scope_hwnd: snap.root_hwnd,
            path: item.path.clone(),
            label: item.label.clone(),
        },
        item.cx,
        item.cy,
    ))
}

/// The control-view condition plus a cache request carrying every
/// property and pattern [`describe`] reads, so `FindAllBuildCache`
/// children arrive fully populated in one call per parent.
///
/// # Errors
/// Readable message when the condition or request cannot be built.
#[allow(unsafe_code)]
unsafe fn cache_request(
    uia: &IUIAutomation,
) -> Result<
    (
        windows::Win32::UI::Accessibility::IUIAutomationCondition,
        windows::Win32::UI::Accessibility::IUIAutomationCacheRequest,
    ),
    String,
> {
    // SAFETY: plain COM object construction; failures abort the dump.
    unsafe {
        let cond = uia.ControlViewCondition().map_err(|e| e.to_string())?;
        let req = uia.CreateCacheRequest().map_err(|e| e.to_string())?;
        req.SetTreeScope(TreeScope_Element)
            .map_err(|e| e.to_string())?;
        for p in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsKeyboardFocusablePropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_ValueValuePropertyId,
        ] {
            req.AddProperty(p).map_err(|e| e.to_string())?;
        }
        for p in [
            UIA_InvokePatternId,
            UIA_TogglePatternId,
            UIA_SelectionItemPatternId,
            UIA_ExpandCollapsePatternId,
            UIA_ScrollItemPatternId,
            UIA_ValuePatternId,
        ] {
            req.AddPattern(p).map_err(|e| e.to_string())?;
        }
        Ok((cond, req))
    }
}

struct Line {
    text: String,
    /// The element's raw name (uncleaned of case), kept for `element`
    /// name matching in the snapshot.
    name: String,
    cx: i32,
    cy: i32,
}

/// One element's printed line, `None` when it is not worth listing:
/// disabled, or offscreen with neither a name nor a way for `click` to
/// reach it. Reads the properties [`cache_request`] cached, so no
/// round-trip happens here.
#[allow(unsafe_code)]
unsafe fn describe(el: &IUIAutomationElement) -> Option<Line> {
    // SAFETY: UIA cached reads on a live element; every failure
    // degrades to a default instead of failing the whole dump.
    unsafe {
        if !el.CachedIsEnabled().ok()?.as_bool() {
            return None;
        }
        let offscreen = el.CachedIsOffscreen().ok()?.as_bool();
        let r = el.CachedBoundingRectangle().ok()?;
        let ctype = el.CachedControlType().unwrap_or(UIA_CustomControlTypeId);
        let name = clean(
            &el.CachedName().map(|b| b.to_string()).unwrap_or_default(),
            80,
        );
        let mut pats = Vec::new();
        if el
            .GetCachedPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            .is_ok()
        {
            pats.push("invoke".to_owned());
        }
        if let Ok(t) = el.GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
            pats.push(
                match t.CachedToggleState().map_or(0, |s| s.0) {
                    1 => "toggle:on",
                    2 => "toggle:~",
                    _ => "toggle:off",
                }
                .to_owned(),
            );
        }
        if el
            .GetCachedPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            .is_ok()
        {
            pats.push("select".to_owned());
        }
        if el
            .GetCachedPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
            .is_ok()
        {
            pats.push("expand".to_owned());
        }
        if el
            .GetCachedPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
            .is_ok()
        {
            pats.push("scroll".to_owned());
        }
        let value = el
            .GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok();
        let focusable = el.CachedIsKeyboardFocusable().is_ok_and(BOOL::as_bool);
        // Covered windows get their controls flagged IsOffscreen
        // (Chromium does this on partial occlusions), yet `click`
        // still activates them through UIA patterns: keep anything
        // actionable, focusable text surfaces and named elements -
        // only passive anonymous boxes stay hidden (issue #26).
        if offscreen
            && !listable_offscreen(!pats.is_empty() || value.is_some(), focusable, ctype, &name)
        {
            return None;
        }
        let mut text = format!(
            "{:<11} {} [{},{} {}x{}]",
            type_name(ctype),
            shown_name(&name),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
        );
        if !pats.is_empty() {
            use std::fmt::Write as _;
            let _ = write!(text, " [{}]", pats.join(" "));
        }
        if let Some(v) = value
            && let Ok(val) = v.CachedValue()
        {
            use std::fmt::Write as _;
            let _ = write!(text, " = \"{}\"", clean(&val.to_string(), 60));
        }
        Some(Line {
            text,
            name,
            cx: r.left + (r.right - r.left) / 2,
            cy: r.top + (r.bottom - r.top) / 2,
        })
    }
}

/// Whether an offscreen element still earns a line: `click` can act on
/// it (`actionable` = a cached Invoke/Toggle/SelectionItem/
/// ExpandCollapse/ScrollItem/Value pattern), it is a focusable text
/// surface (Chromium's unnamed Edit/Document/Pane inputs), or it at
/// least carries a name. Passive anonymous boxes stay hidden.
fn listable_offscreen(
    actionable: bool,
    focusable: bool,
    ctype: UIA_CONTROLTYPE_ID,
    name: &str,
) -> bool {
    if actionable || !name.is_empty() {
        return true;
    }
    focusable
        && [
            UIA_EditControlTypeId.0,
            UIA_DocumentControlTypeId.0,
            UIA_PaneControlTypeId.0,
        ]
        .contains(&ctype.0)
}

/// The name slot of a line: `<unnamed>` flags the actionable elements
/// UIA never labelled (issue #26).
fn shown_name(name: &str) -> String {
    if name.is_empty() {
        String::from("<unnamed>")
    } else {
        format!("\"{name}\"")
    }
}

/// The element the dump hangs on, its one-line scope description, and
/// the HWND it was built from (`0` for the desktop root): `click`
/// re-walks snapshot paths from that same root. A `point` root climbs
/// to its top-level window so indexes match what `windows`/`click`
/// see.
#[allow(unsafe_code)]
unsafe fn scope_root(
    uia: &IUIAutomation,
    root: &ElementRoot,
) -> Result<(IUIAutomationElement, String, isize), String> {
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
                    hwnd as isize,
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
                let hwnd = top.CurrentNativeWindowHandle().map_or(0, |h| h.0 as isize);
                Ok((top, format!("point {x},{y} -> window \"{name}\""), hwnd))
            }
            ElementRoot::Screen => Ok((
                uia.GetRootElement().map_err(|e| e.to_string())?,
                "screen".to_owned(),
                0,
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
pub(super) fn clean(s: &str, max: usize) -> String {
    let s: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s,
    }
}

/// A short label for a UIA control type id.
pub(super) fn type_name(id: UIA_CONTROLTYPE_ID) -> &'static str {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_names_render_as_unnamed() {
        assert_eq!(shown_name(""), "<unnamed>");
        assert_eq!(shown_name("Send"), "\"Send\"");
        assert_eq!(shown_name("To"), "\"To\"");
    }

    #[test]
    fn offscreen_elements_stay_when_actionable_or_named() {
        // A pattern `click` can invoke keeps the element listed.
        assert!(listable_offscreen(true, false, UIA_GroupControlTypeId, ""));
        assert!(listable_offscreen(true, false, UIA_ButtonControlTypeId, ""));
        // A name alone is enough for an agent to act on it.
        assert!(listable_offscreen(
            false,
            false,
            UIA_GroupControlTypeId,
            "Send"
        ));
    }

    #[test]
    fn offscreen_focusable_text_surfaces_stay() {
        // Chromium's unnamed To-field style inputs: no pattern, no
        // name, still keyboard-focusable (issue #26).
        for ctype in [
            UIA_EditControlTypeId,
            UIA_DocumentControlTypeId,
            UIA_PaneControlTypeId,
        ] {
            assert!(listable_offscreen(false, true, ctype, ""));
        }
        // ...but only on the text-surface types.
        assert!(!listable_offscreen(false, true, UIA_GroupControlTypeId, ""));
        assert!(!listable_offscreen(
            false,
            true,
            UIA_ButtonControlTypeId,
            ""
        ));
    }

    #[test]
    fn offscreen_passive_anonymous_boxes_drop() {
        assert!(!listable_offscreen(
            false,
            false,
            UIA_GroupControlTypeId,
            ""
        ));
        assert!(!listable_offscreen(false, false, UIA_PaneControlTypeId, ""));
    }
}
