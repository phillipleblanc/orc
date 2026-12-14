//! This runtime's group of hosts, Rex sync, sandboxes, Claude's session-name hook, and MCP servers carried into a
//! sandboxed agent's machine.

use crate::commands::since_text;
use crate::error::{OrcError, Result};
use crate::fail;
use crate::rex;
use crate::runtime;
use crate::sessions;
use crate::util::safe;
use crate::{emit, Args};
use serde_json::{json, Value};
use std::io::{Read, Write};

pub fn host(mut options: Args, json: bool) -> Result<()> {
    if runtime::bridged() {
        fail!("orc host is for a host's own runtime, not a sandboxed agent's machine.");
    }
    let action = if options.len() == 0 { "list".to_string() } else { options.words.remove(0) };
    if let Some(result) = crate::enroll::host(&action, &mut options, json) {
        return result;
    }
    match action.as_str() {
        "list" => {
            if options.len() != 0 {
                fail!("Usage: orc host list [--json]");
            }
            let result = runtime::call("host.list", json!({}), 15)?;
            if json { emit(&result) } else { println!("{}", host_list_text(&result)) }
        }
        "invite" => {
            let address = options.value("--address")?;
            let (Some(address), true) = (address, options.len() == 1) else { fail!("Usage: orc host invite NAME --address ADDRESS [--json]") };
            let name = options.words[0].clone();
            let result = runtime::call("host.invite", json!({ "name": name, "address": address }), 15)?;
            if json {
                emit(&result);
            } else {
                println!("{}", result.get("link").and_then(Value::as_str).unwrap_or(""));
                eprintln!("On {}, run: orc host join LINK --name {}. The link gives full control of this host's sessions; keep it private.", safe(&name), safe(&name));
            }
        }
        "join" => {
            let name = options.value("--name")?;
            let (Some(name), true) = (name, options.len() <= 1) else {
                fail!("Usage: orc host join [LINK] --name NAME [--json]  (the link may come on standard input)")
            };
            let link = match options.words.first() {
                Some(link) => link.clone(),
                None => {
                    let mut text = String::new();
                    std::io::stdin().read_to_string(&mut text)?;
                    text.trim().to_string()
                }
            };
            let result = runtime::call("host.join", json!({ "link": link, "name": name }), 30)?;
            if json { emit(&result) } else { println!("{}", host_list_text(&result)) }
        }
        "name" => {
            if options.len() != 1 {
                fail!("Usage: orc host name NAME [--json]");
            }
            let result = runtime::call("host.rename", json!({ "name": options.words[0] }), 15)?;
            if json { emit(&result) } else { println!("{}", host_list_text(&result)) }
        }
        "commands" => {
            let result = match options.len() {
                0 => runtime::call("exec.settings", json!({}), 15)?,
                2 => runtime::call("exec.configure", json!({ "host": options.words[0], "policy": options.words[1] }), 15)?,
                _ => fail!("Usage: orc host commands [HOST allowed|ask|off] [--json]"),
            };
            if json { emit(&result) } else { println!("{}", host_commands_text(&result)) }
        }
        "approve" | "deny" => {
            if options.len() != 1 {
                fail!("Usage: orc host {action} ID [--json]");
            }
            let result = runtime::call("exec.approve", json!({ "id": options.words[0], "allow": action == "approve" }), 15)?;
            if json {
                emit(&result);
            } else if action == "approve" {
                println!("Approved. It runs once if asked again within the hour.");
            } else {
                println!("Refused.");
            }
        }
        _ => fail!("Usage: orc host [list|add|update|remove|check|invite|join|name|commands|approve|deny]"),
    }
    Ok(())
}

/// What other hosts may start here, what waits for the owner's approval, and what they started, from `exec.settings`.
fn host_commands_text(result: &Value) -> String {
    let list = |key: &str| result.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
    let text = |value: &Value, key: &str| safe(value.get(key).and_then(Value::as_str).unwrap_or(""));
    let asker = |value: &Value| match value.get("session").and_then(Value::as_str) {
        Some(session) => format!("{} · {}", text(value, "from"), safe(session)),
        None => text(value, "from"),
    };
    let mut lines = vec!["What other hosts may start here (allowed, ask each time, or off):".to_string()];
    let hosts = list("hosts");
    if hosts.is_empty() {
        lines.push("  no other hosts".into());
    }
    lines.extend(hosts.iter().map(|host| format!("  {}\t{}", text(host, "name"), text(host, "policy"))));
    let approvals = list("approvals");
    if !approvals.is_empty() {
        lines.push("Waiting for approval (orc host approve|deny ID):".into());
        lines.extend(approvals.iter().map(|approval| {
            let state = if approval.get("approved").and_then(Value::as_bool) == Some(true) { "approved, not run yet" } else { "waiting" };
            format!("  {}\t{}\t{}\t{state}", text(approval, "id"), asker(approval), text(approval, "summary"))
        }));
    }
    let log = list("log");
    if !log.is_empty() {
        lines.push("Recent:".into());
        lines.extend(log.iter().take(20).map(|entry| {
            let at = entry.get("at").and_then(Value::as_f64).map(since_text).unwrap_or_default();
            format!("  {at}\t{}\t{}\t{}", asker(entry), text(entry, "summary"), text(entry, "result"))
        }));
    }
    lines.join("\n")
}

/// This runtime's place in its group and the hosts it knows, from `host.list`.
fn host_list_text(result: &Value) -> String {
    let name = safe(result.get("name").and_then(Value::as_str).unwrap_or("?"));
    match result.get("role").and_then(Value::as_str) {
        Some("member") => {
            let primary = safe(result.get("primary").and_then(Value::as_str).unwrap_or("its primary"));
            let connected = if result.get("connected").and_then(Value::as_bool) == Some(true) { "connected" } else { "not connected" };
            let mut lines = vec![format!("{name}: a member of {primary}'s group, {connected}")];
            if let Some(error) = result.get("error").and_then(Value::as_str) {
                lines.push(format!("  {}", safe(error)));
            }
            lines.extend(host_lines(result));
            lines.join("\n")
        }
        Some("primary") => std::iter::once(format!("{name}: the primary of a group")).chain(host_lines(result)).collect::<Vec<_>>().join("\n"),
        _ => format!("{name} is not in a group. On the primary, orc host invite NAME --address ADDRESS gives a link to join it with."),
    }
}

fn host_lines(result: &Value) -> Vec<String> {
    let mut lines: Vec<String> = result
        .get("hosts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|host| {
            let state = if host.get("online").and_then(Value::as_bool) == Some(true) {
                "online".to_string()
            } else {
                format!("offline{}", host.get("lastSeenAt").and_then(Value::as_f64).map(|at| format!(", seen {}", since_text(at))).unwrap_or_default())
            };
            format!(
                "  {}\t{}\t{state}\t{} sessions{}",
                safe(host.get("name").and_then(Value::as_str).unwrap_or("?")),
                host.get("role").and_then(Value::as_str).unwrap_or(""),
                host.get("sessions").and_then(Value::as_i64).unwrap_or(0),
                host.get("version").and_then(Value::as_str).map(|version| format!("\tOrc {}", safe(version))).unwrap_or_default()
            )
        })
        .collect();
    let queued = result.get("queued").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    if queued > 0 {
        lines.push(format!("  {queued} message{} waiting for hosts that are offline", if queued == 1 { "" } else { "s" }));
    }
    lines
}

pub fn rex(mut options: Args, json: bool) -> Result<()> {
    let action = if options.len() > 0 { Some(options.words.remove(0)) } else { None };
    if options.len() != 0 || !matches!(action.as_deref(), None | Some("start" | "stop" | "clear")) {
        fail!("Usage: orc rex [start | stop | clear] [--json]");
    }
    let count = |value: Option<&Value>, noun: &str| {
        let n = value.and_then(Value::as_i64).unwrap_or(0);
        format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
    };
    let strings = |value: &Value, key: &str| -> Vec<String> { value.get(key).and_then(Value::as_array).map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default() };
    match action.as_deref() {
        Some("start") => {
            let Some(rex) = rex::command() else { fail!("Run `orc rex start` in a Rex terminal, or put Rex's `rex` command on your PATH.") };
            let result = runtime::call(
                "orc.rex.start",
                json!({ "rex": rex, "server": std::env::var("REX_SERVER").ok(), "orc": runtime::current_executable().to_string_lossy(), "config": std::env::var("ORC_CONFIG_DIR").ok() }),
                120,
            )?;
            if json {
                emit(&result);
            } else {
                println!(
                    "Rex shows {} in {}, one per project with a tab for each session. Orc keeps them in sync until `orc rex stop`.",
                    count(result.get("sessions"), "Orc session"),
                    count(result.get("projects"), "Rex session")
                );
                for error in strings(&result, "errors") {
                    println!("Not synced: {}", safe(&error));
                }
            }
        }
        Some("stop") => {
            let result = runtime::call("orc.rex.stop", json!({}), 15)?;
            if json {
                emit(&result);
            } else if result.get("stopped").and_then(Value::as_bool) == Some(true) {
                println!("Orc no longer syncs sessions to Rex. Its Rex sessions stay; `orc rex clear` removes them.");
            } else {
                println!("Orc was not syncing sessions to Rex.");
            }
        }
        Some("clear") => {
            let result = runtime::call("orc.rex.clear", json!({}), 120)?;
            if json {
                emit(&result);
            } else {
                let closed = strings(&result, "closed").len() as i64;
                let removed = strings(&result, "removed").len() as i64;
                println!("Closed {} and removed {}.", count(Some(&json!(closed)), "tab"), count(Some(&json!(removed)), "Rex session"));
                for name in strings(&result, "kept") {
                    println!("Kept {}: other tabs are open in it.", safe(&name));
                }
                for error in strings(&result, "errors") {
                    println!("Not removed: {}", safe(&error));
                }
            }
        }
        _ => {
            let result = runtime::call("orc.rex.status", json!({}), 15)?;
            let number = |key: &str| result.get(key).and_then(Value::as_i64).unwrap_or(0);
            if json {
                emit(&result);
            } else if result.get("syncing").and_then(Value::as_bool) == Some(true) {
                println!("Orc keeps {} in sync with Rex. `orc rex stop` stops.", count(result.get("sessions"), "session"));
                if let Some(error) = result.get("lastError").and_then(Value::as_str) {
                    println!("Last sync: {}", safe(error));
                }
            } else if number("sessions") + number("projects") > 0 {
                println!("Orc stopped syncing sessions to Rex; the Rex sessions it made remain. `orc rex clear` removes them, `orc rex start` resumes.");
            } else {
                println!("Orc is not syncing sessions to Rex. Run `orc rex start` in a Rex terminal.");
            }
        }
    }
    Ok(())
}

/// `orc sandbox`: the machines sandboxed agents run in, and the folders granted to agent names.
pub fn sandbox(options: Args, json: bool) -> Result<i32> {
    let mut words = options.words;
    let action = if words.is_empty() { "list".to_string() } else { words.remove(0) };
    match action.as_str() {
        "list" => {
            if !words.is_empty() {
                fail!("Usage: orc sandbox [list] [--json]");
            }
            let result = runtime::call("sandbox.list", json!({}), 15)?;
            if json {
                emit(&result);
                return Ok(0);
            }
            let sessions = result.get("sessions").and_then(Value::as_array).cloned().unwrap_or_default();
            if sessions.is_empty() {
                println!("No sandboxed agents are running.");
            }
            for session in sessions {
                let field = |key: &str| session.get(key).and_then(Value::as_str).unwrap_or("?").to_string();
                println!("{}\t{}\t{}", safe(&field("name")), field("state"), field("machine"));
                for folder in session.get("folders").and_then(Value::as_array).cloned().unwrap_or_default() {
                    println!("  {}", safe(folder.as_str().unwrap_or("")));
                }
            }
        }
        "grant" | "revoke" => {
            let now = words.iter().any(|w| w == "--now");
            words.retain(|w| w != "--now");
            if words.len() != 2 || (action == "grant" && now) {
                fail!("Usage: orc sandbox grant NAME PATH | orc sandbox revoke NAME PATH [--now]");
            }
            let path = sessions::absolute(&words[1]).to_string_lossy().into_owned();
            let result = runtime::call(&format!("sandbox.{action}"), json!({ "name": words[0], "path": path, "now": now }), 900)?;
            if json {
                emit(&result);
                return Ok(0);
            }
            if action == "grant" {
                let when = match result.get("relaunch").and_then(Value::as_str) {
                    Some("when idle") => "It restarts with it when it is next idle.",
                    Some("none") => "It already has it.",
                    Some("at start") => "It gets it when it starts.",
                    _ => "",
                };
                println!("Granted {} to {}. {when}", safe(&path), safe(&words[0]));
            } else {
                let relaunched = result.get("relaunched").and_then(Value::as_bool) == Some(true);
                println!("Took {} back from {}{}.", safe(&path), safe(&words[0]), if relaunched { "; it restarted without it" } else { "" });
            }
        }
        "template" => {
            if !words.is_empty() {
                fail!("Usage: orc sandbox template [--json]");
            }
            let result = runtime::call("sandbox.template", json!({}), 7200)?;
            if json {
                emit(&result);
            } else {
                println!(
                    "Built the template {} in {} s.",
                    safe(result.get("template").and_then(Value::as_str).unwrap_or("")),
                    result.get("seconds").and_then(Value::as_i64).unwrap_or(0)
                );
            }
        }
        "exec" => {
            let usage = "Usage: orc sandbox exec --grant PATH [--grant PATH]... [--cwd PATH] -- COMMAND...";
            let (mut grants, mut cwd) = (Vec::new(), None);
            while let Some(first) = words.first().cloned() {
                if first == "--" {
                    break;
                }
                if words.len() < 2 || (first != "--grant" && first != "--cwd") {
                    fail!("{usage}");
                }
                let path = sessions::absolute(&words[1]).to_string_lossy().into_owned();
                if first == "--grant" { grants.push(path) } else { cwd = Some(path) }
                words.drain(..2);
            }
            if words.first().map(String::as_str) != Some("--") || words.len() < 2 || grants.is_empty() {
                fail!("{usage}");
            }
            let mut params = json!({ "grants": grants, "argv": words[1..] });
            if let Some(cwd) = cwd {
                params["cwd"] = json!(cwd);
            }
            let result = runtime::call("sandbox.exec", params, 3600)?;
            if json {
                emit(&result);
                return Ok(0);
            }
            let _ = std::io::stdout().write_all(result.get("stdout").and_then(Value::as_str).unwrap_or("").as_bytes());
            let _ = std::io::stderr().write_all(result.get("stderr").and_then(Value::as_str).unwrap_or("").as_bytes());
            let code = result.get("code").and_then(Value::as_i64).unwrap_or(1);
            return Ok(code as i32);
        }
        _ => fail!("Use `orc sandbox [list] | grant NAME PATH | revoke NAME PATH [--now] | template | exec --grant PATH -- COMMAND`."),
    }
    Ok(0)
}

/// Claude's documented hook response: the Orc session's name as Claude's session title.
pub fn hook(arguments: Vec<String>) -> Result<i32> {
    if arguments != ["claude-session-name"] {
        fail!("Usage: orc hook claude-session-name");
    }
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let request: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    let name = std::env::var("ORC_SESSION_NAME").ok().filter(|n| !n.is_empty());
    let event = request.get("hook_event_name").and_then(Value::as_str);
    let source = request.get("source").and_then(Value::as_str);
    let titled = match event {
        Some("UserPromptSubmit") => true,
        Some("SessionStart") => matches!(source, Some("startup" | "resume" | "fork")),
        _ => false,
    };
    let response = match name {
        Some(name) if titled && request.get("agent_id").is_none() => json!({ "hookSpecificOutput": { "hookEventName": event, "sessionTitle": name } }),
        _ => json!({}),
    };
    println!("{response}");
    Ok(0)
}

/// Carries an MCP server's standard streams into a sandboxed agent's machine: the server runs on the Mac.
pub fn mcp(arguments: Vec<String>) -> Result<i32> {
    if arguments.len() != 1 {
        fail!("Usage: orc mcp NAME");
    }
    if !runtime::bridged() {
        fail!("orc mcp carries MCP servers into sandboxed agents' machines; agents here run theirs directly.");
    }
    let stream = std::os::unix::net::UnixStream::connect(runtime::BRIDGE)
        .map_err(|error| OrcError::new(format!("cannot reach Orc through {}: {error}", runtime::BRIDGE)))?;
    (&stream).write_all(format!("{}\n", json!({ "mcp": arguments[0] })).as_bytes())?;
    let upstream = stream.try_clone()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut &upstream);
        let _ = upstream.shutdown(std::net::Shutdown::Write);
    });
    let mut stdout = std::io::stdout();
    let mut buffer = [0u8; 65536];
    let mut reader = &stream;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                stdout.write_all(&buffer[..count])?;
                stdout.flush()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    Ok(0)
}
