//! The user's persistent settings: `config.json`, next to
//! `session.json` and `cursor.json` in the profile directory
//! ([`crate::session::session_dir`]). A missing or malformed file
//! means the defaults (everything off, fail closed).

use std::path::Path;

use serde::{Deserialize, Serialize};

/// The settings file name under the profile directory.
pub const CONFIG_FILE: &str = "config.json";

/// Persistent settings. Every field has a serde default so a partial
/// file still loads; unknown fields are ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// `true` lets every `PixPilot` process arm desktop consent itself
    /// at start: the agent acts without any manual **Agent control**
    /// step at all. The emergency stop invariant still applies (arming
    /// is refused while no interactive `PixPilot` holds it), and `stop` /
    /// Ctrl+Alt+F10 / `quit` still end consent for the run. Off by
    /// default.
    pub bypass_all: bool,
}

impl Config {
    /// Read `config.json` from the profile directory.
    #[must_use]
    pub fn load() -> Self {
        Self::load_from(&crate::session::session_dir().join(CONFIG_FILE))
    }

    /// Read an explicit path (tests, isolated profiles).
    #[must_use]
    pub fn load_from(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_or_malformed_file_means_defaults() {
        let dir = std::env::temp_dir()
            .join("pixpilot-config-test")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        assert_eq!(Config::load_from(&path), Config::default());
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(Config::load_from(&path), Config::default());
        assert!(!Config::load_from(&path).bypass_all);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bypass_all_reads_true_and_partial_files_parse() {
        let dir = std::env::temp_dir()
            .join("pixpilot-config-test")
            .join(format!("on-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"bypass_all":true}"#).unwrap();
        assert!(Config::load_from(&path).bypass_all);
        // Unknown fields are ignored; missing fields take defaults.
        std::fs::write(&path, r#"{"future_option":1}"#).unwrap();
        assert!(!Config::load_from(&path).bypass_all);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
