//! The hidden agent desktop is Windows-only for now: on Linux the agent
//! always works on the user's X11 screen.

const UNSUPPORTED: &str = "UNSUPPORTED_ON_PLATFORM: the agent desktop is not available on Linux yet; the agent works on your screen";

/// Never active on Linux.
#[must_use]
pub fn active() -> bool {
    false
}

/// Only `user` is accepted on Linux.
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

pub fn launch(_app: &str, _args: &[String]) -> Result<(u32, String), String> {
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
