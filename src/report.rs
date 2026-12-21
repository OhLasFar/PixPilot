//! `report_bug`: a GitHub issue prepared (never sent) for the agent.
//!
//! Adapted from `PixTray`'s `agent/report.rs` (GPL-3.0-or-later). Same
//! contract: the tool returns a title and an English `Markdown` body plus
//! the `gh` command and the prefilled issue URL; the agent shows the
//! report to the user and only files it with their OK. `PixPilot` sends
//! nothing itself. Free text is masked for the user's home folder.

#![allow(clippy::format_push_string)]

use serde_json::{Value, json};

/// The GitHub repo issues land on.
const REPO: &str = "OhLasFar/pixpilot";

/// Build the prepared-report payload or a `(code, message)` error.
pub fn build(
    client_name: &str,
    client_version: &str,
    args: &Value,
) -> Result<Value, (String, String)> {
    let text = |k: &str, max: usize| -> String {
        args.get(k)
            .and_then(Value::as_str)
            .map(|s| s.chars().take(max).collect::<String>())
            .unwrap_or_default()
    };
    let title = text("title", 120);
    let what = text("what_happened", 4000);
    if title.trim().is_empty() || what.trim().is_empty() {
        return Err((
            "INVALID_ARGUMENT".to_string(),
            "title and what_happened are required (in English)".to_string(),
        ));
    }
    // Who wrote the report: the maintainers tighten the rules per agent
    // and model when one misbehaves.
    let agent = text("agent", 64);
    let model = text("model", 64);
    if agent.trim().is_empty() || model.trim().is_empty() {
        return Err((
            "INVALID_ARGUMENT".to_string(),
            "agent and model are required: your product name (e.g. Claude Code, Devin, Cursor) and the exact model id you run on".to_string(),
        ));
    }
    let home = user_home();
    let clean = |s: &str| -> String { mask_home(s, home.as_ref()) };
    let tick = |s: &str| clean(s).replace('`', "'");
    let mut body = String::new();
    body.push_str(&format!("### What happened\n\n{}\n\n", clean(&what)));
    let tool = text("tool", 64);
    let error = text("error", 2000);
    if !tool.is_empty() || !error.is_empty() {
        body.push_str(&format!(
            "### Error\n\n- tool: `{}`\n- error: `{}`\n\n",
            clean(&tool),
            clean(&error).replace('`', "'")
        ));
    }
    body.push_str(&format!(
        "### Reported by\n\n- agent: `{}`\n- model: `{}`\n- MCP client: `{}`{}\n\n",
        tick(&agent),
        tick(&model),
        client_name.replace('`', "'"),
        if client_version.is_empty() {
            String::new()
        } else {
            format!(" `{}`", client_version.replace('`', "'"))
        }
    ));
    body.push_str(&format!(
        "### Environment\n\n- PixPilot {}\n- {}\n\n",
        env!("CARGO_PKG_VERSION"),
        os_version(),
    ));
    body.push_str(
        "\n_Prepared by PixPilot's `report_bug` tool and reviewed by the user before filing._\n",
    );
    let full_title = format!("[agent: {}] {}", tick(&agent), clean(&title));
    let q = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    let url = format!(
        "https://github.com/{REPO}/issues/new?labels=bug,from-agent&title={}&body={}",
        q(&full_title),
        q(&format!(
            "{}\n\n(Full report: paste the text the agent shows you.)",
            clean(&what).chars().take(1500).collect::<String>()
        ))
    );
    let gh = format!(
        "gh issue create --repo {REPO} --label bug --title \"{}\" --body-file -",
        full_title.replace('"', "'")
    );
    Ok(json!({
        "repo": REPO,
        "title": full_title,
        "body": body,
        "labels": ["bug", "from-agent"],
        "gh_command": gh,
        "new_issue_url": url,
    }))
}

/// The system line of a bug report.
fn os_version() -> String {
    #[cfg(target_os = "windows")]
    {
        windows_version()
    }
    #[cfg(target_os = "macos")]
    {
        macos_version()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        linux_version()
    }
}

/// "macOS 15.2 (24C101)" from `sw_vers`.
#[cfg(target_os = "macos")]
fn macos_version() -> String {
    let get = |flag: &str| {
        std::process::Command::new("/usr/bin/sw_vers")
            .arg(flag)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default()
    };
    format!(
        "macOS {} ({})",
        get("-productVersion"),
        get("-buildVersion")
    )
}

/// `PRETTY_NAME` from `/etc/os-release` plus the session type.
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn linux_version() -> String {
    let name = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_owned())
        })
        .unwrap_or_else(|| std::env::consts::OS.to_owned());
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "x11".into());
    format!("{name} ({session})")
}

/// "Windows 11 24H2 (build 26200)" from the registry, without a console.
#[cfg(target_os = "windows")]
fn windows_version() -> String {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let Ok(o) = out else {
        return "Windows".into();
    };
    let txt = String::from_utf8_lossy(&o.stdout);
    let val = |k: &str| {
        txt.lines()
            .find(|l| l.split_whitespace().next() == Some(k))
            .and_then(|l| l.split_whitespace().nth(2).map(str::to_string))
    };
    let build: u32 = val("CurrentBuild")
        .and_then(|b| b.parse().ok())
        .unwrap_or(0);
    let name = if build >= 22_000 {
        "Windows 11"
    } else {
        "Windows 10"
    };
    format!(
        "{name} {} (build {build})",
        val("DisplayVersion").unwrap_or_default()
    )
}

/// The user's home folder and how a report names it instead.
fn user_home() -> Option<(String, &'static str)> {
    let (var, label) = if cfg!(windows) {
        ("USERPROFILE", "%USERPROFILE%")
    } else {
        ("HOME", "~")
    };
    let home = std::env::var_os(var)?.to_string_lossy().into_owned();
    Some((home, label))
}

/// Replace the home folder in `s` with its label, in both slash styles.
/// Only whole path parts match: `/home/al` leaves `/home/alice` alone.
/// A home of `/` (or empty) is ignored, it would mask every path.
fn mask_home(s: &str, home: Option<&(String, &str)>) -> String {
    let Some((home, label)) = home else {
        return s.to_string();
    };
    let home = home.trim_end_matches(['/', '\\']);
    if home.is_empty() {
        return s.to_string();
    }
    let mut out = s.to_string();
    for form in [home.to_string(), home.replace('\\', "/")] {
        let mut done = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(i) = rest.find(&form) {
            let after = &rest[i + form.len()..];
            let whole = after
                .chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '.')));
            done.push_str(&rest[..i]);
            done.push_str(if whole { label } else { &form });
            rest = after;
        }
        done.push_str(rest);
        out = done;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_requires_title_and_what() {
        let err = build("mcp", "1.0", &json!({})).unwrap_err();
        assert_eq!(err.0, "INVALID_ARGUMENT");
    }

    #[test]
    fn report_requires_agent_and_model() {
        let err = build(
            "mcp",
            "1.0",
            &json!({"title": "t", "what_happened": "w", "agent": "", "model": "m"}),
        )
        .unwrap_err();
        assert_eq!(err.0, "INVALID_ARGUMENT");
    }

    #[test]
    fn report_builds_a_masked_issue() {
        let out = build(
            "TestClient",
            "9.9",
            &json!({
                "title": "click lands on the wrong monitor",
                "what_happened": format!("move_mouse used {}/secret", user_home().map(|h| h.0).unwrap_or_default()),
                "agent": "Devin",
                "model": "swe-2",
            }),
        )
        .unwrap();
        assert_eq!(out["repo"], REPO);
        let body = out["body"].as_str().unwrap();
        assert!(body.contains("agent: `Devin`"));
        assert!(body.contains("PixPilot "));
        assert!(
            out["gh_command"]
                .as_str()
                .unwrap()
                .contains("gh issue create")
        );
        assert!(
            out["new_issue_url"]
                .as_str()
                .unwrap()
                .starts_with("https://github.com/")
        );
        if let Some((home, label)) = user_home()
            && !home.is_empty()
        {
            assert!(body.contains(label));
        }
    }

    #[test]
    fn only_whole_path_parts_match() {
        let home = ("/home/al/".to_string(), "~");
        assert_eq!(
            mask_home("/home/alice/x and /home/al/y", Some(&home)),
            "/home/alice/x and ~/y"
        );
    }
}
