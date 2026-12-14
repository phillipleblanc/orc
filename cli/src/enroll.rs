//! Enrolling Linux hosts over SSH, with the user's own SSH configuration: `orc host add`, `update`, `remove` and
//! `check`. The runtime installed comes from the Orc.app this `orc` belongs to, so a host downloads nothing.

use crate::error::{OrcError, Result};
use crate::runtime;
use crate::util::safe;
use crate::{emit, paths, Args};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const DEFAULT_PORT: u16 = 6768;
/// Where the runtime lives on a host, relative to its home folder.
const RUNTIME: &str = "$HOME/.local/share/orc/runtime";
const UPLOAD: &str = ".orc-runtime-upload.tar.gz";

/// What a host is, from `PROBE`.
#[derive(Debug, Default, PartialEq)]
struct Probe {
    os: String,
    arch: String,
    systemd: bool,
    firewall: String,
}

const PROBE: &str = r#"
echo "os=$(uname -s)"
echo "arch=$(uname -m)"
systemctl --user show-environment >/dev/null 2>&1 && echo systemd=yes || echo systemd=no
if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then echo firewall=firewalld
elif command -v ufw >/dev/null 2>&1 && systemctl is-active --quiet ufw 2>/dev/null; then echo firewall=ufw
else echo firewall=none; fi
"#;

/// Installs the uploaded runtime and (re)starts its service. `$1` is the port, or `keep` for the one it has; `$2`
/// the upload's SHA-256. A runtime that does not start is replaced by the one before it.
const INSTALL: &str = r#"
set -euo pipefail
port="$1"; sum="$2"
upload="$HOME/.orc-runtime-upload.tar.gz"
dir="$HOME/.local/share/orc"
unit="$HOME/.config/systemd/user/orc-runtime.service"
[ "$(sha256sum "$upload" | cut -c1-64)" = "$sum" ] || { rm -f "$upload"; echo "the runtime was damaged on its way; run the command again" >&2; exit 1; }
if [ "$port" = keep ]; then
  port="$(grep -o -- '--port [0-9]*' "$unit" 2>/dev/null | cut -d' ' -f2 || true)"
  port="${port:-6768}"
fi
mkdir -p "$dir" "$HOME/.config/systemd/user" "$HOME/.local/bin"
stage="$(mktemp -d "$dir/.install.XXXXXX")"
trap 'rm -rf "$stage" "$stage.log" "$upload"' EXIT
if ! tar -xzf "$upload" -C "$stage" 2>"$stage.log"; then
  # GNU tar needs openat2, which some containers block; Python's tarfile does without it.
  rm -rf "$stage/runtime"
  python3 -c 'import sys, tarfile; tarfile.open(sys.argv[1]).extractall(sys.argv[2], **({"filter": "data"} if hasattr(tarfile, "data_filter") else {}))' "$upload" "$stage" 2>/dev/null \
    || { tail -n 3 "$stage.log" >&2; exit 1; }
fi
rm -f "$upload"
systemctl --user stop orc-runtime 2>/dev/null || true
rm -rf "$dir/runtime.prev"
[ -d "$dir/runtime" ] && mv "$dir/runtime" "$dir/runtime.prev"
mv "$stage/runtime" "$dir/runtime"
rmdir "$stage"
write_unit() {
  if [ "$port" = 6768 ]; then cp "$1/orc-runtime.service" "$unit"
  else sed "s|--profile %h/.config/orc/runtime|--profile %h/.config/orc/runtime --port $port|" "$1/orc-runtime.service" > "$unit"; fi
}
write_unit "$dir/runtime"
ln -sfn "$dir/runtime/orc" "$HOME/.local/bin/orc"
user="$(id -un)"
if [ "$(loginctl show-user "$user" -p Linger --value 2>/dev/null)" != yes ] && ! loginctl enable-linger "$user" 2>/dev/null; then
  echo "linger=off"
fi
started() {
  systemctl --user daemon-reload
  systemctl --user enable orc-runtime >/dev/null 2>&1
  systemctl --user restart orc-runtime
  for _ in $(seq 1 100); do "$dir/runtime/orc" status >/dev/null 2>&1 && return 0; sleep 0.2; done
  return 1
}
if ! started; then
  journalctl --user -u orc-runtime -n 15 --no-pager >&2 || true
  if [ -d "$dir/runtime.prev" ]; then
    rm -rf "$dir/runtime"; mv "$dir/runtime.prev" "$dir/runtime"; write_unit "$dir/runtime"; started || true
    echo "the new runtime did not start, so the one before it runs again" >&2
  else
    echo "the runtime did not start" >&2
  fi
  exit 1
fi
echo "port=$port"
"#;

const UNINSTALL: &str = r#"
set -uo pipefail
dir="$HOME/.local/share/orc"
systemctl --user disable --now orc-runtime >/dev/null 2>&1 || true
rm -f "$HOME/.config/systemd/user/orc-runtime.service"
systemctl --user daemon-reload 2>/dev/null || true
[ "$(readlink "$HOME/.local/bin/orc" 2>/dev/null)" = "$dir/runtime/orc" ] && rm -f "$HOME/.local/bin/orc"
rm -rf "$dir/runtime" "$dir/runtime.prev"
"#;

/// `orc host add|update|remove|check`, or None for another `orc host` action.
pub fn host(action: &str, options: &mut Args, json: bool) -> Option<Result<()>> {
    Some(match action {
        "add" => add(options, json),
        "update" => update(options, json),
        "remove" => remove(options, json),
        "check" => check(options, json),
        _ => return None,
    })
}

fn add(options: &mut Args, json: bool) -> Result<()> {
    let usage = "Usage: orc host add NAME [--primary] [--ssh DEST] [--address ADDRESS] [--port PORT] [--open-port] [--json]";
    let primary = options.flag("--primary");
    let open_port = options.flag("--open-port");
    let ssh = options.value("--ssh")?;
    let address = options.value("--address")?;
    let port = match options.value("--port")? {
        Some(text) => text.parse::<u16>().ok().filter(|port| *port > 0).ok_or_else(|| OrcError::new("--port takes a port number."))?,
        None => DEFAULT_PORT,
    };
    if options.len() != 1 {
        return Err(OrcError::new(usage));
    }
    let name = options.words[0].clone();
    check_name(&name)?;
    if let Some(address) = &address {
        check_address(address)?;
    }
    let group = runtime::call("host.list", json!({}), 15)?;
    let own = text(&group, "name");
    let role = text(&group, "role");
    // Adding a primary again, after this computer joined it but never reached it (so knows no primary's name yet, or
    // this one's), installs and joins afresh.
    let joined_to = text(&group, "primary");
    let again = primary && role == "member" && (joined_to == name || joined_to.is_empty()) && group.get("connected").and_then(Value::as_bool) != Some(true);
    if !again && (hosts(&group).iter().any(|host| text(host, "name") == name) || name == own) {
        return Err(OrcError::new(format!("The group already has a host named {name}. Update it with `orc host update {name}`.")));
    }
    if primary && role != "alone" && !again {
        return Err(OrcError::new(format!("{own} is already in a group, whose primary is {}. A group has one primary.", text(&group, "primary"))));
    }
    if !primary && role == "alone" {
        return Err(OrcError::new(format!("{own} is in no group yet. Add the host that will be its primary first: orc host add NAME --primary --address ADDRESS")));
    }
    if primary && address.is_none() {
        return Err(OrcError::new(format!("Give the address this computer and the other hosts reach {name} at: --address ADDRESS")));
    }
    let destination = destination(&name, ssh);
    let remote = Ssh::new(&destination);
    let probe = install(&remote, &name, &port.to_string(), json)?;
    let joined = if primary {
        let address = address.unwrap();
        remote.run(&format!("{RUNTIME}/orc host name \"$1\" --json >/dev/null"), &[&name])?;
        if open_port {
            open_firewall(&remote, &probe, port, &name)?;
        }
        // On a second try, the grant from the first goes first.
        let forget = if again { format!("{RUNTIME}/orc host remove \"$1\" --keep-installed --json >/dev/null 2>&1 || true\n") } else { String::new() };
        let invited = parse_json(&remote.run(&format!("{forget}{RUNTIME}/orc host invite \"$1\" --address \"$2\" --json"), &[&own, &address])?)?;
        progress(json, &format!("Joining {own} to {name}'s group"));
        let joined = runtime::call("host.join", json!({ "link": text(&invited, "link"), "name": own }), 30).and_then(|joined| {
            if joined.get("connected").and_then(Value::as_bool) == Some(true) { Ok(joined) } else {
                Err(OrcError::new(joined.get("error").and_then(Value::as_str).unwrap_or("it did not answer").to_string()))
            }
        });
        match joined {
            Ok(joined) => joined,
            Err(error) => return Err(unreachable(error, &probe, &name, &address, port)),
        }
    } else {
        // The primary issues the new host's grant, on its own local socket.
        let primary_name = text(&group, "primary");
        let (address, invited) = if role == "primary" {
            let Some(address) = address else {
                return Err(OrcError::new(format!("Give the address {name} reaches {own} at: --address ADDRESS")));
            };
            let invited = runtime::call("host.invite", json!({ "name": name, "address": address }), 15)?;
            (address, invited)
        } else {
            let address = match address {
                Some(address) => address,
                None => primary_address(&primary_name)?,
            };
            let at_primary = Ssh::new(&destination_of(&primary_name));
            let invited = parse_json(&at_primary.run(&format!("{RUNTIME}/orc host invite \"$1\" --address \"$2\" --json"), &[&name, &address])?)?;
            (address, invited)
        };
        progress(json, &format!("Joining {name} to the group"));
        let link = text(&invited, "link");
        check_link(&link)?;
        let joined = parse_json(&remote.run(&format!("printf '%s\\n' '{link}' | {RUNTIME}/orc host join --name \"$1\" --json"), &[&name])?)?;
        if joined.get("connected").and_then(Value::as_bool) != Some(true) {
            let reason = joined.get("error").and_then(Value::as_str).unwrap_or("it did not connect");
            return Err(OrcError::new(format!("{name} is installed but could not reach {primary_name} at {address}: {}", safe(reason))));
        }
        joined
    };
    remember(&name, &destination)?;
    let result = json!({ "name": name, "os": probe.os, "arch": probe.arch, "primary": primary, "group": joined });
    if json {
        emit(&result);
    } else {
        println!("Added {name} ({} {}){}. Check what its agents need with: orc host check {name}", probe.os, probe.arch, if primary { " as the group's primary" } else { "" });
    }
    Ok(())
}

fn update(options: &mut Args, json: bool) -> Result<()> {
    let ssh = options.value("--ssh")?;
    if options.len() > 1 || (ssh.is_some() && options.len() != 1) {
        return Err(OrcError::new("Usage: orc host update [NAME [--ssh DEST]] [--json]  (without NAME, every other host of the group)"));
    }
    let group = runtime::call("host.list", json!({}), 15)?;
    let names: Vec<String> = match options.words.first() {
        Some(name) => vec![name.clone()],
        None => hosts(&group).iter().map(|host| text(host, "name")).collect(),
    };
    if names.is_empty() {
        return Err(OrcError::new("This runtime's group has no other hosts to update."));
    }
    let mut results = Vec::new();
    let mut failed = false;
    for name in names {
        let destination = destination(&name, ssh.clone());
        let outcome = install(&Ssh::new(&destination), &name, "keep", json).and_then(|_| online(&name));
        match outcome {
            Ok(version) => {
                if !json {
                    println!("Updated {name}{}.", version.as_ref().map(|v| format!(" to {v}")).unwrap_or_default());
                }
                results.push(json!({ "name": name, "updated": true, "version": version }));
            }
            Err(error) => {
                failed = true;
                if !json {
                    eprintln!("orc: {name}: {}", error.message);
                }
                results.push(json!({ "name": name, "updated": false, "error": error.message }));
            }
        }
    }
    if json {
        emit(&json!({ "hosts": results }));
    }
    if failed {
        return Err(OrcError::new("Some hosts were not updated."));
    }
    Ok(())
}

fn remove(options: &mut Args, json: bool) -> Result<()> {
    let keep = options.flag("--keep-installed");
    let ssh = options.value("--ssh")?;
    if options.len() != 1 {
        return Err(OrcError::new("Usage: orc host remove NAME [--keep-installed] [--ssh DEST] [--json]"));
    }
    let name = options.words[0].clone();
    check_name(&name)?;
    let group = runtime::call("host.list", json!({}), 15)?;
    let result = match text(&group, "role").as_str() {
        "primary" => runtime::call("host.remove", json!({ "name": name }), 15)?,
        "member" => {
            let primary = text(&group, "primary");
            if name == primary {
                return Err(OrcError::new(format!("{name} is the group's primary; the other hosts would have no group left.")));
            }
            parse_json(&Ssh::new(&destination_of(&primary)).run(&format!("{RUNTIME}/orc host remove \"$1\" --keep-installed --json"), &[&name])?)?
        }
        _ => return Err(OrcError::new(format!("{} is in no group.", text(&group, "name")))),
    };
    if !keep {
        progress(json, &format!("Removing Orc's runtime from {name}"));
        Ssh::new(&destination(&name, ssh)).run(UNINSTALL, &[])?;
    }
    forget(&name)?;
    if json {
        emit(&result);
    } else if keep {
        println!("Removed {name} from the group; its runtime is still installed there.");
    } else {
        println!("Removed {name} from the group and its runtime from {name}. Its sessions' records stay in ~/.config/orc there.");
    }
    Ok(())
}

fn check(options: &mut Args, json: bool) -> Result<()> {
    let sign_in = options.value("--sign-in")?;
    if options.len() > 1 {
        return Err(OrcError::new("Usage: orc host check [NAME] [--sign-in TOOL] [--json]"));
    }
    let host = options.words.first().cloned();
    let mut params = json!({});
    if let Some(host) = &host {
        params["host"] = json!(host);
    }
    let result = runtime::call("host.readiness", params, 60)?;
    let name = text(&result, "host");
    let items = result.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    if let Some(tool) = sign_in {
        let item = items.iter().find(|item| text(item, "name").eq_ignore_ascii_case(&tool) || text(item, "command") == tool)
            .ok_or_else(|| OrcError::new(format!("Orc checks no tool named {tool}; it checks {}.", items.iter().map(|item| text(item, "name")).collect::<Vec<_>>().join(", "))))?;
        let tool = text(item, "name");
        let command = match item.get("signIn").and_then(Value::as_str) {
            Some(command) => command,
            None if item.get("installed").and_then(Value::as_bool) != Some(true) => {
                return Err(OrcError::new(format!("{tool} is not installed on {name}; {}", text(item, "fix"))));
            }
            None if item.get("signedIn").and_then(Value::as_bool) == Some(true) => {
                return Err(OrcError::new(format!("{tool} on {name} is signed in already.")));
            }
            None => return Err(OrcError::new(format!("{tool} has nothing to sign in to; {}", text(item, "fix")))),
        };
        // Run by the host's login shell, which may be fish, so in words fish and POSIX shells both read; the shell
        // stays once signed in.
        let session = format!("sign-in-{}", tool.to_ascii_lowercase().replace(' ', "-"));
        let mut create = json!({ "name": session, "command": format!("{command}; exec $SHELL -l") });
        if let Some(host) = &host {
            create["host"] = json!(host);
        }
        runtime::call("terminal.create", create, 30)?;
        let target = if host.is_some() { format!("{session}@{name}") } else { session };
        return crate::commands::attach_command(Args { words: vec![target] }).map(|_| ());
    }
    if json {
        emit(&result);
        return Ok(());
    }
    println!("{name}:");
    for item in &items {
        let ready = item.get("installed").and_then(Value::as_bool) == Some(true) && item.get("signedIn").and_then(Value::as_bool) != Some(false);
        let fix = item.get("fix").and_then(Value::as_str).map(|fix| format!(" — {}", safe(fix))).unwrap_or_default();
        println!("  {} {}\t{}{fix}", if ready { "✓" } else { "✗" }, text(item, "name"), text(item, "detail"));
    }
    if items.iter().any(|item| item.get("signIn").and_then(Value::as_str).is_some() && item.get("signedIn").and_then(Value::as_bool) == Some(false)) {
        println!("Sign in there in a session of its own: orc host check{} --sign-in TOOL", host.map(|host| format!(" {host}")).unwrap_or_default());
    }
    Ok(())
}

/// Detects what `remote` is, then uploads and installs the runtime for its architecture and starts it.
fn install(remote: &Ssh, name: &str, port: &str, json: bool) -> Result<Probe> {
    progress(json, &format!("Checking {name} over SSH ({})", remote.destination));
    let probe = parse_probe(&remote.run(PROBE, &[])?);
    if probe.os != "Linux" {
        return Err(OrcError::new(format!("Orc installs its runtime on Linux hosts, and {name} runs {}. On a Mac, install Orc and join with `orc host join`.", safe(&probe.os))));
    }
    if !probe.systemd {
        return Err(OrcError::new(format!("{name} has no systemd user session, which runs Orc's runtime.")));
    }
    let arch = match probe.arch.as_str() {
        "x86_64" | "amd64" => "x64",
        "aarch64" | "arm64" => "arm64",
        other => return Err(OrcError::new(format!("Orc has no runtime for {name}'s {} processor.", safe(other)))),
    };
    let tarball = runtimes()?.join(format!("orc-runtime-linux-{arch}.tar.gz"));
    let data = std::fs::read(&tarball).map_err(|error| OrcError::new(format!("Cannot read {}: {error}", tarball.display())))?;
    let sum = Sha256::digest(&data).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    progress(json, &format!("Copying Orc's runtime to {name} ({} MB)", data.len() / 1_000_000));
    remote.upload(&data, UPLOAD)?;
    progress(json, &format!("Installing and starting it on {name}"));
    let output = remote.run(INSTALL, &[port, &sum])?;
    if output.lines().any(|line| line == "linger=off") && !json {
        eprintln!("orc: {name} stops Orc's runtime when you log out of it until lingering is on: sudo loginctl enable-linger $USER, there.");
    }
    Ok(probe)
}

/// Waits for `name` to answer through this runtime's group after an update, and returns the version it reports.
fn online(name: &str) -> Result<Option<String>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
    while std::time::Instant::now() < deadline {
        // The host answers this itself, so a link from before its restart cannot pass for it.
        if runtime::call("host.readiness", json!({ "host": name }), 30).is_ok() {
            let group = runtime::call("host.list", json!({}), 15)?;
            let host = hosts(&group).into_iter().find(|host| text(host, "name") == name);
            return Ok(host.and_then(|host| host.get("version").and_then(Value::as_str).map(str::to_string)));
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Err(OrcError::new(format!("{name}'s runtime started, but it did not answer through the group within 45 seconds.")))
}

/// Says why this computer cannot reach a new primary, and the firewall rule that may be missing.
fn unreachable(error: OrcError, probe: &Probe, name: &str, address: &str, port: u16) -> OrcError {
    match firewall_rule(&probe.firewall, port) {
        Some(rule) => OrcError::new(format!(
            "{name} runs Orc, but this computer cannot reach it at {address}:{port} ({}). Its firewall ({}) may block the port; allow it there with `{rule}`, or run this again with --open-port.",
            error.message, probe.firewall
        )),
        None => OrcError::new(format!("{name} runs Orc, but this computer cannot reach it at {address}:{port}: {}. Run this again once it can.", error.message)),
    }
}

fn open_firewall(remote: &Ssh, probe: &Probe, port: u16, name: &str) -> Result<()> {
    let Some(rule) = firewall_rule(&probe.firewall, port) else { return Ok(()) };
    eprintln!("Opening port {port}/tcp in {name}'s firewall; sudo may ask for your password there.");
    remote.interactive(&rule)
}

/// The command that lets other hosts reach the runtime's port through `firewall`, if it is one Orc knows.
fn firewall_rule(firewall: &str, port: u16) -> Option<String> {
    match firewall {
        // Both now and after a restart, without reloading the rules, which would drop containers' own.
        "firewalld" => Some(format!("sudo firewall-cmd --add-port={port}/tcp && sudo firewall-cmd --permanent --add-port={port}/tcp")),
        "ufw" => Some(format!("sudo ufw allow {port}/tcp")),
        _ => None,
    }
}

/// The address this member reaches its primary at, which a new member is given too.
fn primary_address(primary: &str) -> Result<String> {
    let connection = runtime::call("host.connection", json!({ "host": primary }), 15)?;
    let endpoint = text(&connection, "endpoint");
    endpoint_host(&endpoint).ok_or_else(|| OrcError::new(format!("Give the address the new host reaches {primary} at: --address ADDRESS")))
}

fn endpoint_host(endpoint: &str) -> Option<String> {
    let rest = endpoint.strip_prefix("ws://").or_else(|| endpoint.strip_prefix("wss://"))?;
    let authority = rest.split('/').next()?;
    let host = if let Some(bracketed) = authority.strip_prefix('[') { bracketed.split(']').next()? } else { authority.rsplit_once(':').map_or(authority, |(host, _)| host) };
    (!host.is_empty()).then(|| host.to_string())
}

/// The Linux runtimes beside this `orc` in Orc.app, or in ORC_LINUX_RUNTIMES.
fn runtimes() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("ORC_LINUX_RUNTIMES") {
        return Ok(PathBuf::from(dir));
    }
    let exe = std::env::current_exe().and_then(std::fs::canonicalize)?;
    let dir = exe.parent().map(|parent| parent.join("Linux")).filter(|dir| dir.is_dir());
    dir.ok_or_else(|| OrcError::new("This orc has no Linux runtime to install. Use the orc in Orc.app (Contents/Resources/orc), or set ORC_LINUX_RUNTIMES to a folder with orc-runtime-linux-*.tar.gz."))
}

/// How `ssh` reaches a host: `--ssh`, else how it was reached when added, else its name.
fn destination(name: &str, given: Option<String>) -> String {
    given.unwrap_or_else(|| destination_of(name))
}

fn destination_of(name: &str) -> String {
    destinations().get(name).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| name.to_string())
}

fn destinations_file() -> PathBuf {
    paths::config_dir().join("ssh-hosts.json")
}

fn destinations() -> Map<String, Value> {
    std::fs::read(destinations_file()).ok().and_then(|data| serde_json::from_slice::<Value>(&data).ok()).and_then(|value| value.as_object().cloned()).unwrap_or_default()
}

fn save_destinations(map: Map<String, Value>) -> Result<()> {
    std::fs::create_dir_all(paths::config_dir())?;
    let path = destinations_file();
    crate::pairing::write_private(&path, serde_json::to_string_pretty(&Value::Object(map))?.as_bytes())
        .map_err(|_| OrcError::new(format!("Cannot save {}.", path.display())))
}

fn remember(name: &str, destination: &str) -> Result<()> {
    let mut map = destinations();
    if destination == name {
        map.remove(name);
    } else {
        map.insert(name.into(), json!(destination));
    }
    save_destinations(map)
}

fn forget(name: &str) -> Result<()> {
    let mut map = destinations();
    if map.remove(name).is_some() {
        save_destinations(map)?;
    }
    Ok(())
}

/// One SSH destination, over one connection that every command of this `orc` shares.
struct Ssh {
    destination: String,
    control: String,
}

impl Ssh {
    fn new(destination: &str) -> Ssh {
        Ssh { destination: destination.to_string(), control: format!("/tmp/orc-ssh-{}-%C", std::process::id()) }
    }

    fn command(&self) -> Command {
        let mut command = Command::new("ssh");
        command.args(["-o", "ControlMaster=auto", "-o", &format!("ControlPath={}", self.control), "-o", "ControlPersist=30", "--", &self.destination]);
        command
    }

    /// Runs `script` in bash there with `args`, and returns what it prints. Arguments pass through the host's login
    /// shell, so they are names, numbers and addresses only.
    fn run(&self, script: &str, args: &[&str]) -> Result<String> {
        let mut child = self.command().args(["bash", "-s", "--"]).args(args)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
            .map_err(|error| OrcError::new(format!("Cannot run ssh: {error}")))?;
        child.stdin.take().unwrap().write_all(script.as_bytes())?;
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // The last few lines say why, past a host's warnings about its locale.
            let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with("perl: ") && !line.contains("locale")).collect();
            let reason = if lines.is_empty() { "it failed".to_string() } else { lines[lines.len().saturating_sub(3)..].join("; ") };
            return Err(OrcError::new(format!("On {}: {}", self.destination, safe(&reason))));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Writes `data` to `path` under the home folder there.
    fn upload(&self, data: &[u8], path: &str) -> Result<()> {
        let mut child = self.command().arg(format!("cat > {path}")).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()
            .map_err(|error| OrcError::new(format!("Cannot run ssh: {error}")))?;
        child.stdin.take().unwrap().write_all(data)?;
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(OrcError::new(format!("Cannot copy Orc's runtime to {}: {}", self.destination, safe(String::from_utf8_lossy(&output.stderr).trim()))));
        }
        Ok(())
    }

    /// Runs `command` there in a terminal of its own, for a password prompt.
    fn interactive(&self, command: &str) -> Result<()> {
        let status = self.command().args(["-t", "bash", "-c", &format!("'{command}'")]).status()?;
        if !status.success() {
            return Err(OrcError::new(format!("`{command}` failed on {}.", self.destination)));
        }
        Ok(())
    }
}

impl Drop for Ssh {
    fn drop(&mut self) {
        let _ = self.command().args(["-O", "exit"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

fn parse_probe(output: &str) -> Probe {
    let mut probe = Probe::default();
    for line in output.lines() {
        match line.split_once('=') {
            Some(("os", value)) => probe.os = value.trim().into(),
            Some(("arch", value)) => probe.arch = value.trim().into(),
            Some(("systemd", value)) => probe.systemd = value.trim() == "yes",
            Some(("firewall", value)) => probe.firewall = value.trim().into(),
            _ => {}
        }
    }
    probe
}

/// The JSON `orc --json` printed there, after whatever the host's login shell printed first.
fn parse_json(output: &str) -> Result<Value> {
    let start = if output.starts_with('{') { Some(0) } else { output.find("\n{").map(|index| index + 1) };
    start
        .and_then(|start| serde_json::from_str(&output[start..]).ok())
        .ok_or_else(|| OrcError::new("The host's orc answered something other than JSON."))
}

fn hosts(group: &Value) -> Vec<Value> {
    group.get("hosts").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn progress(json: bool, line: &str) {
    if !json {
        eprintln!("{line}…");
    }
}

fn check_name(name: &str) -> Result<()> {
    let valid = !name.is_empty() && name.len() <= 63 && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid { Ok(()) } else { Err(OrcError::new("Name a host with letters, digits, dots, dashes or underscores.")) }
}

fn check_address(address: &str) -> Result<()> {
    let valid = !address.is_empty() && address.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '[' | ']' | '%'));
    if valid { Ok(()) } else { Err(OrcError::new(format!("{} is not a host name or IP address.", safe(address)))) }
}

/// A pairing link, which goes into a script there between single quotes.
fn check_link(link: &str) -> Result<()> {
    if link.starts_with("orca://") && !link.contains('\'') && !link.chars().any(char::is_whitespace) {
        Ok(())
    } else {
        Err(OrcError::new("The primary did not return a pairing link."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_reads_what_the_host_is() {
        let probe = parse_probe("Welcome!\nos=Linux\narch=x86_64\nsystemd=yes\nfirewall=firewalld\n");
        assert_eq!(probe, Probe { os: "Linux".into(), arch: "x86_64".into(), systemd: true, firewall: "firewalld".into() });
    }

    #[test]
    fn a_member_tells_a_new_host_the_address_it_reaches_the_primary_at() {
        assert_eq!(endpoint_host("ws://192.168.1.20:6768").as_deref(), Some("192.168.1.20"));
        assert_eq!(endpoint_host("ws://home-server.lan:7000/").as_deref(), Some("home-server.lan"));
        assert_eq!(endpoint_host("ws://[fd00::2]:6768").as_deref(), Some("fd00::2"));
        assert_eq!(endpoint_host("https://example.com"), None);
    }

    #[test]
    fn the_firewall_rule_opens_the_port_without_reloading() {
        assert_eq!(firewall_rule("firewalld", 6768).unwrap(), "sudo firewall-cmd --add-port=6768/tcp && sudo firewall-cmd --permanent --add-port=6768/tcp");
        assert_eq!(firewall_rule("ufw", 7000).unwrap(), "sudo ufw allow 7000/tcp");
        assert_eq!(firewall_rule("none", 6768), None);
    }

    #[test]
    fn names_addresses_and_links_that_reach_a_shell_are_checked() {
        assert!(check_name("build-box.2").is_ok());
        for name in ["", "-x", "a b", "a;b", "a'b"] {
            assert!(check_name(name).is_err(), "{name}");
        }
        assert!(check_address("192.168.1.20").is_ok() && check_address("[fd00::2]").is_ok() && check_address("box.lan").is_ok());
        assert!(check_address("box;rm").is_err());
        assert!(check_link("orca://pair?code=abc-_123").is_ok());
        assert!(check_link("orca://pair?code=a'b").is_err());
    }

    #[test]
    fn the_hosts_orc_answer_is_read_past_what_the_login_shell_prints() {
        assert_eq!(parse_json("motd\n{\"link\":\"x\"}\n").unwrap()["link"], "x");
        assert_eq!(parse_json("motd\n{\n  \"name\": \"y\"\n}\n").unwrap()["name"], "y");
    }
}
