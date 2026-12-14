//! Orc's settings in `config.json`: the default session type and project for new sessions.

use crate::error::{OrcError, Result};
use crate::paths;
use serde_json::{Map, Value};
use std::path::PathBuf;

pub const TYPES: [&str; 6] = ["codex", "claude", "pi", "durable", "agy", "terminal"];

/// The command a session type runs; none for a terminal.
pub fn type_command(kind: &str) -> Option<String> {
    match kind {
        "codex" => Some("codex --no-daemon".into()),
        "terminal" => None,
        other => Some(other.into()),
    }
}

pub struct Configuration {
    pub default_session_type: String,
    pub default_project: String,
}

fn file() -> PathBuf {
    paths::config_dir().join("config.json")
}

pub fn load() -> Result<Configuration> {
    let path = file();
    let Ok(data) = std::fs::read(&path) else {
        return Ok(Configuration { default_session_type: "codex".into(), default_project: String::new() });
    };
    let invalid = |detail: &str| {
        OrcError::new(format!(
            "Cannot read {}. Use a JSON object with defaultSessionType set to codex, claude, pi, durable, agy, or terminal, and defaultProject set to a non-empty project name, absolute path, path:PATH, or id:ID. {detail}",
            path.display()
        ))
    };
    let value: Value = serde_json::from_slice(&data).map_err(|error| invalid(&error.to_string()))?;
    let object = value.as_object().ok_or_else(|| invalid("It is not an object."))?;
    let default_session_type = match object.get("defaultSessionType") {
        None | Some(Value::Null) => "codex".to_string(),
        Some(Value::String(kind)) if TYPES.contains(&kind.as_str()) => kind.clone(),
        Some(_) => return Err(invalid("defaultSessionType is not a session type.")),
    };
    let default_project = match object.get("defaultProject") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(project)) if !project.trim().is_empty() => project.clone(),
        Some(_) => return Err(invalid("defaultProject must be a non-empty project selector.")),
    };
    Ok(Configuration { default_session_type, default_project })
}

/// Sets the default project selector, or removes it with None. Other settings are kept; an invalid file is reported,
/// not overwritten.
pub fn set_default_project(selector: Option<&str>) -> Result<()> {
    load()?;
    let path = file();
    let mut settings: Map<String, Value> = match std::fs::read(&path) {
        Ok(data) => serde_json::from_slice::<Value>(&data)?.as_object().cloned().unwrap_or_default(),
        Err(_) => Map::new(),
    };
    match selector {
        Some(selector) => settings.insert("defaultProject".into(), Value::String(selector.into())),
        None => settings.remove("defaultProject"),
    };
    std::fs::create_dir_all(paths::config_dir())?;
    crate::pairing::write_private(&path, serde_json::to_string_pretty(&Value::Object(settings))?.as_bytes())
        .map_err(|_| OrcError::new(format!("Cannot save the settings in {}.", path.display())))
}
