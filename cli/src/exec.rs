//! `orc exec`: runs a command on a host of this runtime's group without a terminal, for agents and programs that call
//! it. The command's exit status is `orc exec`'s; Orc's own failures exit 255.

use crate::error::{OrcError, Result};
use crate::runtime;
use crate::sessions;
use crate::Args;
use base64::Engine;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::PathBuf;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const USAGE: &str = "Usage: orc exec --host HOST [--cwd PATH] [--timeout SECONDS] [--json] [--when-online] -- COMMAND [ARGUMENT...]";
/// The exit status of Orc's own failures, as opposed to the command's.
const FAILED: i32 = 255;
const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 3600;
const INPUT_BYTES: usize = 256 * 1024;
const WAIT_MS: u64 = 20_000;

struct Request {
    host: String,
    argv: Vec<String>,
    cwd: Option<String>,
    timeout: u64,
    when_online: bool,
}

enum Outcome {
    Exited(i32),
    Queued(String),
}

/// The command's output, kept for `--json` and written through otherwise.
#[derive(Default)]
struct Output {
    keep: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Output {
    fn write(&mut self, stream: usize, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match (self.keep, stream) {
            (true, 0) => self.stdout.extend_from_slice(data),
            (true, _) => self.stderr.extend_from_slice(data),
            // A reader that has gone away stops nothing: the command's exit status still decides.
            (false, 0) => {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(data).and_then(|_| out.flush());
            }
            (false, _) => {
                let mut out = std::io::stderr().lock();
                let _ = out.write_all(data).and_then(|_| out.flush());
            }
        }
    }

    fn json(&self, exit_code: Option<i32>, error: Option<&OrcError>, queued: bool) -> Value {
        let mut value = json!({
            "stdout": String::from_utf8_lossy(&self.stdout),
            "stderr": String::from_utf8_lossy(&self.stderr),
            "exitCode": exit_code,
            "error": error.map(|error| json!({ "code": error.code.as_deref().unwrap_or("failed"), "message": error.message })),
        });
        if queued {
            value["queued"] = json!(true);
        }
        value
    }
}

pub fn exec(args: Vec<String>) -> Result<i32> {
    let json = args.iter().take_while(|word| *word != "--").any(|word| word == "--json");
    let mut output = Output { keep: json, ..Output::default() };
    let outcome = parse(args).and_then(|request| run(&request, &mut output));
    let code = match &outcome {
        Ok(Outcome::Exited(code)) => *code,
        Ok(Outcome::Queued(_)) => 0,
        Err(_) => FAILED,
    };
    if json {
        let value = match &outcome {
            Ok(Outcome::Exited(code)) => output.json(Some(*code), None, false),
            Ok(Outcome::Queued(_)) => output.json(None, None, true),
            Err(error) => output.json(None, Some(error), false),
        };
        println!("{}", serde_json::to_string(&value)?);
    } else {
        match &outcome {
            Ok(Outcome::Queued(message)) => eprintln!("{message}"),
            Err(error) => eprintln!("orc: {}", error.message),
            Ok(Outcome::Exited(_)) => {}
        }
    }
    Ok(code)
}

fn parse(args: Vec<String>) -> Result<Request> {
    let usage = || OrcError::coded("invalid_argument", USAGE);
    let split = args.iter().position(|word| word == "--").ok_or_else(usage)?;
    let mut options = Args { words: args[..split].to_vec() };
    let argv = args[split + 1..].to_vec();
    // `exec` has read it already, so that a usage error is reported as JSON too.
    options.flag("--json");
    let when_online = options.flag("--when-online");
    let host = options.value("--host")?;
    let cwd = options.value("--cwd")?;
    let timeout = match options.value("--timeout")? {
        None => DEFAULT_TIMEOUT,
        Some(text) => text
            .parse::<u64>()
            .ok()
            .filter(|seconds| (1..=MAX_TIMEOUT).contains(seconds))
            .ok_or_else(|| OrcError::coded("invalid_argument", format!("--timeout takes a whole number of seconds from 1 to {MAX_TIMEOUT}.")))?,
    };
    match host {
        Some(host) if options.len() == 0 && !argv.is_empty() => Ok(Request { host, argv, cwd, timeout, when_online }),
        _ => Err(usage()),
    }
}

fn run(request: &Request, output: &mut Output) -> Result<Outcome> {
    if runtime::bridged() {
        return Err(OrcError::new("orc exec is for a host's own runtime, not a sandboxed agent's machine."));
    }
    let session = std::env::var("ORC_SESSION_NAME").ok().filter(|name| !name.is_empty());
    if request.when_online && session.is_none() {
        return Err(OrcError::coded(
            "invalid_argument",
            "--when-online sends the result to the agent session that runs orc exec; run it in one, or leave --when-online out.",
        ));
    }
    let mut params = json!({ "host": request.host, "argv": request.argv, "timeoutMs": request.timeout * 1000 });
    match &request.cwd {
        Some(cwd) => params["cwd"] = json!(cwd),
        None => {
            if let Some(project) = current_project() {
                params["project"] = json!(project);
            }
        }
    }
    if let Some(session) = &session {
        params["session"] = json!(session);
    }
    if request.when_online {
        params["whenOnline"] = json!(true);
    }
    let started = runtime::call("exec.start", params, 30)?;
    if started.get("queued").and_then(Value::as_bool) == Some(true) {
        return Ok(Outcome::Queued(format!(
            "{} is offline. The command runs once it is back, if that is within 2 hours, and its result comes to {} as a message.",
            request.host,
            session.unwrap_or_default()
        )));
    }
    let id = started.get("id").and_then(Value::as_str).ok_or_else(|| OrcError::new("The runtime did not start the command."))?.to_string();
    {
        let (host, id, timeout) = (request.host.clone(), id.clone(), request.timeout + 60);
        std::thread::spawn(move || pass_input(&host, &id, timeout));
    }
    let mut offsets = [0u64; 2];
    loop {
        let read = json!({ "host": request.host, "id": id, "stdout": offsets[0], "stderr": offsets[1], "waitMs": WAIT_MS });
        let result = runtime::call("exec.read", read, WAIT_MS / 1000 + 60)?;
        for (index, stream) in ["stdout", "stderr"].iter().enumerate() {
            let data = B64
                .decode(result.get(*stream).and_then(Value::as_str).unwrap_or(""))
                .map_err(|_| OrcError::new("The runtime sent output that is not base64."))?;
            offsets[index] += data.len() as u64;
            output.write(index, &data);
        }
        if result.get("done").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if result.get("timedOut").and_then(Value::as_bool) == Some(true) {
            return Err(OrcError::coded(
                "timeout",
                format!("{} did not finish within {} s on {}, so Orc stopped it.", request.argv[0], request.timeout, request.host),
            ));
        }
        let code = result.get("exitCode").and_then(Value::as_i64).ok_or_else(|| OrcError::new("The runtime did not say how the command exited."))?;
        return Ok(Outcome::Exited(code as i32));
    }
}

/// Passes standard input to the command until it ends, then closes the command's. Stops once the command no longer
/// reads it.
fn pass_input(host: &str, id: &str, timeout: u64) {
    let mut stdin = std::io::stdin().lock();
    let mut buffer = vec![0u8; INPUT_BYTES];
    loop {
        let count = match stdin.read(&mut buffer) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => 0,
        };
        let mut params = json!({ "host": host, "id": id, "end": count == 0 });
        if count > 0 {
            params["data"] = json!(B64.encode(&buffer[..count]));
        }
        match runtime::call("exec.write", params, timeout) {
            Ok(result) if count > 0 && result.get("open").and_then(Value::as_bool) == Some(true) => {}
            _ => return,
        }
    }
}

/// The name of this host's project that holds the current folder, the deepest when several do.
fn current_project() -> Option<String> {
    let real = |path: PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
    let here = real(std::env::current_dir().ok()?);
    sessions::projects()
        .ok()?
        .into_iter()
        .filter(|project| !project.path.is_empty() && here.starts_with(real(PathBuf::from(&project.path))))
        .max_by_key(|project| project.path.len())
        .map(|project| project.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split(' ').map(str::to_string).collect()
    }

    #[test]
    fn options_come_before_the_command_and_the_command_keeps_its_own() {
        let request = parse(words("--host desk --timeout 30 --json -- grep --json -r x")).unwrap();
        assert_eq!((request.host.as_str(), request.timeout), ("desk", 30));
        assert_eq!(request.argv, words("grep --json -r x"));
        assert!(!request.when_online && request.cwd.is_none());
    }

    #[test]
    fn a_request_without_a_host_a_command_or_a_valid_timeout_is_refused() {
        for args in ["--host desk", "--host desk --", "-- ls", "--host desk --timeout 0 -- ls", "--host desk --timeout 3601 -- ls", "--host desk extra -- ls"] {
            let error = parse(words(args)).err().unwrap_or_else(|| panic!("{args} was accepted"));
            assert_eq!(error.code.as_deref(), Some("invalid_argument"), "{args}");
        }
    }
}
