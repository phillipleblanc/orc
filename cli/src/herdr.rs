//! Herdr: an agent is visible to Herdr only while its terminal is attached in a Herdr pane, so inside Herdr the
//! attach runs as a child that owns the pane while the parent reports the agent's state.

use crate::error::{OrcError, Result};
use crate::fail;
use crate::input::AttachExit;
use crate::runtime;
use crate::sessions::Session;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const PICKER_EXIT: i32 = 74;
pub const ENDED_EXIT: i32 = 75;

pub struct Herdr {
    pub pane: String,
    pub binary: String,
}

impl Herdr {
    pub fn current() -> Option<Herdr> {
        if std::env::var("HERDR_ENV").ok()? != "1" {
            return None;
        }
        let pane = std::env::var("HERDR_PANE_ID").ok().filter(|p| !p.is_empty())?;
        let binary = std::env::var("HERDR_BIN_PATH").ok().filter(|b| b.starts_with('/'))?;
        executable(Path::new(&binary)).then_some(Herdr { pane, binary })
    }

    /// Attaches in a child that owns the pane while attached.
    pub fn attach(&self, session: &Session, read_only: bool, no_reconnect: bool, session_switching: bool) -> Result<AttachExit> {
        let mut arguments = vec!["attach".to_string(), session.handle.clone()];
        if read_only { arguments.push("--read-only".into()) }
        if no_reconnect { arguments.push("--no-reconnect".into()) }
        if !session_switching { arguments.push("--no-session-switch".into()) }
        let mut command = Command::new(crate::runtime::current_executable());
        command
            .args(arguments)
            .env("ORC_HERDR_ATTACH_CHILD", "1")
            .env("ORC_HERDR_EXPECTED_INCAR", session.incarnation_id.clone().unwrap_or_default());
        match manifest_agent(session.agent_identity.as_deref()) {
            Some(agent) => { command.env("HERDR_AGENT", agent); }
            None => { command.env_remove("HERDR_AGENT"); }
        }
        let foreground = unsafe { libc::tcgetpgrp(0) };
        if !crate::util::isatty(0) || foreground <= 0 {
            fail!("Herdr attachment needs an interactive terminal.");
        }
        let signals = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT, libc::SIGTTOU];
        let previous: Vec<(i32, libc::sighandler_t)> = signals.iter().map(|&s| (s, unsafe { libc::signal(s, libc::SIG_IGN) })).collect();
        let restore = || for (number, handler) in &previous { unsafe { libc::signal(*number, *handler) }; };
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                restore();
                fail!("Cannot start the Orc Herdr attachment: {error}");
            }
        };
        let group = child.id() as i32;
        // Herdr observes the foreground group, and the child must own the TTY while it is attached.
        if unsafe { libc::tcsetpgrp(0, group) } != 0 {
            let _ = child.kill();
            let _ = child.wait();
            restore();
            fail!("Cannot give the Herdr pane to the Orc attachment.");
        }
        unsafe { libc::kill(-group, libc::SIGCONT) };
        let status = child.wait();
        let returned = unsafe { libc::tcsetpgrp(0, foreground) } == 0;
        restore();
        if !returned {
            fail!("Cannot return the Herdr pane to Orc's session picker.");
        }
        if session.agent_identity.is_some() {
            self.clear_agent();
        }
        match status.map(|s| s.code()) {
            Ok(Some(PICKER_EXIT)) => Ok(AttachExit::Picker),
            Ok(Some(ENDED_EXIT)) => Ok(AttachExit::Ended),
            Ok(Some(0)) => Ok(AttachExit::Detached),
            Ok(Some(code)) => Err(OrcError::new(format!("Attachment exited with status {code}."))),
            _ => Err(OrcError::new("Attachment exited with a signal.")),
        }
    }

    /// Herdr keeps a wrapper's detected agent until a new pane occupant is reported: a short-lived picker marker
    /// replaces it, then is released.
    fn clear_agent(&self) {
        let marker = ["pane", "report-agent", &self.pane, "--source", "custom:orc-picker", "--agent", "orc-picker", "--state", "unknown"];
        if self.command(&marker) {
            self.command(&["pane", "release-agent", &self.pane, "--source", "custom:orc-picker", "--agent", "orc-picker"]);
        }
        self.clear_metadata();
    }

    fn clear_metadata(&self) {
        self.command(&["pane", "report-metadata", &self.pane, "--source", "custom:orc", "--clear-title", "--clear-display-agent", "--clear-token", "orc_session", "--clear-token", "orc_project"]);
    }

    pub fn command(&self, arguments: &[&str]) -> bool {
        Command::new(&self.binary)
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

fn manifest_agent(identity: Option<&str>) -> Option<&'static str> {
    match identity?.to_lowercase().as_str() {
        "codex" => Some("codex"),
        "claude" | "claude-code" => Some("claude"),
        "pi" => Some("pi"),
        _ => None,
    }
}

/// Reports the attached agent's state to Herdr while the attach runs.
pub struct Bridge {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Bridge {
    pub fn start(herdr: Herdr, session: &Session) -> Option<Bridge> {
        let identity = session.agent_identity.as_deref()?.to_lowercase();
        if identity.is_empty() {
            return None;
        }
        let agent = if identity == "claude-code" { "claude".to_string() } else { identity };
        let stop = Arc::new(AtomicBool::new(false));
        let running = stop.clone();
        let (handle, name) = (session.handle.clone(), session.name.clone());
        let project = Path::new(&session.worktree_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let thread = std::thread::spawn(move || {
            let mut reported: Option<String> = None;
            let mut last_metadata: Option<Instant> = None;
            while !running.load(Ordering::SeqCst) {
                if last_metadata.map_or(true, |at| at.elapsed() >= Duration::from_secs(5)) {
                    herdr.command(&[
                        "pane", "report-metadata", &herdr.pane, "--source", "custom:orc", "--agent", &agent, "--title", &name,
                        "--display-agent", &format!("{agent} · {name}"), "--token", &format!("orc_session={name}"),
                        "--token", &format!("orc_project={project}"), "--ttl-ms", "15000",
                    ]);
                    last_metadata = Some(Instant::now());
                }
                let state = runtime::call("terminal.agentStatus", json!({ "terminal": handle }), 3).ok().and_then(|response| {
                    let status = response.get("agentStatus")?;
                    if status.get("handle").and_then(Value::as_str) != Some(handle.as_str()) {
                        return None;
                    }
                    match (status.get("isRunningAgent").and_then(Value::as_bool), status.get("status").and_then(Value::as_str)) {
                        (Some(true), Some("working")) => Some("working"),
                        (Some(true), Some("idle" | "done")) => Some("idle"),
                        (Some(true), Some("permission" | "blocked" | "waiting")) => Some("blocked"),
                        _ => None,
                    }
                });
                if state.map(str::to_string) != reported {
                    match state {
                        Some(state) => {
                            if herdr.command(&["pane", "report-agent", &herdr.pane, "--source", "custom:orc", "--agent", &agent, "--state", state]) {
                                reported = Some(state.to_string());
                            }
                        }
                        None => {
                            if herdr.command(&["pane", "release-agent", &herdr.pane, "--source", "custom:orc", "--agent", &agent]) {
                                reported = None;
                            }
                        }
                    }
                }
                for _ in 0..20 {
                    if running.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            if reported.is_some() {
                herdr.command(&["pane", "release-agent", &herdr.pane, "--source", "custom:orc", "--agent", &agent]);
            }
            herdr.clear_metadata();
        });
        Some(Bridge { stop, thread: Some(thread) })
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
