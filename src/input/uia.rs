//! UI Automation fast path for background actions.
//!
//! Where [`super::postmsg`] synthesizes `WM_*` messages, UI Automation
//! asks the control to perform its semantic action: `Invoke` on a
//! button, `Toggle` on a checkbox. That is both more reliable (the
//! provider decides how the activation happens) and works on
//! applications that ignore posted input.
//!
//! Only [`activate_at`] exists for now: it resolves the element at a
//! virtual-screen point, verifies it belongs to the expected top-level
//! window (an occluded point must never reach into a different app),
//! then tries `Invoke` and `Toggle`. `false` means "no UIA path" and
//! the caller falls back to posted messages - a failed `Invoke` is not
//! reported because the message path is the honest retry.
//!
//! UIA runs on the caller's thread; COM is initialized once per thread
//! and the automation object is created per call. Both are cheap
//! relative to the action itself and keep no state between actions.

use windows::Win32::Foundation::POINT as WIN_POINT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationSelectionItemPattern,
    IUIAutomationTogglePattern, TreeScope_Children, TreeScope_Element,
    UIA_BoundingRectanglePropertyId, UIA_CustomControlTypeId, UIA_InvokePatternId,
    UIA_LegacyIAccessiblePatternId, UIA_SelectionItemPatternId, UIA_TogglePatternId,
};
use windows::core::Interface;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor};

/// Try to activate the UI element under `screen` through UIA
/// (`Invoke`, then `Toggle`, then `Select`, then the legacy
/// `DoDefaultAction`, climbing to ancestors when the hit element is a
/// passive child like a label). `screen` is hit-tested against the
/// whole desktop: the topmost element wins.
///
/// Returns `true` only when a pattern call succeeded. Every other
/// outcome - UIA unavailable, no element at the point, element in a
/// different top-level window, no actionable pattern, rejected call -
/// returns `false` so the caller falls back to posted messages.
#[allow(unsafe_code)]
pub fn activate_at(screen: POINT, root: HWND) -> bool {
    automation()
        .and_then(|automation| {
            let hit = unsafe {
                automation.ElementFromPoint(WIN_POINT {
                    x: screen.x,
                    y: screen.y,
                })?
            };
            invoke_at(&automation, hit, root)
        })
        .is_ok_and(|activated| activated)
}

/// Activate a snapshot element directly (an `element` click): no
/// hit-test at all, so overlay windows, degenerate ancestor bounds and
/// Chromium's flattened web nodes cannot redirect it. `root` is the
/// owning top-level window the caller already resolved.
#[allow(unsafe_code)]
pub fn activate_element(el: &IUIAutomationElement, root: HWND) -> bool {
    automation()
        .and_then(|automation| invoke_at(&automation, el.clone(), root))
        .is_ok_and(|activated| activated)
}

/// Re-walk an `elements` snapshot path: `scope_hwnd` is the HWND the
/// dump rooted at (`null` = the desktop element) and `path` the
/// child-index chain to the element. `None` when UIA is unavailable or
/// the tree shifted under the snapshot.
#[allow(unsafe_code)]
pub fn element_at_path(scope_hwnd: HWND, path: &[i32]) -> Option<IUIAutomationElement> {
    unsafe {
        let automation = automation().ok()?;
        let cond = automation.ControlViewCondition().ok()?;
        let mut cur = if scope_hwnd.is_null() {
            automation.GetRootElement().ok()?
        } else {
            automation
                .ElementFromHandle(windows::Win32::Foundation::HWND(scope_hwnd))
                .ok()?
        };
        for &i in path {
            let kids = cur.FindAll(TreeScope_Children, &cond).ok()?;
            cur = kids.GetElement(i).ok()?;
        }
        Some(cur)
    }
}

/// The top-level window an element belongs to: climbs until an
/// ancestor carries a native window handle and resolves its root -
/// needed when no `window` id is known (point/screen `elements` dumps).
#[allow(unsafe_code)]
pub fn native_root(el: &windows::Win32::UI::Accessibility::IUIAutomationElement) -> Option<HWND> {
    unsafe {
        let automation = automation().ok()?;
        let walker = automation.ControlViewWalker().ok()?;
        let mut cur = el.clone();
        for _ in 0..HANDLE_CLIMB {
            if let Ok(native) = cur.CurrentNativeWindowHandle()
                && !native.0.is_null()
            {
                let root = GetAncestor(native.0 as HWND, GA_ROOT);
                if !root.is_null() {
                    return Some(root);
                }
            }
            cur = walker.GetParentElement(&cur).ok()?;
        }
        None
    }
}

/// The `elements`-style `type "name"` label of the topmost element at
/// `screen`, or `None` when UIA is unavailable, nothing is there, or the
/// hit belongs to a different top-level window than `root`. Reporting
/// it in a click result lets an agent notice immediately when a stale
/// coordinate landed on the wrong control (issue #23).
#[allow(unsafe_code)]
pub fn name_at(screen: POINT, root: HWND) -> Option<String> {
    unsafe {
        let automation = automation().ok()?;
        let hit = automation
            .ElementFromPoint(WIN_POINT {
                x: screen.x,
                y: screen.y,
            })
            .ok()?;
        // Same-window proof as `invoke_at`: climb to the ancestor
        // carrying a native window handle and compare top-level roots.
        let walker = automation.ControlViewWalker().ok()?;
        let mut cur = hit.clone();
        let mut found: HWND = std::ptr::null_mut();
        for _ in 0..HANDLE_CLIMB {
            if let Ok(native) = cur.CurrentNativeWindowHandle()
                && !native.0.is_null()
            {
                found = GetAncestor(native.0 as HWND, GA_ROOT);
                break;
            }
            cur = walker.GetParentElement(&cur).ok()?;
        }
        if found.is_null() || found != root {
            return None;
        }
        let role =
            super::elements::type_name(hit.CurrentControlType().unwrap_or(UIA_CustomControlTypeId));
        let name = super::elements::clean(
            &hit.CurrentName().map(|b| b.to_string()).unwrap_or_default(),
            80,
        );
        Some(format!("{role} \"{name}\""))
    }
}

/// Same as [`activate_at`], but the element is resolved by descending
/// `root`'s own UIA tree instead of a screen hit-test: the right
/// choice for a `Target::Window` click, whose point may be covered by
/// another window - including this app's own armed indicator - without
/// changing which control the user meant (issue #15).
#[allow(unsafe_code)]
pub fn activate_in(screen: POINT, root: HWND) -> bool {
    automation()
        .and_then(|automation| {
            let hit = deepest_at(&automation, root, screen)?;
            invoke_at(&automation, hit, root)
        })
        .is_ok_and(|activated| activated)
}

/// How far up the control view [`invoke_at`] may climb for an
/// actionable pattern: the real control is the hit element or a few
/// ancestors up (an icon or label inside the button).
const CLIMB: usize = 8;

/// How far up [`invoke_at`] may climb for a native window handle:
/// Chromium's web content sits a dozen levels below the element that
/// owns the HWND, and only that ancestor resolves a top-level window.
const HANDLE_CLIMB: usize = 24;

/// Bound on the point descent inside a window's tree.
const DESCENT: usize = 24;

/// The deepest descendant of `root`'s element whose bounding rectangle
/// contains `screen` - the window's own hit-test, independent of
/// z-order occlusion. The last containing child wins, approximating
/// topmost under document order.
#[allow(unsafe_code)]
fn deepest_at(
    automation: &IUIAutomation,
    root: HWND,
    screen: POINT,
) -> windows::core::Result<IUIAutomationElement> {
    unsafe {
        let root_el = automation.ElementFromHandle(windows::Win32::Foundation::HWND(root))?;
        let cond = automation.ControlViewCondition()?;
        let req = automation.CreateCacheRequest()?;
        req.SetTreeScope(TreeScope_Element)?;
        req.AddProperty(UIA_BoundingRectanglePropertyId)?;
        let mut cur = root_el;
        for _ in 0..DESCENT {
            let mut next = None;
            if let Ok(kids) = cur.FindAllBuildCache(TreeScope_Children, &cond, &req) {
                let n = kids.Length().unwrap_or(0);
                for i in 0..n {
                    if let Ok(kid) = kids.GetElement(i)
                        && let Ok(r) = kid.CachedBoundingRectangle()
                        && r.left <= screen.x
                        && screen.x < r.right
                        && r.top <= screen.y
                        && screen.y < r.bottom
                    {
                        next = Some(kid);
                    }
                }
            }
            match next {
                Some(kid) => cur = kid,
                None => break,
            }
        }
        Ok(cur)
    }
}

/// Element `hit` of `root`'s window: `Invoke` when exposed, else
/// `Toggle`, else `Select`, else the legacy `DoDefaultAction` - on the
/// element itself or a near ancestor, because the hit node is often an
/// icon or text inside the real button (issue #15). The element's
/// native window must resolve to `root`'s top-level window: activating
/// a control of a different app would be worse than posting nothing.
#[allow(unsafe_code)]
fn invoke_at(
    automation: &IUIAutomation,
    hit: IUIAutomationElement,
    root: HWND,
) -> windows::core::Result<bool> {
    unsafe {
        let walker = automation.ControlViewWalker()?;

        // The hit element's own HWND is often null (Chromium exposes web
        // content without a per-node window): climb until an ancestor
        // carries one before the top-level window check.
        let mut found_root: HWND = std::ptr::null_mut();
        let mut inner: HWND = std::ptr::null_mut();
        {
            let mut cur = hit.clone();
            for _ in 0..HANDLE_CLIMB {
                if let Ok(native) = cur.CurrentNativeWindowHandle()
                    && !native.0.is_null()
                {
                    inner = native.0 as HWND;
                    found_root = GetAncestor(inner, GA_ROOT);
                    break;
                }
                cur = match walker.GetParentElement(&cur) {
                    Ok(parent) => parent,
                    Err(_) => break,
                };
            }
        }
        if found_root.is_null() || found_root != root {
            return Ok(false);
        }

        // On the hidden agent desktop a container's legacy default action
        // "succeeds" without doing anything and nothing on screen shows
        // it: stay inside the hit control's own window there, so a
        // control without a pattern falls back to posted messages (which
        // also give it the keyboard focus).
        let same_window_only = crate::agentdesk::active();
        let mut cur = hit;
        for _ in 0..CLIMB {
            if same_window_only
                && let Ok(native) = cur.CurrentNativeWindowHandle()
                && !native.0.is_null()
                && !std::ptr::eq(native.0 as HWND, inner)
            {
                break;
            }
            if let Ok(pattern) = cur
                .GetCurrentPattern(UIA_InvokePatternId)
                .and_then(|unknown| unknown.cast::<IUIAutomationInvokePattern>())
            {
                pattern.Invoke()?;
                return Ok(true);
            }
            if let Ok(pattern) = cur
                .GetCurrentPattern(UIA_TogglePatternId)
                .and_then(|unknown| unknown.cast::<IUIAutomationTogglePattern>())
            {
                pattern.Toggle()?;
                return Ok(true);
            }
            if let Ok(pattern) = cur
                .GetCurrentPattern(UIA_SelectionItemPatternId)
                .and_then(|unknown| unknown.cast::<IUIAutomationSelectionItemPattern>())
            {
                pattern.Select()?;
                return Ok(true);
            }
            // The legacy MSAA default action answers S_OK on plain Win32
            // edits and custom controls without doing anything; on the
            // agent desktop the posted click is the reliable path.
            if !same_window_only
                && let Ok(pattern) = cur
                    .GetCurrentPattern(UIA_LegacyIAccessiblePatternId)
                    .and_then(|unknown| unknown.cast::<IUIAutomationLegacyIAccessiblePattern>())
            {
                pattern.DoDefaultAction()?;
                return Ok(true);
            }
            cur = match walker.GetParentElement(&cur) {
                Ok(parent) => parent,
                Err(_) => break,
            };
        }
        Ok(false)
    }
}

/// COM init (once per thread) plus a fresh `IUIAutomation`.
#[allow(unsafe_code)]
pub(super) fn automation() -> windows::core::Result<IUIAutomation> {
    unsafe {
        // Best effort: RPC_E_CHANGED_MODE means the thread already runs
        // a single-threaded apartment UIA can still marshal through.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
    }
}
