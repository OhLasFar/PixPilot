//! The hidden agent desktop is Windows-only for now: on Linux and macOS
//! the agent always works on the user's screen.

const UNSUPPORTED: &str = "UNSUPPORTED_ON_PLATFORM: the agent desktop is only available on Windows for now; the agent works on your screen";

/// Never active outside Windows.
#[must_use]
pub fn active() -> bool {
    false
}

/// Only `user` is accepted outside Windows.
pub fn set_active(agent: bool) -> Result<(), String> {
    if agent {
        Err(UNSUPPORTED.to_owned())
    } else {
        Ok(())
    }
}

/// Run `f` inline (there is no agent desktop thread).
pub fn run<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    Ok(f())
}

/// Same contract as the Windows implementation; never produced here.
pub enum LaunchOutcome {
    /// An existing window was focused; no new process was started.
    Reused {
        /// Resolved executable path.
        exe: String,
        /// The reused window.
        window: crate::input::Window,
        /// Every eligible window on the target desktop.
        windows: Vec<crate::input::Window>,
        /// Why the foreground request did not take.
        note: Option<String>,
    },
    /// A new process was spawned.
    Started {
        /// The spawned process id.
        pid: u32,
        /// Resolved executable path.
        exe: String,
        /// A new window appeared in time.
        appeared: bool,
        /// Every eligible window on the target desktop.
        windows: Vec<crate::input::Window>,
    },
}

/// `launch_app` is only implemented on Windows for now.
pub fn launch_or_focus(
    _app: &str,
    _args: &[String],
    _reuse: bool,
) -> Result<LaunchOutcome, String> {
    Err(UNSUPPORTED.to_owned())
}

#[must_use]
pub fn window_pids() -> Vec<u32> {
    Vec::new()
}

pub fn screenshot_png() -> Result<Vec<u8>, String> {
    Err(UNSUPPORTED.to_owned())
}

#[must_use]
pub fn shown() -> bool {
    false
}

/// Nothing to switch back from.
pub fn show_user() {}
