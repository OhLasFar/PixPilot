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
    CUIAutomation, IUIAutomation, IUIAutomationInvokePattern, IUIAutomationTogglePattern,
    UIA_InvokePatternId, UIA_TogglePatternId,
};
use windows::core::Interface;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor};

/// Try to activate the UI element at `screen` belonging to `root`
/// through UIA (`Invoke`, then `Toggle`).
///
/// Returns `true` only when a pattern call succeeded. Every other
/// outcome - UIA unavailable, no element at the point, element in a
/// different top-level window, no actionable pattern, rejected call -
/// returns `false` so the caller falls back to posted messages.
#[allow(unsafe_code)]
pub fn activate_at(screen: POINT, root: HWND) -> bool {
    automation()
        .and_then(|automation| invoke_at(&automation, screen, root))
        .is_ok_and(|activated| activated)
}

/// Element at `screen`: `Invoke` when exposed, else `Toggle`. The
/// element's native window must resolve to `root`'s top-level window -
/// a point on a `Target::Window` may be covered by another app, and
/// activating there would be worse than posting nothing.
#[allow(unsafe_code)]
fn invoke_at(automation: &IUIAutomation, screen: POINT, root: HWND) -> windows::core::Result<bool> {
    unsafe {
        let element = automation.ElementFromPoint(WIN_POINT {
            x: screen.x,
            y: screen.y,
        })?;
        let native = element.CurrentNativeWindowHandle()?;
        let native_root = GetAncestor(native.0 as HWND, GA_ROOT);
        if native_root.is_null() || native_root != root {
            return Ok(false);
        }
        if let Ok(pattern) = element
            .GetCurrentPattern(UIA_InvokePatternId)
            .and_then(|unknown| unknown.cast::<IUIAutomationInvokePattern>())
        {
            pattern.Invoke()?;
            return Ok(true);
        }
        if let Ok(pattern) = element
            .GetCurrentPattern(UIA_TogglePatternId)
            .and_then(|unknown| unknown.cast::<IUIAutomationTogglePattern>())
        {
            pattern.Toggle()?;
            return Ok(true);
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
