//! The Rex tab a command runs in, as Rex's own CLI describes it.

use serde_json::{json, Value};
use std::path::Path;

pub struct RexTab {
    pub session: String,
    pub window: String,
    pub label: String,
    pub server: Option<String>,
}

/// Rex's `rex` command: the one a Rex terminal names in REX_BIN_DIR, else the first on PATH.
pub fn command() -> Option<String> {
    let mut directories: Vec<String> = std::env::var("REX_BIN_DIR").ok().into_iter().collect();
    directories.extend(std::env::var("PATH").unwrap_or_default().split(':').map(str::to_string));
    directories.into_iter().map(|dir| format!("{dir}/rex")).find(|path| path.starts_with('/') && executable(Path::new(path)))
}

fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

impl RexTab {
    /// The tab this process runs in, or None outside a Rex terminal or when Rex does not answer.
    pub fn current() -> Option<RexTab> {
        std::env::var_os("REX_BLOCK")?;
        let rex = command()?;
        let server = std::env::var("REX_SERVER").ok();
        let mut arguments = vec!["--autostart=false".to_string(), "--timeout".into(), "3s".into()];
        if let Some(server) = &server {
            arguments.extend(["-S".to_string(), server.clone()]);
        }
        arguments.extend(["window".to_string(), "inspect".into(), "--json".into()]);
        let output = std::process::Command::new(rex)
            .args(arguments)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let object: Value = serde_json::from_slice(&output.stdout).ok()?;
        Some(RexTab {
            session: object.get("session_id")?.as_str()?.to_string(),
            window: object.get("window_id")?.as_str()?.to_string(),
            label: object.get("label").and_then(Value::as_str).unwrap_or_default().to_string(),
            server,
        })
    }

    /// The name someone gave the tab, or None for Rex's own (`Window` and eight hex digits).
    pub fn name(&self) -> Option<String> {
        let trimmed = self.label.trim();
        let generated = trimmed.len() == 15 && trimmed.starts_with("Window ") && trimmed[7..].chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
        (!trimmed.is_empty() && !generated).then(|| trimmed.to_string())
    }

    pub fn parameters(&self) -> Value {
        json!({ "session": self.session, "window": self.window, "server": self.server })
    }
}
