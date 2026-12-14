//! Running sessions: listing, projects, creating, attaching, history, closing, notifications and the runtime.

use crate::attach::{self, Options};
use crate::config;
use crate::error::Result;
use crate::fail;
use crate::herdr::{self, Herdr};
use crate::hosts;
use crate::input::AttachExit;
use crate::picker::{Picker, Selection};
use crate::rex::RexTab;
use crate::runtime;
use crate::sessions::{self, Session};
use crate::util::{isatty, safe, shell_quote};
use crate::{agents, devices, emit, misc, Args};
use serde_json::{json, Value};

pub fn run(args: Vec<String>) -> Result<i32> {
    let Some(command) = args.first().cloned().filter(|c| c != "--help" && c != "help") else {
        println!("{HELP}");
        return Ok(0);
    };
    let rest: Vec<String> = args[1..].to_vec();
    match command.as_str() {
        "agent" => return agents::agent(rest),
        "wake" => return agents::wake(rest),
        "hook" => return misc::hook(rest),
        "exec" => return crate::exec::exec(rest),
        "mcp" => return misc::mcp(rest),
        _ => {}
    }
    let mut options = Args { words: rest };
    let json = options.flag("--json");
    match command.as_str() {
        "list" | "ls" => list(options, json)?,
        "host" => misc::host(options, json)?,
        "projects" | "workspaces" => projects(options, json)?,
        "new" | "create" => new(options, json)?,
        "history" => history(options, json)?,
        "reopen" => reopen(options, json)?,
        "brief" => agents::brief(options, json)?,
        "pr" => agents::pr(options, json)?,
        "notify" => notify(options, json)?,
        "usage" => usage(options, json)?,
        "close" => close(options, json)?,
        "attach" => {
            if json {
                fail!("Usage: orc attach [NAME] [--read-only] [--no-reconnect], or orc attach NAME --host HOST");
            }
            return attach_command(options);
        }
        "pair-phone" => devices::pair_phone(options, json)?,
        "phones" => devices::phones(options, json)?,
        "pair-computer" => devices::pair_computer(options, json)?,
        "computers" => devices::computers(options, json)?,
        "rex" => misc::rex(options, json)?,
        "sandbox" => return misc::sandbox(options, json),
        "status" => {
            if options.len() != 0 {
                fail!("Usage: orc status [--json]");
            }
            let result = runtime::call("status.get", json!({}), 15)?;
            if json {
                emit(&result);
            } else {
                println!("The runtime is running ({}).", crate::paths::runtime_dir().display());
            }
        }
        other => fail!("Unknown command '{other}'. Run `orc --help`."),
    }
    Ok(0)
}

/// "2 hours ago" for a time in Unix milliseconds.
pub fn since_text(milliseconds: f64) -> String {
    crate::util::relative(milliseconds)
}

fn list(options: Args, json: bool) -> Result<()> {
    if options.len() != 0 {
        fail!("Usage: orc list [--json]");
    }
    let result = sessions::list(true)?;
    if json {
        emit(&Value::Array(result.terminals.iter().map(|s| s.raw.clone()).collect()));
    } else if result.terminals.iter().any(|s| s.host.is_some()) {
        println!("SESSION\tHOST\tSTATE\tPROJECT");
        for s in &result.terminals {
            let state = if s.host_online == Some(false) {
                let seen = s.host_last_seen_at.map(|at| format!(", seen {}", since_text(at))).unwrap_or_default();
                format!("{} offline{seen}", s.host.as_deref().unwrap_or("host"))
            } else if s.connected {
                "running".into()
            } else {
                "offline".into()
            };
            println!("{}\t{}\t{state}\t{}", safe(&s.name), safe(s.host.as_deref().unwrap_or("")), safe(&s.worktree_path));
        }
    } else {
        println!("SESSION\tSTATE\tPROJECT");
        for s in &result.terminals {
            println!("{}\t{}\t{}", safe(&s.name), if s.connected { "running" } else { "offline" }, safe(&s.worktree_path));
        }
        if result.truncated {
            eprintln!("Warning: the runtime returned a truncated session list.");
        }
    }
    Ok(())
}

fn projects(mut options: Args, json: bool) -> Result<()> {
    // Another host's projects.
    if let Some(host) = options.value("--host")? {
        hosts::use_remote(&host)?;
    }
    if options.first() == Some("add") {
        options.words.remove(0);
        let make_default = options.flag("--default");
        if !options.one() {
            fail!("Usage: orc projects add PATH [--default] [--host HOST] [--json]");
        }
        if make_default && hosts::current_remote().is_some() {
            fail!("The default project is this computer's; it cannot be another host's.");
        }
        let project = sessions::register_project(&options.words[0])?;
        if make_default {
            config::set_default_project(Some(&format!("id:{}", project.id)))?;
        }
        if json {
            emit(&project.raw);
        } else {
            println!("Registered {}{}.", safe(&project.name), if make_default { " as the default project" } else { "" });
        }
        return Ok(());
    }
    if options.first() == Some("remove") {
        options.words.remove(0);
        if !options.one() {
            fail!("Usage: orc projects remove SELECTOR [--json]");
        }
        let projects = sessions::projects()?;
        let matches = sessions::matching(&options.words[0], &projects);
        if matches.len() != 1 {
            if matches.is_empty() {
                fail!("No project matches '{}'. Run `orc projects` to list them.", options.words[0]);
            }
            fail!("Multiple projects match '{}'. Choose one with id:ID or path:/absolute/path.", options.words[0]);
        }
        let project = matches[0];
        let default_project = config::load().map(|c| c.default_project).unwrap_or_default();
        let was_default = !default_project.is_empty() && sessions::matching(&default_project, &projects).iter().map(|p| &p.id).eq([&project.id]);
        hosts::call("repo.remove", json!({ "repo": format!("id:{}", project.id) }), 15)?;
        if was_default {
            config::set_default_project(None)?;
        }
        if json {
            emit(&project.raw);
        } else {
            println!("Removed {} ({}); its folder is unchanged.", safe(&project.name), safe(&project.path));
            if was_default {
                println!("It was the default project; choose another with `orc projects add PATH --default`.");
            }
        }
        return Ok(());
    }
    if options.len() != 0 {
        fail!("Usage: orc projects [add PATH [--default] | remove SELECTOR] [--host HOST] [--json]");
    }
    let projects = sessions::projects()?;
    if json {
        emit(&Value::Array(projects.iter().map(|p| p.raw.clone()).collect()));
    } else {
        for project in projects {
            println!("{}\t{}\t{}", safe(&project.name), safe(&project.path), project.id);
        }
    }
    Ok(())
}

pub struct Created {
    pub handle: String,
    pub name: String,
    pub kind: String,
    pub project: String,
}

/// Starts a session from the settings' defaults where a choice is not given.
pub fn create_session(kind: Option<&str>, name: Option<&str>, project: Option<&str>, command: Option<&str>, mcp: &[String], rex_tab: Option<&RexTab>) -> Result<Created> {
    let settings = if kind.is_none() || project.is_none() { config::load()? } else { config::Configuration { default_session_type: "codex".into(), default_project: String::new() } };
    let kind = kind.map(str::to_string).unwrap_or(settings.default_session_type);
    let projects = sessions::projects()?;
    let project = sessions::project(project.unwrap_or(&settings.default_project), &projects)?;
    let name = match name {
        Some(name) => name.trim().to_string(),
        None => {
            let listing = sessions::list(false)?;
            if listing.truncated {
                fail!("The runtime returned an incomplete session list. Supply a name with `orc new --name NAME`.");
            }
            let taken: Vec<String> = listing.terminals.iter().map(|s| s.name.clone()).collect();
            match rex_tab.and_then(RexTab::name) {
                Some(tab) if sessions::is_valid_name(&tab) && !taken.contains(&tab) => tab,
                tab => {
                    let generated = sessions::generated_name(&taken)?;
                    if let Some(tab) = tab.or_else(|| rex_tab.and_then(RexTab::name)) {
                        let reason = if taken.contains(&tab) { "a session already has that name" } else { "it is not a session name" };
                        eprintln!("[orc] Named the session {generated}: {reason} for the Rex tab's name \"{}\".", safe(&tab));
                    }
                    generated
                }
            }
        }
    };
    let program = command.map(str::to_string).or_else(|| config::type_command(&kind));
    let handle = sessions::create(&name, &format!("id:{}", project.id), program.as_deref(), mcp, rex_tab)?;
    Ok(Created { handle, name, kind: if command.is_none() { kind } else { "custom".into() }, project: project.name.clone() })
}

fn new(mut options: Args, json: bool) -> Result<()> {
    let project = options.value("--project")?;
    let name = options.value("--name")?;
    let command = options.value("--command")?;
    let host = options.value("--host")?;
    if let Some(host) = &host {
        // Another host's projects are its own, so the project is named rather than taken from this computer's defaults.
        if project.is_none() {
            fail!("Name the project with --project to start a session on {host}.");
        }
        hosts::use_remote(host)?;
    }
    let mcp = options.value("--mcp")?.map(|m| sessions::mcp_names(&m)).unwrap_or_default();
    if options.len() > 1 || options.first().is_some_and(|w| w.starts_with("--")) {
        fail!("Usage: orc new [codex|claude|pi|durable|agy|terminal] [--name NAME] [--project SELECTOR] [--host HOST] [--mcp NAME[,NAME]] [--json]");
    }
    let kind = match options.first() {
        Some(kind) => {
            if !config::TYPES.contains(&kind) {
                fail!("Unknown session type '{kind}'. Choose codex, claude, pi, durable, agy, or terminal; use --name NAME to name it.");
            }
            if command.is_some() {
                fail!("Choose a session type or --command, not both.");
            }
            Some(kind.to_string())
        }
        None => None,
    };
    if command.as_deref().is_some_and(|c| c.trim().is_empty()) {
        fail!("--command requires a non-empty command.");
    }
    // Attached in a Rex tab, the session takes the tab's name and keeps the tab.
    let attaching = !json && isatty(0) && isatty(1);
    let rex_tab = if attaching { RexTab::current() } else { None };
    let created = create_session(kind.as_deref(), name.as_deref(), project.as_deref(), command.as_deref(), &mcp, rex_tab.as_ref())?;
    let attach_name = match &host { Some(host) => format!("{}@{host}", created.name), None => created.name.clone() };
    if json {
        emit(&json!({ "handle": created.handle, "name": created.name, "type": created.kind, "project": created.project, "attachCommand": format!("orc attach {}", shell_quote(&attach_name)) }));
    } else {
        println!("Created {} ({}, {})\norc attach {}", created.name, created.kind, created.project, shell_quote(&attach_name));
        if isatty(0) && isatty(1) {
            let mut words = vec!["attach".to_string(), created.handle.clone()];
            if let Some(host) = host {
                words.extend(["--host".to_string(), host]);
            }
            attach_command(Args { words: words[1..].to_vec() })?;
        }
    }
    Ok(())
}

fn history(mut options: Args, json: bool) -> Result<()> {
    let all = options.flag("--all");
    if options.len() > 1 || options.first().is_some_and(|w| w.starts_with("--")) {
        fail!("Usage: orc history [QUERY] [--all] [--json]");
    }
    let query = options.first().unwrap_or("").to_string();
    let terms: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_string).collect();
    let field = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let closed: Vec<Value> = sessions::closed_sessions()?
        .into_iter()
        .filter(|session| {
            let words = ["name", "agent", "cwd", "lastMessage"].iter().map(|k| field(session, k)).collect::<Vec<_>>().join("\n").to_lowercase();
            terms.iter().all(|term| words.contains(term))
        })
        .collect();
    let conversations = hosts::call("history.conversations", json!({ "query": query, "allProjects": all, "limit": 20 }), 15)?
        .get("conversations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if json {
        emit(&json!({ "sessions": closed, "conversations": conversations }));
        return Ok(());
    }
    let matching = if query.is_empty() { "" } else { " match" };
    let age = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).and_then(sessions::parse_timestamp).map(crate::util::short_age).unwrap_or_default();
    println!("Recently closed");
    if closed.is_empty() {
        println!("  No recently closed agent sessions{matching}.");
    } else {
        println!("SESSION\tAGENT\tCLOSED\tPROJECT");
        for session in &closed {
            println!("{}\t{}\t{}\t{}", safe(&field(session, "name")), field(session, "agent"), age(session, "closedAt"), safe(&field(session, "cwd")));
        }
    }
    println!("\nConversations{}", if all { "" } else { " in registered projects" });
    if conversations.is_empty() {
        println!("  No conversations{matching}.");
    } else {
        println!("ID\tAGENT\tUPDATED\tPROJECT\tTITLE");
        for conversation in &conversations {
            let id = field(conversation, "id");
            let display = conversation
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| conversation.get("firstPrompt").and_then(Value::as_str))
                .unwrap_or(&id)
                .to_string();
            let title: String = safe(display.lines().next().unwrap_or("")).chars().take(60).collect();
            let folder = std::path::Path::new(&field(conversation, "cwd")).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let open = conversation.get("openIn").and_then(Value::as_str).map(|s| format!(" (open in {})", safe(s))).unwrap_or_default();
            println!("{}\t{}\t{}\t{}\t{title}{open}", id.chars().take(12).collect::<String>(), field(conversation, "agent"), age(conversation, "updatedAt"), safe(&folder));
        }
    }
    Ok(())
}

fn reopen(mut options: Args, json: bool) -> Result<()> {
    let new_name = options.value("--name")?;
    if options.len() != 1 {
        fail!("Usage: orc reopen NAME|ID [--name NEW] [--json]");
    }
    let reopened = sessions::reopen(json!({ "name": options.words[0] }), new_name.as_deref())?;
    if json {
        emit(&json!({ "handle": reopened.handle, "name": reopened.name, "alreadyOpen": reopened.already_open, "attachCommand": format!("orc attach {}", shell_quote(&reopened.name)) }));
    } else {
        println!("{} {}\norc attach {}", if reopened.already_open { "Already open as" } else { "Reopened" }, safe(&reopened.name), shell_quote(&reopened.name));
        if isatty(0) && isatty(1) {
            attach_command(Args { words: vec![reopened.handle] })?;
        }
    }
    Ok(())
}

fn notify(options: Args, json: bool) -> Result<()> {
    let message = options.words.join(" ");
    if options.first() == Some("--help") || message.trim().is_empty() {
        fail!("Usage: orc notify MESSAGE [--json]");
    }
    let result = runtime::call("notify.post", json!({ "message": message }), 15)?;
    if json {
        emit(&result);
    } else if result.get("appOpen").and_then(Value::as_bool) == Some(false) {
        println!("Orc is not open; it shows the notification when it opens.");
    }
    Ok(())
}

/// The agents' subscription usage on this computer, as Orc's usage popover shows it.
fn usage(mut options: Args, json: bool) -> Result<()> {
    let refresh = options.flag("--refresh");
    if options.len() != 0 {
        fail!("Usage: orc usage [--refresh] [--json]");
    }
    let result = runtime::call("usage.read", json!({ "refresh": if refresh { "force" } else { "stale" } }), 90)?;
    if json {
        emit(&result);
    } else {
        println!("{}", usage_text(&result, crate::util::now_ms()));
    }
    Ok(())
}

fn usage_text(result: &Value, now: f64) -> String {
    let providers: Vec<&Value> = result.get("providers").and_then(Value::as_array).map(|all| all.iter().filter(|p| p.get("status").and_then(Value::as_str) != Some("unavailable")).collect()).unwrap_or_default();
    if providers.is_empty() {
        return "No Claude, Codex or Antigravity subscription is signed in on this computer.".into();
    }
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    // Each row's label is padded to the longest, so every agent's bars line up; a group's rows are indented two more.
    let width = providers.iter().flat_map(|p| p.get("windows").and_then(Value::as_array).into_iter().flatten())
        .filter_map(|w| w.get("label").and_then(Value::as_str).map(|l| l.chars().count() + if w.get("group").is_some_and(Value::is_string) { 2 } else { 0 }))
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for provider in providers {
        let mut header = text(provider, "name").unwrap_or_default();
        if let Some(plan) = text(provider, "plan") {
            header = format!("{header} {plan}");
        }
        if let Some(credits) = provider.get("resetCredits").and_then(Value::as_i64).filter(|n| *n > 0) {
            header = format!("{header} · {credits} free rate-limit reset{} available", if credits == 1 { "" } else { "s" });
        }
        lines.push(safe(&header));
        let windows = provider.get("windows").and_then(Value::as_array).cloned().unwrap_or_default();
        let error = text(provider, "error");
        if windows.is_empty() {
            lines.push(format!("  {}", safe(error.as_deref().unwrap_or("No usage reported"))));
            continue;
        }
        if provider.get("status").and_then(Value::as_str) == Some("error") {
            let age = provider.get("updatedAt").and_then(Value::as_f64).map(|at| format!(" Showing usage from {}.", since_text(at))).unwrap_or_default();
            lines.push(format!("  Could not refresh: {}.{age}", safe(error.as_deref().unwrap_or("unknown error"))));
        }
        let mut group: Option<String> = None;
        for window in &windows {
            let indent = match text(window, "group") {
                Some(name) => {
                    if group.as_deref() != Some(&name) {
                        lines.push(format!("  {}", safe(&name)));
                        group = Some(name);
                    }
                    "    "
                }
                None => "  ",
            };
            let label_width = if indent.len() == 4 { width - 2 } else { width };
            let percent = window.get("usedPercent").and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 100.0);
            let filled = (percent / 10.0).round() as usize;
            let reset = window.get("resetsAt").and_then(Value::as_f64).map(|at| format!("  resets in {}", usage_duration(at - now))).unwrap_or_default();
            lines.push(format!(
                "{indent}{:<label_width$}  {}{} {:>3}%{reset}",
                safe(&text(window, "label").unwrap_or_default()),
                "█".repeat(filled),
                "░".repeat(10 - filled),
                percent.round() as i64
            ));
        }
    }
    lines.join("\n")
}

/// A length of time, coarsely: "now", "<1m", "45m", "2h 13m", "3d 4h".
fn usage_duration(milliseconds: f64) -> String {
    if milliseconds <= 0.0 {
        return "now".into();
    }
    let minutes = (milliseconds / 60_000.0) as u64;
    let (hours, days) = (minutes / 60, minutes / 1440);
    match () {
        _ if minutes < 1 => "<1m".into(),
        _ if minutes < 60 => format!("{minutes}m"),
        _ if hours >= 24 => if hours % 24 > 0 { format!("{days}d {}h", hours % 24) } else { format!("{days}d") },
        _ => if minutes % 60 > 0 { format!("{hours}h {}m", minutes % 60) } else { format!("{hours}h") },
    }
}

fn close(options: Args, json: bool) -> Result<()> {
    if !options.one() {
        fail!("Usage: orc close NAME [--json]");
    }
    let name = &options.words[0];
    let result = runtime::call("terminal.close", json!({ "terminal": name }), 15)?;
    if json {
        emit(&json!({ "name": name, "handle": result.pointer("/close/handle").cloned().unwrap_or(Value::Null) }));
    } else {
        println!("Closed {}.", safe(name));
    }
    Ok(())
}

pub fn attach_command(mut options: Args) -> Result<i32> {
    let read_only = options.flag("--read-only");
    let no_reconnect = options.flag("--no-reconnect");
    let no_session_switch = options.flag("--no-session-switch");
    // Orc.app names the viewer of each of its terminals and reports what is on screen for it.
    let client_id = options.value("--client-id")?;
    let viewport_ownership = options.flag("--viewport-ownership");
    // A session on another host of the group, with --host or as NAME@HOST.
    let mut host = options.value("--host")?;
    if host.is_none() {
        if let Some(selector) = options.words.first().cloned() {
            if let Some(at) = selector.rfind('@').filter(|&at| at > 0) {
                if hosts::in_group(&selector[at + 1..])? {
                    host = Some(selector[at + 1..].to_string());
                    options.words[0] = selector[..at].to_string();
                }
            }
        }
    }
    if options.len() > 1 || (host.is_some() && options.len() != 1) {
        fail!("Usage: orc attach [NAME] [--read-only] [--no-reconnect], or orc attach NAME --host HOST");
    }
    if let Some(host) = &host {
        hosts::use_remote(host)?;
    }
    // Switching opens the session picker, which creates sessions from this computer's defaults.
    let session_switching = !no_session_switch && host.is_none();
    let herdr = if host.is_none() { Herdr::current() } else { None };
    let herdr_child = host.is_none() && std::env::var("ORC_HERDR_ATTACH_CHILD").as_deref() == Ok("1");
    if herdr_child && options.len() != 1 {
        fail!("An Orc Herdr attachment needs a session handle.");
    }
    let mut selector = options.words.first().cloned();
    let mut selected_handle: Option<String> = None;
    loop {
        let listing = sessions::list(false)?;
        let terminal: Session = match &selector {
            Some(selector) => sessions::resolve(selector, &listing.terminals)?.clone(),
            None => {
                let closed = sessions::closed_sessions().unwrap_or_default();
                let Some(picked) = Picker::new(listing.terminals, closed, selected_handle.as_deref()).run()? else { return Ok(0) };
                match picked {
                    Selection::Session(session) => session,
                    Selection::Reopen(closed) => {
                        println!("[orc] Reopening {}…", safe(closed.get("name").and_then(Value::as_str).unwrap_or("")));
                        selector = Some(sessions::reopen(json!({ "entry": closed.get("entry").cloned().unwrap_or(Value::Null) }), None)?.handle);
                        continue;
                    }
                    Selection::Create => {
                        println!("[orc] Creating a session…");
                        let created = create_session(None, None, None, None, &[], RexTab::current().as_ref())?;
                        println!("Created {} ({}, {})\norc attach {}", created.name, created.kind, created.project, shell_quote(&created.name));
                        selector = Some(created.handle);
                        continue;
                    }
                }
            }
        };
        if !terminal.connected {
            fail!("This session is offline.");
        }
        if herdr_child {
            let expected = std::env::var("ORC_HERDR_EXPECTED_INCAR").unwrap_or_default();
            if terminal.incarnation_id.clone().unwrap_or_default() != expected {
                fail!("The selected session was replaced before attachment. Choose it again.");
            }
        } else if let Some(herdr) = &herdr {
            let result = herdr.attach(&terminal, read_only, no_reconnect, session_switching)?;
            if !(result == AttachExit::Picker || (session_switching && result == AttachExit::Ended)) {
                return Ok(0);
            }
            selector = None;
            selected_handle = Some(terminal.handle.clone());
            continue;
        }
        let bridge = if herdr_child { Herdr::current().and_then(|h| herdr::Bridge::start(h, &terminal)) } else { None };
        let options = Options { read_only, reconnect: !no_reconnect, session_switching, client_id: client_id.clone(), viewport_ownership };
        let result = attach::run(&terminal, host.as_deref(), options);
        if let Some(bridge) = bridge {
            bridge.stop();
        }
        let result = result?;
        if herdr_child {
            return Ok(match result {
                AttachExit::Picker => herdr::PICKER_EXIT,
                AttachExit::Ended => herdr::ENDED_EXIT,
                AttachExit::Detached => 0,
            });
        }
        if !(result == AttachExit::Picker || (session_switching && result == AttachExit::Ended)) {
            return Ok(0);
        }
        selector = None;
        selected_handle = Some(terminal.handle.clone());
    }
}

const HELP: &str = "orc — sessions for agents and shells that keep running in the background

orc list [--json]                         List sessions, every host's in a group
orc host [list] [--json]                  This runtime's group: its hosts and whether each is reachable
orc host add NAME [--primary] [--ssh DEST] [--address ADDRESS] [--port PORT] [--open-port]
                                          Install Orc's runtime on a Linux host over SSH and add it to the group
orc host update [NAME]                    Install this Orc's runtime on a host, or on every other host
orc host remove NAME [--keep-installed]   Take a host out of the group, and its runtime off it
orc host check [NAME] [--sign-in TOOL]    What agents there have: each agent, gh and commit signing
orc host invite NAME --address ADDRESS    On the primary, a link for a new host that reaches it at ADDRESS
orc host join [LINK] --name NAME          Join the group whose primary issued LINK, as NAME
orc host name NAME                        Name this host in its group (a primary, or a host not in one)
orc host commands [HOST allowed|ask|off]  What other hosts may start here, what waits for approval, and the log
orc host approve|deny ID                  Answer another host's request that waits for approval
orc exec --host HOST [--cwd PATH] [--timeout SECONDS] [--json] [--when-online] -- COMMAND...
                                          Run COMMAND on another host and exit with its status (255: Orc failed)
orc projects [--host HOST] [--json]      List projects
orc projects add PATH [--default]        Register a project folder
orc projects remove SELECTOR [--json]    Forget a project with no sessions; its folder is unchanged
orc new [codex|claude|pi|durable|agy|terminal] Create and attach (default: codex)
        [--name NAME]                   Otherwise choose a short verb-noun name
        [--project SELECTOR] [--json]    Override the configured project
        [--host HOST]                    Start it on another host of the group, in its --project
        [--mcp NAME[,NAME]]              Add the project's .mcp/NAME.json servers to the agent
orc new --command 'COMMAND'              Run a custom command instead
orc attach [NAME]                        Choose a session, or attach by name (NAME@HOST on another host)
             [--read-only]              Watch without sending input or resizing
             [--no-reconnect]           Exit on connection loss
             [--host HOST]              A session on another host
orc agent                               Spawn agents and message them by name (orc agent --help)
orc history [QUERY] [--all] [--json]     Recently closed agent sessions and agent conversations
orc reopen NAME|ID [--name NEW] [--json] Reopen one, resuming its conversation, and attach
orc close NAME [--json]                  End a session; a closed agent session can be reopened
orc brief NAME [--refresh] [--json]      Where an agent's work stands: goal, progress, now, next
orc brief NAME --add-pr URL              Link a pull request to an agent's status, from another agent if need be
orc brief NAME --remove-pr URL           Unlink one; the agent's status won't link it again
orc brief NAME --clear-needs-you         Mark what the agent's status says it needs from you as read
orc brief --model [MODEL] [--host HOST]  Show or choose the model statuses are written with
orc brief --eval [MODEL] [--json]        Check how well a status model writes statuses (default: the chosen one)
orc pr [NAME] [--json]                   Pull requests Orc watches for agents
orc pr watch|unwatch NAME URL [--json]   Link a pull request to an agent, or unlink it
orc wake DURATION|pid PID|SCRIPT [MSG]  Message this agent session later (orc wake --help)
orc notify MESSAGE [--json]              Show MESSAGE as an Orc notification, even for a muted session
orc usage [--refresh] [--json]           Claude, Codex and Antigravity usage: each limit's share used and its reset
orc pair-phone [--address IP | --relay HOST] Show a phone pairing QR (LAN/Tailscale, or a relay)
               [--rotate] [--link | --json]
orc phones [--json]                      List phone grants and network addresses
orc phones revoke DEVICE_ID [--json]     Revoke a phone's access
orc pair-computer [--address IP|HOST.local] Link another computer, such as Orc for Windows
               [--name NAME] [--rotate] [--link | --json]
orc computers [--json]                   List computer grants and network addresses
orc computers revoke DEVICE_ID [--json]  Revoke a computer's access
orc rex start [--json]                   In Rex: show each project's sessions as tabs, kept in sync
orc rex stop [--json]                    Stop syncing sessions to Rex
orc rex clear [--json]                   Once stopped, remove the Rex sessions the sync made
orc rex [--json]                         Whether sessions are synced to Rex
orc sandbox [--json]                     Sandboxed agents' machines and the folders they mount
orc sandbox grant|revoke NAME PATH       Give an agent name a folder, or take it back [--now]
orc sandbox template                     Build the machine sandboxed agents' machines are cloned from
orc sandbox exec --grant PATH -- CMD     Run CMD in a throwaway machine that mounts only PATH
orc status [--json]                      Start the runtime if needed and report it

Press Ctrl-' to switch sessions; Ctrl-] to detach. Sessions keep running.
Inside Herdr, the attached agent appears in Herdr's Agents view.
When a session ends, attach returns to the picker. Esc closes the picker.
The picker also lists recently closed agent sessions; Enter reopens one.
In the picker, n creates and attaches using the same defaults as orc new.
orc new --json creates without attaching for scripts and automation.
Type to filter; / starts a search (including names beginning with n).
Project selectors accept a name, absolute path, path:/absolute/path, or id:ID.
Set defaultSessionType and defaultProject in ~/.config/orc/config.json, or in Orc's Settings.
Use terminal for a session without an agent.
ORC_CONFIG_DIR selects Orc's settings; ORC_RUNTIME_DIR selects the runtime profile.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_lines() {
        let hour = 3_600_000.0;
        let result = json!({ "providers": [
            { "provider": "claude", "name": "Claude", "plan": "Max 20x", "status": "ok", "windows": [
                { "kind": "weekly", "label": "Weekly", "usedPercent": 48, "resetsAt": 11.0 * hour + 300_000.0 }
            ] },
            { "provider": "codex", "name": "Codex", "plan": "Team", "status": "unavailable", "error": "Not signed in", "windows": [] },
            { "provider": "agy", "name": "Antigravity", "plan": null, "status": "error", "error": "agy failed", "updatedAt": 0, "windows": [
                { "kind": "session", "label": "Session", "group": "Gemini Models", "usedPercent": 2.9, "resetsAt": 26.0 * hour }
            ] }
        ] });
        let text = usage_text(&result, 0.0);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Claude Max 20x");
        assert_eq!(lines[1], "  Weekly     █████░░░░░  48%  resets in 11h 5m");
        assert_eq!(lines[2], "Antigravity");
        assert!(lines[3].starts_with("  Could not refresh: agy failed."));
        assert_eq!(lines[4], "  Gemini Models");
        assert_eq!(lines[5], "    Session  ░░░░░░░░░░   3%  resets in 1d 2h");
        assert_eq!(lines.len(), 6);
        assert_eq!(usage_text(&json!({ "providers": [] }), 0.0), "No Claude, Codex or Antigravity subscription is signed in on this computer.");
    }
}
