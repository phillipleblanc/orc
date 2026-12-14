//! Sessions and projects as the runtime lists them, and the requests that change them.

use crate::error::{OrcError, Result};
use crate::fail;
use crate::hosts;
use crate::util;
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone)]
pub struct Session {
    pub handle: String,
    pub name: String,
    pub worktree_path: String,
    pub connected: bool,
    pub agent_identity: Option<String>,
    pub incarnation_id: Option<String>,
    pub host: Option<String>,
    pub host_online: Option<bool>,
    pub host_last_seen_at: Option<f64>,
    pub raw: Value,
}

impl Session {
    pub fn from(value: &Value) -> Session {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        let handle = text("handle").unwrap_or_default();
        let name = text("title").filter(|title| !title.is_empty()).unwrap_or_else(|| handle.clone());
        Session {
            name,
            worktree_path: text("worktreePath").unwrap_or_default(),
            connected: value.get("connected").and_then(Value::as_bool).unwrap_or(false),
            agent_identity: text("agentIdentity"),
            incarnation_id: text("incarnationId"),
            host: text("host"),
            host_online: value.get("hostOnline").and_then(Value::as_bool),
            host_last_seen_at: value.get("hostLastSeenAt").and_then(Value::as_f64),
            raw: value.clone(),
            handle,
        }
    }
}

pub struct Listing {
    pub terminals: Vec<Session>,
    pub truncated: bool,
}

/// This runtime's sessions, or with `hosts` every host's in its group.
pub fn list(all_hosts: bool) -> Result<Listing> {
    let params = if all_hosts { json!({ "limit": 10000, "hosts": true }) } else { json!({ "limit": 10000 }) };
    let result = hosts::call("terminal.list", params, 15)?;
    Ok(listing(&result))
}

pub fn listing(result: &Value) -> Listing {
    let terminals = result.get("terminals").and_then(Value::as_array).map(|list| list.iter().map(Session::from).collect()).unwrap_or_default();
    Listing { terminals, truncated: result.get("truncated").and_then(Value::as_bool).unwrap_or(false) }
}

/// A session by its handle, its name, or the start of its handle.
pub fn resolve<'a>(selector: &str, sessions: &'a [Session]) -> Result<&'a Session> {
    if let Some(exact) = sessions.iter().find(|s| s.handle == selector) {
        return Ok(exact);
    }
    let named: Vec<&Session> = sessions.iter().filter(|s| s.name == selector).collect();
    let matches = if named.is_empty() { sessions.iter().filter(|s| s.handle.starts_with(selector)).collect() } else { named };
    match matches.len() {
        1 => Ok(matches[0]),
        0 => fail!("No session named '{selector}'. Run `orc list`."),
        _ => fail!("Session name '{selector}' is ambiguous. Use a handle from `orc list`."),
    }
}

/// The runtime's rule for session names, which are also directory and file names.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.encode_utf16().count() <= 64
        && name.nfc().eq(name.chars())
        && name == name.trim()
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.chars().any(char::is_control)
}

pub fn validated_name(name: &str) -> Result<String> {
    let name = name.trim();
    if !is_valid_name(name) {
        fail!("Choose a session name of 1–64 characters without \"/\" or control characters, not starting with \".\".");
    }
    Ok(name.to_string())
}

#[derive(Debug, Clone)]
pub struct Project {
    pub id: String,
    pub path: String,
    pub name: String,
    pub raw: Value,
}

impl Project {
    fn from(value: &Value) -> Project {
        let path = value.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
        let name = value
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        Project { id: value.get("id").and_then(Value::as_str).unwrap_or_default().to_string(), path, name, raw: value.clone() }
    }
}

pub fn projects() -> Result<Vec<Project>> {
    let result = hosts::call("worktree.list", json!({ "limit": 10000 }), 15)?;
    Ok(result.get("worktrees").and_then(Value::as_array).map(|list| list.iter().map(Project::from).collect()).unwrap_or_default())
}

/// The projects a selector names: `id:` takes a project's id or its repository id (the part before `::`), `path:`
/// and an absolute path take its folder, and anything else its name or folder name.
pub fn matching<'a>(query: &str, projects: &'a [Project]) -> Vec<&'a Project> {
    projects
        .iter()
        .filter(|project| {
            if let Some(id) = query.strip_prefix("id:") {
                project.id == id || project.id.starts_with(&format!("{id}::"))
            } else if let Some(path) = query.strip_prefix("path:") {
                project.path == path
            } else if query.starts_with('/') {
                project.path == query
            } else {
                project.name == query || Path::new(&project.path).file_name().map(|n| n.to_string_lossy() == query).unwrap_or(false)
            }
        })
        .collect()
}

pub fn project<'a>(query: &str, projects: &'a [Project]) -> Result<&'a Project> {
    if query.is_empty() {
        fail!("Choose a project with --project SELECTOR, or register a default with `orc projects add PATH --default`.");
    }
    let matches = matching(query, projects);
    match matches.len() {
        1 => Ok(matches[0]),
        0 => fail!("Project '{query}' is not registered. Run `orc projects add PATH --default`, or use --project SELECTOR from `orc projects`."),
        _ => fail!("Multiple projects match '{query}'. Use --project id:ID or --project path:/absolute/path to choose one."),
    }
}

/// `path` made absolute against the current directory, without `.` and `..`.
pub fn absolute(path: &str) -> PathBuf {
    let joined = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path);
    let mut result = PathBuf::from("/");
    for component in joined.components() {
        match component {
            Component::ParentDir => { result.pop(); }
            Component::Normal(part) => result.push(part),
            _ => {}
        }
    }
    result
}

/// Registers a folder: on this host one that exists, with links resolved; another host checks its folders itself.
pub fn register_project(path: &str) -> Result<Project> {
    let mut folder = absolute(path);
    if hosts::current_remote().is_none() {
        folder = crate::paths::resolved(&folder);
        if !folder.is_dir() {
            fail!("Choose an existing project directory.");
        }
    }
    let result = hosts::call("repo.add", json!({ "path": folder.to_string_lossy() }), 60)?;
    let repo = result.get("repo").cloned().unwrap_or(Value::Null);
    if repo.get("id").and_then(Value::as_str).is_none() {
        fail!("The runtime accepted project registration but has not listed it yet. Check `orc projects` before trying again.");
    }
    Ok(Project::from(&repo))
}

/// A name for a new session: a short verb-noun pair no session has.
pub fn generated_name(taken: &[String]) -> Result<String> {
    const VERBS: [&str; 48] = [
        "bake", "beam", "bend", "bind", "bloom", "boost", "build", "carve", "chase", "cheer", "climb", "coast", "craft", "dance", "draw", "drift",
        "fetch", "find", "float", "forge", "glide", "glow", "grow", "guide", "hop", "hunt", "jump", "knit", "lift", "link", "march", "move",
        "paint", "plant", "play", "race", "ride", "rise", "roam", "roll", "sail", "seek", "shine", "skip", "soar", "spark", "spin", "swim",
    ];
    const NOUNS: [&str; 64] = [
        "ant", "ash", "bay", "bear", "bee", "bell", "bird", "boat", "book", "bull", "cave", "cloud", "coral", "crab", "crane", "creek",
        "crow", "cube", "deer", "dove", "drum", "duck", "dune", "eagle", "elm", "fern", "field", "fish", "flame", "fox", "frog", "frost",
        "gem", "goat", "gull", "hare", "hawk", "hill", "horse", "ibis", "jade", "jay", "kite", "lake", "lamb", "leaf", "lion", "lynx",
        "mink", "moon", "moose", "mouse", "oak", "orca", "otter", "owl", "panda", "pearl", "pine", "pond", "seal", "star", "wave", "wren",
    ];
    let reserved: std::collections::HashSet<String> = taken.iter().map(|name| name.to_lowercase()).collect();
    let free: Vec<String> = VERBS.iter().flat_map(|verb| NOUNS.iter().map(move |noun| format!("{verb}-{noun}"))).filter(|name| !reserved.contains(name)).collect();
    if free.is_empty() {
        fail!("All generated session names are in use. Choose a name with `orc new --name NAME`.");
    }
    let mut random = [0u8; 4];
    let _ = getrandom::getrandom(&mut random);
    Ok(free[u32::from_le_bytes(random) as usize % free.len()].clone())
}

/// Starts a session; returns its handle. With `rex_tab`, the Rex tab the session is about to be attached in, which
/// the runtime's Rex sync keeps as the session's tab.
pub fn create(name: &str, worktree: &str, command: Option<&str>, mcp: &[String], rex_tab: Option<&crate::rex::RexTab>) -> Result<String> {
    let mut params = json!({ "title": validated_name(name)?, "worktree": worktree, "clientMutationId": util::uuid() });
    if let Some(command) = command.filter(|c| !c.is_empty()) {
        params["command"] = json!(command);
    }
    if !mcp.is_empty() {
        params["mcp"] = json!(mcp);
    }
    if let Some(tab) = rex_tab {
        params["rexTab"] = tab.parameters();
    }
    let response = hosts::call("terminal.create", params, 60)?;
    response
        .pointer("/terminal/handle")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| OrcError::new("The runtime did not return the created session. Check `orc list` before retrying."))
}

/// Names given as `NAME[,NAME]`.
pub fn mcp_names(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// Agent sessions that ended in the last week and can resume their conversation.
pub fn closed_sessions() -> Result<Vec<Value>> {
    Ok(hosts::call("history.list", json!({}), 15)?.get("sessions").and_then(Value::as_array).cloned().unwrap_or_default())
}

pub struct Reopened {
    pub handle: String,
    pub name: String,
    pub already_open: bool,
}

/// Starts a closed agent session again, or opens a conversation, under its own name or `new_name`.
pub fn reopen(mut selector: Value, new_name: Option<&str>) -> Result<Reopened> {
    if let Some(name) = new_name {
        selector["as"] = json!(validated_name(name)?);
    }
    let result = hosts::call("history.reopen", selector, 60)?;
    let (Some(handle), Some(name)) = (result.get("handle").and_then(Value::as_str), result.get("name").and_then(Value::as_str)) else {
        fail!("The runtime did not return the reopened session. Check `orc list` before retrying.");
    };
    Ok(Reopened { handle: handle.into(), name: name.into(), already_open: result.get("alreadyOpen").and_then(Value::as_bool) == Some(true) })
}

/// Milliseconds since 1970 of an ISO 8601 time such as `2026-12-14T10:20:30.123Z`.
pub fn parse_timestamp(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let mut rest = &text[19..];
    let mut fraction = 0.0;
    if let Some(after) = rest.strip_prefix('.') {
        let digits = after.chars().take_while(char::is_ascii_digit).count();
        fraction = format!("0.{}", &after[..digits]).parse().ok()?;
        rest = &after[digits..];
    }
    let offset_minutes = match rest {
        "Z" => 0,
        zone if zone.len() == 6 => {
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            sign * (zone[1..3].parse::<i64>().ok()? * 60 + zone[4..6].parse::<i64>().ok()?)
        }
        _ => return None,
    };
    let (y, m) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset_minutes * 60;
    Some((seconds as f64 + fraction) * 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_resolve_by_handle_name_or_unique_handle_prefix() {
        let session = |handle: &str, title: &str| Session::from(&serde_json::json!({ "handle": handle, "title": title, "worktreeId": "w", "worktreePath": "/tmp", "connected": true, "writable": true }));
        let sessions = vec![session("term_a1", "Index work 한글"), session("term_b2", "review"), session("term_c3", "same"), session("term_d4", "same")];
        assert_eq!(resolve("Index work 한글", &sessions).unwrap().handle, "term_a1");
        assert_eq!(resolve("term_b2", &sessions).unwrap().name, "review");
        assert_eq!(resolve("term_b", &sessions).unwrap().name, "review");
        assert_eq!(resolve("term_c3", &sessions).unwrap().handle, "term_c3");
        assert!(resolve("term_", &sessions).unwrap_err().message.contains("ambiguous"));
        assert!(resolve("same", &sessions).unwrap_err().message.contains("ambiguous"));
        assert!(resolve("missing", &sessions).unwrap_err().message.contains("No session named"));
    }

    #[test]
    fn names_follow_the_runtime_rule() {
        assert!(is_valid_name("fix-bug"));
        assert!(!is_valid_name(".hidden"));
        assert!(!is_valid_name("a/b"));
        assert!(!is_valid_name(" padded"));
        assert!(!is_valid_name(&"x".repeat(65)));
        assert!(!is_valid_name("e\u{301}"));
    }

    #[test]
    fn parses_timestamps() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:01.500Z"), Some(1500.0));
        assert_eq!(parse_timestamp("2000-03-01T00:00:00Z"), Some(951_868_800_000.0));
        assert_eq!(parse_timestamp("2000-03-01T01:00:00+01:00"), Some(951_868_800_000.0));
    }

    #[test]
    fn selectors_choose_projects() {
        let projects = vec![
            Project { id: "r1::main".into(), path: "/work/orc".into(), name: "orc".into(), raw: Value::Null },
            Project { id: "r2".into(), path: "/work/other".into(), name: "Other".into(), raw: Value::Null },
        ];
        assert_eq!(matching("id:r1", &projects).len(), 1);
        assert_eq!(matching("/work/other", &projects)[0].id, "r2");
        assert_eq!(matching("path:/work/orc", &projects)[0].id, "r1::main");
        assert_eq!(matching("other", &projects).len(), 1);
        assert!(project("", &projects).is_err());
    }
}
