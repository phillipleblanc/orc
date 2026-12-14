//! Agents addressed by name: spawning and messaging them, wakes, their statuses, and the pull requests Orc watches.

use crate::config;
use crate::error::{OrcError, Result};
use crate::fail;
use crate::hosts;
use crate::runtime;
use crate::sessions;
use crate::util::{self, safe};
use crate::{emit, Args};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::time::{Duration, Instant};

const AGENT_HELP: &str = "orc agent spawn [codex|claude|pi|durable|agy] NAME [--project SELECTOR] [--host HOST] [--prompt-file FILE]
    [--model MODEL] [--effort LEVEL] [--mcp NAME[,NAME]] [--grant PATH] [--timeout-seconds SECONDS] [--json]
orc agent send NAME [--file FILE] [--when-idle] [--json]
orc agent list [--json]
orc agent status NAME [--json]
orc agent wait NAME [--timeout-seconds SECONDS] [--json]

An agent is a session, and its name is its identity. Spawn starts the agent (without one, the
default agent, as for orc new) in --project (or the current directory), waits until it is ready
and types the prompt exactly as given; without --prompt-file, a prompt piped on standard input
is used. Send types a message that begins with a line naming the sender. A working agent reads
it at its next step, after the tool call it is running; an idle agent starts a turn with it.
With --when-idle, the message waits until the agent is idle and starts a turn of its own.
Messages wait while the agent is at a permission prompt or dialog. In a group of hosts (orc host),
NAME@HOST names an agent on another host, and a name only one other host has reaches it; --host
starts the agent there, in its --project. A message to a host that is offline waits until it is
back. Wait returns once the agent
has finished working on everything sent to it. --mcp adds the servers of the project's
.mcp/NAME.json (an mcpServers file, as Claude's --mcp-config reads) to the agent's own; Codex,
Claude and Pi take them. --grant gives a sandboxed agent PATH as well as its project
(orc sandbox grant). orc close NAME ends an agent's session. A
durable agent is Orc's own experimental agent on pi-durable: it signs in with Pi's credentials
and keeps its conversation in SQLite.";

const AGENTS: [&str; 5] = ["codex", "claude", "pi", "durable", "agy"];

pub fn agent(arguments: Vec<String>) -> Result<i32> {
    if arguments.is_empty() || arguments == ["--help"] || arguments == ["help"] {
        println!("{AGENT_HELP}");
        return Ok(0);
    }
    let action = arguments[0].as_str();
    let allowed: &[&str] = match action {
        "spawn" => &["name", "project", "prompt-file", "model", "effort", "mcp", "timeout-seconds", "grant", "host"],
        "send" => &["file", "prompt-file"],
        "wait" => &["timeout-seconds"],
        "list" | "status" => &[],
        _ => fail!("Use `orc agent spawn|send|list|status|wait`. Run `orc agent --help` for details."),
    };
    let (mut positional, mut options, mut json, mut when_idle) = (Vec::new(), HashMap::<String, String>::new(), false, false);
    let mut index = 1;
    while index < arguments.len() {
        let value = &arguments[index];
        if value == "--json" {
            json = true;
        } else if value == "--when-idle" && action == "send" {
            when_idle = true;
        } else if let Some(key) = value.strip_prefix("--") {
            if !allowed.contains(&key) {
                fail!("Unknown option {value} for agent {action}.");
            }
            if options.contains_key(key) {
                fail!("Duplicate {value}.");
            }
            if index + 1 >= arguments.len() || arguments[index + 1].is_empty() {
                fail!("Missing value after {value}.");
            }
            options.insert(key.to_string(), arguments[index + 1].clone());
            index += 1;
        } else {
            positional.push(value.clone());
        }
        index += 1;
    }
    let mut kind: Option<String> = None;
    let mut name = options.get("name").cloned();
    match action {
        "spawn" => {
            if positional.first().is_some_and(|p| AGENTS.contains(&p.as_str())) {
                kind = Some(positional.remove(0));
            }
            if positional.len() > 1 {
                fail!("Choose codex, claude, pi, durable or agy, then the name.");
            }
            if let Some(given) = positional.first() {
                if name.is_some() {
                    fail!("Give the name once.");
                }
                name = Some(given.clone());
            }
            if name.is_none() {
                fail!("Usage: orc agent spawn [codex|claude|pi|durable|agy] NAME [--prompt-file FILE]");
            }
        }
        "list" => {
            if !positional.is_empty() {
                fail!("Usage: orc agent list [--json]");
            }
        }
        _ => {
            if positional.len() != 1 {
                fail!("Agent {action} takes one agent name.");
            }
            name = Some(positional[0].clone());
        }
    }
    if let Some(seconds) = options.get("timeout-seconds") {
        if !seconds.parse::<u64>().is_ok_and(|s| (1..=3600).contains(&s)) {
            fail!("--timeout-seconds must be an integer from 1 to 3600.");
        }
    }
    let timeout: u64 = options.get("timeout-seconds").and_then(|s| s.parse().ok()).unwrap_or(if action == "wait" { 600 } else { 120 });
    let name = name.unwrap_or_default();
    let (body, succeeded) = match action {
        "spawn" => {
            let kind = match kind {
                Some(kind) => kind,
                // A sandboxed agent can start only agents that run sandboxed.
                None if runtime::bridged() => "claude".into(),
                None => default_agent()?,
            };
            let mut params = json!({ "agent": kind, "name": name, "timeoutMs": timeout * 1000 });
            if let Some(host) = options.get("host") {
                // Another host resolves the project among its own; this folder means nothing there.
                let Some(project) = options.get("project") else { fail!("Name the project with --project to start an agent on {host}.") };
                params["host"] = json!(host);
                params["project"] = json!(project);
            } else if let Some(selector) = options.get("project") {
                if runtime::bridged() {
                    // A folder granted to the new agent may not be mounted here, so it can be named by its path.
                    if selector.starts_with('/') { params["cwd"] = json!(selector) } else { params["project"] = json!(selector) }
                } else {
                    let projects = sessions::projects()?;
                    params["project"] = json!(format!("id:{}", sessions::project(selector, &projects)?.id));
                }
            } else {
                params["cwd"] = json!(std::env::current_dir()?.to_string_lossy());
            }
            if let Some(prompt) = text(&options, false)? {
                params["prompt"] = json!(prompt);
            }
            for key in ["model", "effort"] {
                if let Some(value) = options.get(key) {
                    params[key] = json!(value);
                }
            }
            if let Some(mcp) = options.get("mcp") {
                params["mcp"] = json!(sessions::mcp_names(mcp));
            }
            if let Some(grant) = options.get("grant") {
                // A sandboxed agent mounts the folders granted to its name, so the grant comes first.
                hosts::call("sandbox.grant", json!({ "name": name, "path": sessions::absolute(grant).to_string_lossy() }), 15)?;
            }
            let prompted = params.get("prompt").is_some();
            let result = call("agent.spawn", params, timeout + 30)?;
            let delivered = result.get("delivered").and_then(Value::as_bool) == Some(true);
            (result, !prompted || delivered)
        }
        "send" => {
            let text = text(&options, true)?.unwrap_or_default();
            (call("agent.send", json!({ "to": name, "text": text, "whenIdle": when_idle }), 15)?, true)
        }
        "list" => (call("agent.list", json!({ "hosts": true }), 15)?, true),
        "status" => (call("agent.status", json!({ "name": name }), 15)?, true),
        _ => {
            let deadline = Instant::now() + Duration::from_secs(timeout);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now()).as_millis().max(1) as u64;
                let result = call("agent.wait", json!({ "name": name, "timeoutMs": remaining.min(25_000) }), 40)?;
                let done = result.get("done").and_then(Value::as_bool) == Some(true);
                if done || Instant::now() >= deadline {
                    break (result, done);
                }
            }
        }
    };
    if json {
        emit(&body);
    } else {
        println!("{}", describe(action, &name, &body));
    }
    Ok(if succeeded { 0 } else { 2 })
}

/// Requests act for the session running `orc`; in a group they reach the host the agent runs on.
fn call(method: &str, params: Value, timeout: u64) -> Result<Value> {
    hosts::call(method, params, timeout)
}

/// The agent spawn starts when none is given: the default session type, as for `orc new`, when it is an agent.
fn default_agent() -> Result<String> {
    let kind = config::load()?.default_session_type;
    if kind == "terminal" {
        fail!("The default session type is terminal, which is not an agent. Choose codex, claude, pi, durable or agy, or make an agent the default in Orc's Settings.");
    }
    Ok(kind)
}

/// Text from `--prompt-file`/`--file`, or from standard input when it is not a terminal.
fn text(options: &HashMap<String, String>, required: bool) -> Result<Option<String>> {
    let mut data = Vec::new();
    if let Some(path) = options.get("prompt-file").or_else(|| options.get("file")) {
        std::fs::File::open(path).map_err(|error| OrcError::new(format!("Cannot read {path}: {error}")))?.take(262_145).read_to_end(&mut data)?;
    } else if !util::isatty(0) {
        std::io::stdin().take(262_145).read_to_end(&mut data)?;
    } else if required {
        fail!("Give the message with --file FILE or on standard input.");
    } else {
        return Ok(None);
    }
    let text = String::from_utf8(data.clone()).ok().filter(|t| data.len() <= 262_144 && !t.contains('\0'));
    let Some(text) = text else { fail!("Text must be UTF-8, at most 256 KiB, without NUL bytes.") };
    if text.trim().is_empty() {
        if required {
            fail!("The message is empty.");
        }
        return Ok(None);
    }
    Ok(Some(text))
}

fn line(agent: &Value) -> String {
    let field = |key: &str| agent.get(key).and_then(Value::as_str).unwrap_or("?").to_string();
    let mut parts = vec![field("name"), field("agent"), field("state")];
    if let Some(host) = agent.get("host").and_then(Value::as_str) {
        parts.push(if agent.get("hostOnline").and_then(Value::as_bool) == Some(false) { format!("on {host}, offline") } else { format!("on {host}") });
    }
    if let Some(queued) = agent.get("queued").and_then(Value::as_i64).filter(|&q| q > 0) {
        parts.push(format!("{queued} queued"));
    }
    if let Some(parent) = agent.get("parent").and_then(Value::as_str) {
        parts.push(format!("from {parent}"));
    }
    if let Some(dialog) = agent.get("dialog").and_then(Value::as_str) {
        parts.push(format!("waiting at: {dialog}"));
    }
    parts.join("  ")
}

fn describe(action: &str, name: &str, body: &Value) -> String {
    match action {
        "list" => {
            let agents = body.get("agents").and_then(Value::as_array).cloned().unwrap_or_default();
            if agents.is_empty() { "No agents.".into() } else { agents.iter().map(line).collect::<Vec<_>>().join("\n") }
        }
        "spawn" => {
            let suffix = match body.get("delivered") {
                None => "",
                Some(delivered) if delivered.as_bool() == Some(true) => "\nPrompt delivered.",
                Some(_) => "\nPrompt queued; the agent is not ready yet.",
            };
            line(body) + suffix
        }
        "send" => {
            if body.get("queued").and_then(Value::as_bool) == Some(true) {
                if let Some(host) = body.get("host").and_then(Value::as_str) {
                    return format!("{host} is offline; the message waits and goes to {name} when {host} is back.");
                }
            }
            line(body) + if body.get("delivered").and_then(Value::as_bool) == Some(true) { "\nMessage sent." } else { "\nMessage queued." }
        }
        "wait" => line(body) + if body.get("done").and_then(Value::as_bool) == Some(true) { "" } else { "\nTimed out before the agent finished." },
        _ => {
            let mut text = line(body);
            if let Some(message) = body.get("lastAssistantMessage").and_then(Value::as_str) {
                text += &format!("\n\n{message}");
            }
            text
        }
    }
}

const WAKE_HELP: &str = "orc wake DURATION [MESSAGE]     After DURATION, such as 90s, 30m or 1h30m
orc wake pid PID [MESSAGE]      When process PID exits
orc wake SCRIPT [MESSAGE]       Run SCRIPT in the background now; wake when it exits
orc wake list [--json]
orc wake cancel ID [--json]     ID may be the first characters of a wake's id

A wake sends the agent session that set it a message beginning with [from wake], as orc agent
send does: a working agent reads it at its next step. A timer's message defaults to \"continue\".
A process or script wake adds the exit status, and a script wake adds the end of the script's
output. SCRIPT runs in the current directory with the session's environment, with bash when it
is not executable. Wakes survive runtime restarts; ending the session removes its wakes and
stops their scripts.";

/// Milliseconds in a duration such as `90s`, `30m`, `1h30m` or `1.5d`, which may not exceed 365 days.
pub fn milliseconds(text: &str) -> Option<u64> {
    let text = text.to_lowercase();
    let mut rest = text.as_str();
    let mut total = 0.0f64;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        let amount = &rest[..digits];
        let valid = !amount.is_empty() && amount.chars().next().unwrap().is_ascii_digit() && amount.matches('.').count() <= 1 && !amount.ends_with('.');
        if !valid {
            return None;
        }
        let amount: f64 = amount.parse().ok()?;
        rest = &rest[digits..];
        let (unit, scale) = if rest.starts_with("ms") { (2, 1.0) } else if rest.starts_with('s') { (1, 1000.0) } else if rest.starts_with('m') { (1, 60_000.0) } else if rest.starts_with('h') { (1, 3_600_000.0) } else if rest.starts_with('d') { (1, 86_400_000.0) } else { return None };
        total += amount * scale;
        rest = &rest[unit..];
    }
    (total > 0.0 && total <= 365.0 * 86_400_000.0).then(|| total.ceil() as u64)
}

pub fn wake(arguments: Vec<String>) -> Result<i32> {
    if arguments.is_empty() || arguments == ["--help"] || arguments == ["help"] {
        println!("{WAKE_HELP}");
        return Ok(0);
    }
    let words: Vec<String> = arguments.iter().filter(|w| *w != "--json").cloned().collect();
    let json = words.len() != arguments.len();
    let Some(first) = words.first().cloned() else { fail!("Usage: orc wake DURATION|pid PID|SCRIPT [MESSAGE]. Run `orc wake --help` for details.") };
    if !runtime::bridged() && std::env::var("ORC_SESSION_NAME").map_or(true, |n| n.is_empty()) {
        fail!("orc wake works only inside an Orc agent session, which it wakes.");
    }
    let message = words.iter().skip(if first == "pid" { 2 } else { 1 }).cloned().collect::<Vec<_>>().join(" ");
    let (method, params, action) = match first.as_str() {
        "list" => {
            if words.len() != 1 {
                fail!("Usage: orc wake list [--json]");
            }
            ("wake.list", json!({}), "list")
        }
        "cancel" => {
            if words.len() != 2 || words[1].is_empty() {
                fail!("Usage: orc wake cancel ID [--json]");
            }
            ("wake.cancel", json!({ "id": words[1] }), "cancel")
        }
        "pid" => {
            let Some(pid) = words.get(1).and_then(|w| w.parse::<i64>().ok()).filter(|&p| p > 0) else { fail!("Usage: orc wake pid PID [MESSAGE]") };
            ("wake.create", json!({ "kind": "pid", "pid": pid, "message": message }), "create")
        }
        _ => match milliseconds(&first) {
            Some(delay) => ("wake.create", json!({ "kind": "timer", "delayMs": delay, "message": message }), "create"),
            None => {
                let path = sessions::absolute(&first);
                if !path.is_file() {
                    fail!("'{first}' is not a duration (such as 90s, 30m or 1h30m), `pid PID`, or a script file.");
                }
                let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
                ("wake.create", json!({ "kind": "script", "script": path.to_string_lossy(), "cwd": cwd, "message": message }), "create")
            }
        },
    };
    let result = runtime::call(method, params, 15)?;
    if json {
        emit(&result);
    } else {
        println!("{}", describe_wake(action, &result));
    }
    Ok(0)
}

fn describe_wake(action: &str, body: &Value) -> String {
    let line = |wake: &Value| {
        let mut parts = vec![wake.get("id").and_then(Value::as_str).unwrap_or("?").chars().take(8).collect::<String>(), condition(wake)];
        if let Some(message) = wake.get("message").and_then(Value::as_str).filter(|m| !m.is_empty()) {
            parts.push(message.lines().collect::<Vec<_>>().join(" "));
        }
        parts.join("  ")
    };
    match action {
        "list" => {
            let wakes = body.get("wakes").and_then(Value::as_array).cloned().unwrap_or_default();
            if wakes.is_empty() { "No wakes.".into() } else { wakes.iter().map(line).collect::<Vec<_>>().join("\n") }
        }
        "create" => format!("Wake {}", line(body)),
        _ => format!("Cancelled {}", line(body)),
    }
}

fn condition(wake: &Value) -> String {
    match wake.get("kind").and_then(Value::as_str) {
        Some("timer") => {
            let due = wake.get("dueAt").and_then(Value::as_f64).unwrap_or(0.0);
            let seconds = (due - util::now_ms()) / 1000.0;
            let format = if seconds < 86_400.0 { "%-I:%M %p" } else { "%-m/%-d/%y, %-I:%M %p" };
            format!("in {} ({})", duration(seconds), util::local_time(due, format))
        }
        Some("pid") => format!("when pid {} exits ({})", wake.get("pid").and_then(Value::as_i64).unwrap_or(0), wake.get("command").and_then(Value::as_str).unwrap_or("?")),
        Some("script") => format!("when {} exits", wake.get("script").and_then(Value::as_str).unwrap_or("?")),
        _ => "?".into(),
    }
}

fn duration(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u64;
    let parts = [(total / 86_400, "d"), (total % 86_400 / 3600, "h"), (total % 3600 / 60, "m"), (total % 60, "s")];
    let shown: Vec<String> = parts.iter().skip_while(|p| p.0 == 0).take(2).filter(|p| p.0 > 0).map(|(n, unit)| format!("{n}{unit}")).collect();
    if shown.is_empty() { "0s".into() } else { shown.join("") }
}

pub fn brief(mut options: Args, json: bool) -> Result<()> {
    if options.flag("--model") {
        if let Some(host) = options.value("--host")? {
            hosts::use_remote(&host)?;
        }
        if options.len() > 1 || options.first().is_some_and(|w| w.starts_with("--")) {
            fail!("Usage: orc brief --model [PROVIDER/MODEL] [--host HOST] [--json]");
        }
        let chosen = options.first().map(str::to_string);
        let result = match &chosen {
            Some(model) => hosts::call("brief.configure", json!({ "model": model }), 30)?,
            None => hosts::call("brief.settings", json!({}), 30)?,
        };
        if json {
            emit(&result);
            return Ok(());
        }
        let place = hosts::current_remote().map(|host| format!(" on {}", safe(&host))).unwrap_or_default();
        let model = result.get("model").and_then(Value::as_str);
        match model {
            Some(model) => println!("Statuses{place} are written with {}.", safe(model)),
            None => println!("No status model is chosen{place}, so no statuses are written."),
        }
        if result.get("evaluating").and_then(Value::as_bool) == Some(true) {
            println!("Orc is checking it on sample statuses; `orc brief --eval` waits for the result.");
        } else if let Some(evaluation) = result.get("evaluation").filter(|e| e.is_object()) {
            println!(
                "It passed {} of {} status checks.",
                evaluation.get("passed").and_then(Value::as_i64).unwrap_or(0),
                evaluation.get("total").and_then(Value::as_i64).unwrap_or(0)
            );
        }
        if chosen.is_none() {
            let models = result.get("models").and_then(Value::as_array).cloned().unwrap_or_default();
            if models.is_empty() {
                println!("Pi{place} offers no models; sign in with `pi /login` or add a provider to Pi's models.json.");
            } else {
                println!("Pi{place} offers:");
                for candidate in models {
                    let name = candidate.get("model").and_then(Value::as_str).unwrap_or("");
                    println!("{} {}", if Some(name) == model { "*" } else { " " }, safe(name));
                }
            }
        }
        return Ok(());
    }
    if options.flag("--eval") {
        if options.len() > 1 || options.first().is_some_and(|w| w.starts_with("--")) {
            fail!("Usage: orc brief --eval [PROVIDER/MODEL] [--json]");
        }
        let mut params = json!({ "wait": true });
        if let Some(model) = options.first() {
            params["model"] = json!(model);
        }
        // Each case is a brief or two, which takes a model a minute or more.
        let result = runtime::call("brief.evaluate", params, 1800)?;
        let Some(record) = result.get("evaluation") else { fail!("The runtime returned no evaluation.") };
        if json { emit(record) } else { println!("{}", evaluation_text(record)) }
        return Ok(());
    }
    let add = options.value("--add-pr")?;
    let remove = options.value("--remove-pr")?;
    let clear = options.flag("--clear-needs-you");
    if add.is_some() || remove.is_some() || clear {
        if !options.one() {
            fail!("Usage: orc brief NAME [--add-pr URL] [--remove-pr URL] [--clear-needs-you] [--json]");
        }
        let name = options.words[0].clone();
        let mut result = json!({});
        if let Some(url) = add {
            let message = runtime::call("pr.watch", json!({ "name": name, "url": url }), 15)?.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            if !json { println!("{}", safe(&message)) }
            result["added"] = json!(message);
        }
        if let Some(url) = remove {
            let removed = runtime::call("pr.unwatch", json!({ "name": name, "url": url }), 15)?.get("removed").and_then(Value::as_bool) == Some(true);
            result["removed"] = json!(removed);
            if !json {
                println!("{} {} {}, and its status won't link it again.", safe(&name), if removed { "no longer watches" } else { "does not watch" }, safe(&url));
            }
        }
        if clear {
            let record = find_brief(&name)?;
            match record.pointer("/brief/needsYou").and_then(Value::as_str) {
                Some(question) => {
                    // Marked read: later statuses don't ask it again.
                    runtime::call("brief.dismiss", json!({ "name": name, "question": question }), 15)?;
                    result["cleared"] = json!(question);
                    if !json { println!("Cleared from {}'s status: {}", safe(&name), safe(question)) }
                }
                None => {
                    result["cleared"] = Value::Null;
                    if !json { println!("Nothing in {}'s status needs you.", safe(&name)) }
                }
            }
        }
        if json { emit(&result) }
        return Ok(());
    }
    let refresh = options.flag("--refresh");
    if !options.one() {
        fail!("Usage: orc brief NAME [--refresh] [--json]");
    }
    let name = options.words[0].clone();
    // Writing a brief takes a model a minute or more on a long transcript.
    let record = if refresh { runtime::call("brief.refresh", json!({ "name": name, "wait": true }), 360)? } else { find_brief(&name)? };
    if json { emit(&record) } else { println!("{}", brief_text(&record)) }
    Ok(())
}

/// The status of the agent `selector` names: `NAME@HOST`, a name this host has, or a name only one other host of its
/// group has.
fn find_brief(selector: &str) -> Result<Value> {
    let result = runtime::call("brief.list", json!({ "hosts": true }), 15)?;
    let own = result.get("host").and_then(Value::as_str);
    let briefs = result.get("briefs").and_then(Value::as_array).cloned().unwrap_or_default();
    // Outside a group, rows carry no host and are all this host's.
    let host_of = |brief: &Value| brief.get("host").and_then(Value::as_str).or(own).map(str::to_string);
    let named = |name: &str| briefs.iter().filter(|b| b.get("name").and_then(Value::as_str) == Some(name)).cloned().collect::<Vec<_>>();
    if let Some((name, host)) = selector.rsplit_once('@').filter(|(name, _)| !name.is_empty()) {
        if let Some(found) = named(name).into_iter().find(|b| host_of(b).as_deref() == Some(host)) {
            return Ok(found);
        }
    }
    let found = named(selector);
    if let Some(mine) = found.iter().find(|b| host_of(b).as_deref() == own) {
        return Ok(mine.clone());
    }
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(OrcError::coded("not_found", format!("{selector} is not a running agent session. Run `orc agent list` for their names."))),
        several => {
            let names: Vec<String> = several.iter().filter_map(|b| host_of(b).map(|host| format!("{selector}@{host}"))).collect();
            Err(OrcError::coded("ambiguous", format!("{selector} runs on more than one host; name one of {}.", names.join(", "))))
        }
    }
}

/// The brief as plain text.
fn brief_text(record: &Value) -> String {
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    let list = |value: &Value, key: &str| -> Vec<String> { value.get(key).and_then(Value::as_array).map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default() };
    let generating = record.get("generating").and_then(Value::as_bool) == Some(true);
    let error = text(record, "error");
    let age = record.get("generatedAt").and_then(Value::as_f64).map(util::relative);
    let mut lines = vec![[text(record, "name"), age, text(record, "model")].into_iter().flatten().collect::<Vec<_>>().join(" · ")];
    let Some(brief) = record.get("brief").filter(|b| b.is_object()) else {
        lines.push(if generating { "Writing the first status…".into() } else { "No status yet.".into() });
        if let Some(error) = error {
            lines.push(format!("Last attempt failed: {error}"));
        }
        return lines.join("\n");
    };
    lines.push(String::new());
    lines.push(format!("Goal: {}", text(brief, "goal").unwrap_or_default()));
    let progress = list(brief, "progress");
    if !progress.is_empty() {
        lines.push("Progress:".into());
        lines.extend(progress.iter().map(|p| format!("  - {p}")));
    }
    lines.push(format!("Right now: {}", text(brief, "now").unwrap_or_default()));
    let next = list(brief, "next");
    if !next.is_empty() {
        lines.push("Next:".into());
        lines.extend(next.iter().enumerate().map(|(i, n)| format!("  {}. {n}", i + 1)));
    }
    if let Some(needs) = text(brief, "needsYou") {
        lines.push(format!("Needs you: {needs}"));
    }
    if generating {
        lines.push("\nWriting a newer status…".into());
    }
    if let Some(error) = error {
        lines.push(format!("\nThe latest attempt failed: {error}"));
    }
    lines.join("\n")
}

fn evaluation_text(record: &Value) -> String {
    let mut lines = vec![format!(
        "{}: passed {} of {} status checks",
        record.get("model").and_then(Value::as_str).unwrap_or("?"),
        record.get("passed").and_then(Value::as_i64).unwrap_or(0),
        record.get("total").and_then(Value::as_i64).unwrap_or(0)
    )];
    for result in record.get("results").and_then(Value::as_array).cloned().unwrap_or_default() {
        let passed = result.get("passed").and_then(Value::as_bool) == Some(true);
        let seconds = result.get("ms").and_then(Value::as_f64).unwrap_or(0.0) / 1000.0;
        lines.push(format!("{} {} ({seconds:.1}s)", if passed { "✓" } else { "✗" }, result.get("title").and_then(Value::as_str).unwrap_or("")));
        for failure in result.get("failures").and_then(Value::as_array).cloned().unwrap_or_default() {
            lines.push(format!("    {}", failure.as_str().unwrap_or("")));
        }
    }
    lines.join("\n")
}

pub fn pr(options: Args, json: bool) -> Result<()> {
    let words = &options.words;
    if let Some(action) = words.first().filter(|a| *a == "watch" || *a == "unwatch") {
        if words.len() != 3 {
            fail!("Usage: orc pr {action} NAME URL [--json]");
        }
        let result = runtime::call(&format!("pr.{action}"), json!({ "name": words[1], "url": words[2] }), 15)?;
        if json {
            emit(&result);
        } else if action == "watch" {
            println!("{}", result.get("message").and_then(Value::as_str).unwrap_or(""));
        } else {
            let removed = result.get("removed").and_then(Value::as_bool) == Some(true);
            println!("{} {} {}, and its status won't link it again.", safe(&words[1]), if removed { "no longer watches" } else { "does not watch" }, safe(&words[2]));
        }
        return Ok(());
    }
    if words.len() > 1 || words.first().is_some_and(|w| w.starts_with("--")) {
        fail!("Usage: orc pr [NAME] [--json]");
    }
    let result = runtime::call("pr.list", if words.is_empty() { json!({}) } else { json!({ "name": words[0] }) }, 15)?;
    let agents = result.get("agents").and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(name) = words.first() {
        if !agents.contains_key(name) {
            fail!("{name} is not a running agent session. Run `orc agent list` for their names.");
        }
    }
    if json {
        emit(&result);
        return Ok(());
    }
    let mut watched: Vec<(&String, &Vec<Value>)> = agents.iter().filter_map(|(name, prs)| prs.as_array().filter(|l| !l.is_empty()).map(|l| (name, l))).collect();
    watched.sort_by(|a, b| a.0.cmp(b.0));
    if watched.is_empty() {
        println!("No pull requests are watched{}.", words.first().map(|n| format!(" for {}", safe(n))).unwrap_or_default());
    }
    for (name, pull_requests) in watched {
        println!("{}", safe(name));
        for pr in pull_requests {
            println!(
                "  {}#{}\t{}\t{}",
                pr.get("repo").and_then(Value::as_str).unwrap_or(""),
                pr.get("number").and_then(Value::as_i64).unwrap_or(0),
                summary(pr),
                pr.get("url").and_then(Value::as_str).unwrap_or("")
            );
            for check in pr.get("handedOver").and_then(Value::as_array).cloned().unwrap_or_default() {
                println!("    {} failed again after the agent was told twice; choose in Orc whether to ignore it", safe(check.as_str().unwrap_or("")));
            }
        }
    }
    Ok(())
}

/// A pull request's state in a few words: what stands in its way, or that its checks run or pass, and whether it is in
/// the merge queue. Ignored checks are left out.
fn summary(pr: &Value) -> String {
    if pr.get("checkedAt").map_or(true, Value::is_null) {
        return pr.get("error").and_then(Value::as_str).unwrap_or("not checked yet").to_string();
    }
    let failing: Vec<&str> = pr.get("failing").and_then(Value::as_array).map(|l| l.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let copilot = pr.get("copilot").and_then(Value::as_i64).unwrap_or(0);
    let pending = pr.get("pending").and_then(Value::as_i64).unwrap_or(0);
    let mut parts = Vec::new();
    if pr.get("conflict").and_then(Value::as_bool) == Some(true) {
        parts.push("conflict".to_string());
    }
    match failing.len() {
        0 => {}
        1 => parts.push(format!("{} failed", failing[0])),
        n => parts.push(format!("{n} checks failed")),
    }
    if copilot > 0 {
        parts.push(format!("{copilot} Copilot comment{}", if copilot == 1 { "" } else { "s" }));
    }
    if parts.is_empty() {
        parts.push(if pending > 0 { format!("{pending} check{} running", if pending == 1 { "" } else { "s" }) } else { "checks pass".into() });
    }
    if pr.get("mergeQueuePosition").is_some_and(|p| !p.is_null()) {
        parts.push("in merge queue".into());
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(milliseconds("90s"), Some(90_000));
        assert_eq!(milliseconds("1h30m"), Some(5_400_000));
        assert_eq!(milliseconds("1.5d"), Some(129_600_000));
        assert_eq!(milliseconds("250ms"), Some(250));
        assert_eq!(milliseconds("0s"), None);
        assert_eq!(milliseconds("366d"), None);
        assert_eq!(milliseconds("script.sh"), None);
        assert_eq!(milliseconds("5"), None);
        assert_eq!(duration(3725.0), "1h2m");
        assert_eq!(duration(0.0), "0s");
    }
}
