//! This host's runtime: its metadata, its owner-only local socket, and starting it when nothing serves the profile.
//! In a sandboxed agent's machine every request goes through the machine's bridge instead.

use crate::error::{OrcError, Result};
use crate::fail;
use crate::pairing::{self, Pairing};
use crate::paths;
use crate::util;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The socket a sandboxed agent's machine reaches Orc through; the bridge acts as the machine's agent.
pub const BRIDGE: &str = "/run/orc/orc.sock";
const CAPABILITIES: [&str; 3] = ["terminal.binary-stream.v1", "terminal.multiplex.v1", "orc.agents.v1"];
const MAX_RESPONSE: usize = 16 << 20;

pub fn bridged() -> bool {
    Path::new(BRIDGE).exists()
}

#[derive(Debug, Clone)]
pub struct Metadata {
    pub runtime_id: String,
    pub auth_token: String,
    transports: Vec<(String, String)>,
}

impl Metadata {
    /// The profile's metadata, or None while no runtime has published it.
    pub fn load(profile: &Path) -> Result<Option<Metadata>> {
        let path = profile.join("orca-runtime.json");
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                fail!("Cannot read runtime metadata at {}. Check file permissions.", path.display())
            }
            Err(_) => return Ok(None),
        };
        let Ok(value) = serde_json::from_slice::<Value>(&data) else { return Ok(None) };
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        let (Some(runtime_id), Some(auth_token)) = (text("runtimeId"), text("authToken")) else { return Ok(None) };
        let mut transports = Vec::new();
        let listed = value.get("transports").and_then(Value::as_array).cloned().unwrap_or_default();
        for entry in listed.iter().chain(value.get("transport")) {
            if let (Some(kind), Some(endpoint)) = (entry.get("kind").and_then(Value::as_str), entry.get("endpoint").and_then(Value::as_str)) {
                transports.push((kind.to_string(), endpoint.to_string()));
            }
        }
        Ok(Some(Metadata { runtime_id, auth_token, transports }))
    }

    pub fn endpoint(&self, kind: &str) -> Result<String> {
        self.transports
            .iter()
            .find(|(k, _)| k == kind)
            .map(|(_, endpoint)| endpoint.clone())
            .ok_or_else(|| OrcError::new(format!("The running runtime has no {kind} transport.")))
    }
}

/// A connection to the runtime's local socket, which knows the runtime by its metadata.
pub struct LocalSocket {
    pub metadata: Metadata,
    reader: BufReader<UnixStream>,
    stream: UnixStream,
}

impl LocalSocket {
    fn open(metadata: Metadata, timeout: u64) -> Result<Option<LocalSocket>> {
        let path = metadata.endpoint("unix")?;
        match UnixStream::connect(&path) {
            Ok(stream) => {
                let socket = LocalSocket { metadata, reader: BufReader::new(stream.try_clone()?), stream };
                socket.set_timeout(timeout);
                Ok(Some(socket))
            }
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT) | Some(libc::ECONNREFUSED)) => Ok(None),
            Err(error) => fail!("Cannot connect to the runtime: {error}."),
        }
    }

    /// Limits each blocking read and write on the socket to `seconds`.
    pub fn set_timeout(&self, seconds: u64) {
        let duration = Some(Duration::from_secs(seconds.max(1)));
        let _ = self.stream.set_read_timeout(duration);
        let _ = self.stream.set_write_timeout(duration);
    }

    /// One request and its response.
    pub fn exchange(&mut self, method: &str, params: Value, timeout: u64) -> Result<Value> {
        let id = util::uuid();
        let request = json!({ "id": id, "authToken": self.metadata.auth_token, "method": method, "params": params });
        self.set_timeout(timeout);
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        self.stream.write_all(&line).map_err(|_| OrcError::new(format!("The runtime disconnected during {method}.")))?;
        let deadline = Instant::now() + Duration::from_secs(timeout);
        loop {
            let response = read_line(&mut self.reader, method, deadline)?;
            if response.get("_keepalive").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if response.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                fail!("Mismatched runtime response.");
            }
            if let Some(runtime) = response.pointer("/_meta/runtimeId").and_then(Value::as_str) {
                if runtime != self.metadata.runtime_id {
                    fail!("The runtime restarted during the request.");
                }
            }
            return result(response);
        }
    }
}

fn read_line(reader: &mut BufReader<UnixStream>, method: &str, deadline: Instant) -> Result<Value> {
    let mut line = Vec::new();
    loop {
        if Instant::now() >= deadline {
            fail!("Runtime request timed out.");
        }
        let before = line.len();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => fail!("The runtime disconnected or timed out during {method}. Check its result before retrying a creation."),
            Ok(_) if line.ends_with(b"\n") => return Ok(serde_json::from_slice(&line[..line.len() - 1])?),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                if line.len() == before {
                    fail!("The runtime disconnected or timed out during {method}. Check its result before retrying a creation.");
                }
            }
            Err(_) => fail!("The runtime disconnected or timed out during {method}. Check its result before retrying a creation."),
        }
        if line.len() > MAX_RESPONSE {
            fail!("Runtime response exceeds 16 MiB.");
        }
    }
}

/// The result of a response, or its error as an `OrcError` carrying the runtime's code.
pub fn result(response: Value) -> Result<Value> {
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = response.get("error");
        let message = error.and_then(|e| e.get("message")).and_then(Value::as_str).unwrap_or("The runtime rejected the request.");
        let code = error.and_then(|e| e.get("code")).and_then(Value::as_str).unwrap_or("");
        return Err(OrcError { message: message.to_string(), code: (!code.is_empty()).then(|| code.to_string()) });
    }
    Ok(match response.get("result") {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        _ => json!({}),
    })
}

/// Who a request acts for: the session running `orc`, as the parameter each such method names it by.
fn with_caller(method: &str, mut params: Value) -> Value {
    let caller = std::env::var("ORC_SESSION_NAME").ok().filter(|name| !name.is_empty());
    let key = match method {
        "agent.send" => "from",
        "agent.spawn" => "parent",
        "wake.create" | "wake.list" | "wake.cancel" | "notify.post" => "name",
        _ => return params,
    };
    if let Some(map) = params.as_object_mut() {
        match (&caller, method) {
            (Some(name), _) => { map.insert(key.into(), json!(name)); }
            (None, "agent.send") => { map.insert(key.into(), json!(util::user_name())); }
            _ => {}
        }
    }
    params
}

/// A request of this host's runtime, starting it first if need be; in a sandboxed agent's machine, of Orc through
/// the machine's bridge, which names the machine's agent as the caller itself.
pub fn call(method: &str, params: Value, timeout: u64) -> Result<Value> {
    if bridged() {
        return call_bridge(method, params, timeout);
    }
    let mut socket = Starter::new().connect(timeout)?;
    socket.exchange(method, with_caller(method, params), timeout)
}

fn call_bridge(method: &str, params: Value, timeout: u64) -> Result<Value> {
    let stream = UnixStream::connect(BRIDGE).map_err(|error| OrcError::new(format!("cannot reach Orc through {BRIDGE}: {error}")))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(timeout.max(1))));
    let mut line = serde_json::to_vec(&json!({ "id": util::uuid(), "method": method, "params": params }))?;
    line.push(b'\n');
    (&stream).write_all(&line)?;
    let mut reader = BufReader::new(stream);
    let mut response = Vec::new();
    match reader.read_until(b'\n', &mut response) {
        Ok(0) => fail!("Orc disconnected during {method}"),
        Ok(_) => result(serde_json::from_slice(&response)?),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
            fail!("Orc did not answer {method} in time")
        }
        Err(error) => Err(error.into()),
    }
}

/// Reuses the selected profile's runtime, or starts it headlessly, and makes sure Orc can attach to it.
pub struct Starter {
    pub profile: PathBuf,
    state: PathBuf,
}

impl Starter {
    pub fn new() -> Starter {
        let profile = paths::resolved(&paths::runtime_dir());
        let digest = Sha256::digest(profile.to_string_lossy().as_bytes());
        let key: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        Starter { state: paths::config_dir().join("runtimes").join(key), profile }
    }

    pub fn connect(&self, timeout: u64) -> Result<LocalSocket> {
        if let Some(socket) = self.existing(timeout)? {
            if self.has_access() {
                return Ok(socket);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        create_private_dir(&self.state)?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(self.state.join("startup.lock"))
            .map_err(|_| OrcError::new(format!("Cannot coordinate runtime startup at {}. Check folder permissions.", self.state.display())))?;
        use std::os::fd::AsRawFd;
        while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error().raw_os_error();
            if error != Some(libc::EWOULDBLOCK) && error != Some(libc::EINTR) {
                fail!("Cannot lock runtime startup at {}.", self.state.display());
            }
            if Instant::now() >= deadline {
                return Err(self.startup_error("Another Orc client is still starting the runtime"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if self.existing(timeout)?.is_none() && !self.frontend_is_starting() {
            self.launch()?;
        }
        while Instant::now() < deadline {
            // Each probe of a runtime that is still starting waits at most 3 s; the caller's timeout applies once it answers.
            if let Some(mut socket) = self.existing(3)? {
                socket.set_timeout(timeout);
                if !self.has_access() {
                    self.create_access(&mut socket, timeout)?;
                }
                let _ = fs::remove_file(self.state.join("launch.json"));
                return Ok(socket);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(self.startup_error("The runtime did not become ready in time"))
    }

    fn has_access(&self) -> bool {
        Pairing::load(&self.profile).is_ok()
    }

    /// Orc's own device grant, issued over the owner-only local socket, named after this computer.
    fn create_access(&self, socket: &mut LocalSocket, timeout: u64) -> Result<()> {
        let result = socket.exchange("slim.pairing.create", json!({ "scope": "runtime", "name": computer_name(), "kind": "app" }), timeout)?;
        let pairing = Pairing::parse(result.get("link").and_then(Value::as_str).unwrap_or(""))?;
        let host = crate::url::Url::parse(&pairing.endpoint).map(|url| url.host).unwrap_or_default();
        if pairing.scope.as_deref() != Some("runtime") || host != "127.0.0.1" || pairing.public_key_b64 != pairing::server_key(&self.profile)? {
            fail!("The runtime returned access for another server or endpoint. No credentials were saved.");
        }
        pairing.save(&self.profile)
    }

    fn existing(&self, timeout: u64) -> Result<Option<LocalSocket>> {
        let Some(metadata) = Metadata::load(&self.profile)? else { return Ok(None) };
        let Some(mut socket) = LocalSocket::open(metadata, timeout)? else { return Ok(None) };
        let status = socket.exchange("status.get", json!({}), timeout)?;
        let capabilities: Vec<&str> =
            status.get("capabilities").and_then(Value::as_array).map(|list| list.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let compatible = status.get("runtimeId").and_then(Value::as_str) == Some(socket.metadata.runtime_id.as_str())
            && status.get("runtimeProtocolVersion").and_then(Value::as_i64) == Some(3)
            && CAPABILITIES.iter().all(|needed| capabilities.contains(needed));
        if !compatible {
            fail!("The running runtime is incompatible with this Orc. Restart it after updating Orc; sessions keep running.");
        }
        Ok(Some(socket))
    }

    /// A frontend holds `frontend.lock` from the moment it starts, before it publishes its metadata.
    fn frontend_is_starting(&self) -> bool {
        let Ok(text) = fs::read_to_string(self.profile.join("frontend.lock")) else { return false };
        let Ok(pid) = text.trim().parse::<i32>() else { return false };
        pid > 0 && (unsafe { libc::kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
    }

    fn launch(&self) -> Result<()> {
        let record = self.state.join("launch.json");
        // A failing runtime must not be relaunched on every request.
        if let Some(created) = fs::read(&record).ok().and_then(|data| serde_json::from_slice::<Value>(&data).ok()).and_then(|v| v.get("createdAt").and_then(Value::as_f64)) {
            if now_seconds() - created < 30.0 {
                return Err(self.startup_error("The runtime exited before becoming ready; startup will retry shortly"));
            }
        }
        let executable = resolve_executable()?;
        create_private_dir(&self.profile)?;
        let log = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.state.join("backend.log"))
            .map_err(|_| self.startup_error("Cannot open the runtime log"))?;
        let pid = spawn::start(&executable, &self.profile, &log, launch_environment()).map_err(|error| self.startup_error(&error.message))?;
        // Reap the runtime if it exits while this process still runs.
        std::thread::spawn(move || unsafe {
            let mut status = 0;
            while libc::waitpid(pid, &mut status, 0) == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {}
        });
        pairing::write_private(&record, &serde_json::to_vec(&json!({ "pid": pid, "createdAt": now_seconds() }))?)
    }

    fn startup_error(&self, message: &str) -> OrcError {
        OrcError::new(format!("{message}. See {}.", self.state.join("backend.log").display()))
    }
}

/// The metadata of the runtime serving this profile, started if need be.
pub fn ensure_running() -> Result<Metadata> {
    Ok(Starter::new().connect(3)?.metadata)
}

fn now_seconds() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn create_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path).map_err(|error| OrcError::new(format!("Cannot create {}: {error}", path.display())))
}

/// The runtime to start: `ORC_RUNTIME_EXECUTABLE`, or the one bundled with Orc.app beside this command.
fn resolve_executable() -> Result<Launch> {
    if let Ok(path) = std::env::var("ORC_RUNTIME_EXECUTABLE") {
        if !path.is_empty() {
            if !path.starts_with('/') || !is_executable(Path::new(&path)) {
                fail!("ORC_RUNTIME_EXECUTABLE must be an absolute path to an executable. Unset it to use Orc's bundled runtime.");
            }
            return Ok(Launch { runtime: PathBuf::from(path), helper: None });
        }
    }
    if !cfg!(target_os = "macos") {
        fail!("Orc's runtime is not running here ({}). Start it with `systemctl --user start orc-runtime`.", paths::runtime_dir().display());
    }
    let bundle = host_bundle()?;
    let runtime = bundle.join("Contents/Resources/Runtime/orc-runtime");
    if !is_executable(&runtime) {
        fail!("The bundled runtime is missing from {}. Reinstall Orc.", runtime.display());
    }
    let helper = bundle.join("Contents/Helpers/Orc Runtime.helper");
    if !is_executable(&helper.join("Contents/MacOS/Orc Runtime")) {
        fail!("Orc Runtime is missing from {}. Reinstall Orc.", helper.display());
    }
    Ok(Launch { runtime, helper: Some(helper) })
}

pub struct Launch {
    pub runtime: PathBuf,
    /// Orc Runtime.app, which the bundled runtime runs under with responsibility disclaimed, so that macOS attributes
    /// its privacy permissions, such as Local Network, and those of every session to that app.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub helper: Option<PathBuf>,
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// This command's executable, with symlinks resolved.
pub fn current_executable() -> PathBuf {
    std::env::current_exe().map(|path| paths::resolved(&path)).unwrap_or_else(|_| PathBuf::from("orc"))
}

/// The Orc.app containing this command.
fn host_bundle() -> Result<PathBuf> {
    let actual = current_executable();
    let parent = actual.parent().unwrap_or(Path::new("/"));
    let contents = parent.parent().unwrap_or(Path::new("/"));
    let folder = parent.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let bundle = contents.parent().unwrap_or(Path::new("/"));
    if contents.file_name().and_then(|n| n.to_str()) != Some("Contents")
        || !["MacOS", "Resources"].contains(&folder)
        || bundle.extension().and_then(|e| e.to_str()) != Some("app")
    {
        fail!("The bundled runtime is unavailable. Run the installed Orc app or its linked CLI, or set ORC_RUNTIME_EXECUTABLE for development.");
    }
    Ok(bundle.to_path_buf())
}

/// The runtime must not inherit the identity of a session or agent that ran `orc`.
fn launch_environment() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(key, _)| {
            key == "ORC_CONFIG_DIR"
                || !(key.starts_with("ORC_") || key.starts_with("ORCA_") || key == "NODE_OPTIONS" || key == "NODE_REPL_EXTERNAL_MODULE")
        })
        .collect()
}

/// The name this computer's grant gets: the Mac's name, or the host name.
fn computer_name() -> String {
    if cfg!(target_os = "macos") {
        if let Ok(output) = std::process::Command::new("/usr/sbin/scutil").args(["--get", "ComputerName"]).output() {
            let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if output.status.success() && !name.is_empty() {
                return name;
            }
        }
    }
    util::host_name().unwrap_or_else(|| "Orc".into())
}

/// Copies Orc Runtime.app to `runtime-apps/DIGEST/` in the profile, named for its contents. A copy is never replaced
/// or removed: macOS attributes every session to the copy its runtime ran under, for as long as the session runs.
#[cfg(target_os = "macos")]
pub fn install_runtime_app(source: &Path, profile: &Path) -> Result<PathBuf> {
    let mut files = Vec::new();
    collect_files(source, Path::new(""), &mut files)?;
    files.sort();
    let mut hash = Sha256::new();
    for relative in &files {
        hash.update(relative.as_bytes());
        hash.update([0u8]);
        hash.update(fs::read(source.join(relative))?);
    }
    let digest: String = hash.finalize()[..8].iter().map(|b| format!("{b:02x}")).collect();
    let directory = profile.join("runtime-apps").join(digest);
    let app = directory.join("Orc Runtime.app");
    if app.exists() {
        return Ok(app);
    }
    create_private_dir(&directory)?;
    let temporary = directory.join(format!(".Orc Runtime.app.{}.tmp", std::process::id()));
    let _ = fs::remove_dir_all(&temporary);
    let copied = std::process::Command::new("/bin/cp").arg("-R").arg(source).arg(&temporary).status()?;
    if !copied.success() {
        fail!("Cannot copy Orc Runtime to {}.", directory.display());
    }
    if let Err(error) = fs::rename(&temporary, &app) {
        let _ = fs::remove_dir_all(&temporary);
        if !app.exists() {
            return Err(error.into());
        }
    }
    Ok(app)
}

/// The regular files under `root`, as paths relative to it; links are neither followed nor listed.
#[cfg(target_os = "macos")]
fn collect_files(root: &Path, relative: &Path, files: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_files(root, &path, files)?;
        } else if kind.is_file() {
            files.push(path.to_string_lossy().into_owned());
        }
    }
    Ok(())
}

mod spawn {
    use super::*;

    /// Starts the runtime in a session of its own, with standard output and error in `log`.
    #[cfg(target_os = "macos")]
    pub fn start(launch: &Launch, profile: &Path, log: &fs::File, env: Vec<(String, String)>) -> Result<i32> {
        use std::ffi::CString;
        use std::os::fd::AsRawFd;
        let runtime = [launch.runtime.to_string_lossy().into_owned(), "--profile".into(), profile.to_string_lossy().into_owned()];
        let mut arguments: Vec<String> = Vec::new();
        if let Some(helper) = &launch.helper {
            let app = install_runtime_app(helper, profile)?;
            register(&app, log);
            arguments.push(app.join("Contents/MacOS/Orc Runtime").to_string_lossy().into_owned());
            arguments.push("--".into());
        }
        arguments.extend(runtime);
        let argv: Vec<CString> = arguments.iter().map(|a| CString::new(a.as_str()).unwrap()).collect();
        let envp: Vec<CString> = env.iter().filter_map(|(k, v)| CString::new(format!("{k}={v}")).ok()).collect();
        let mut argv_ptrs: Vec<*mut libc::c_char> = argv.iter().map(|a| a.as_ptr() as *mut _).collect();
        argv_ptrs.push(std::ptr::null_mut());
        let mut envp_ptrs: Vec<*mut libc::c_char> = envp.iter().map(|a| a.as_ptr() as *mut _).collect();
        envp_ptrs.push(std::ptr::null_mut());
        let cwd = CString::new(profile.to_string_lossy().as_bytes()).unwrap();
        let null = CString::new("/dev/null").unwrap();
        unsafe {
            let mut attrs: libc::posix_spawnattr_t = std::mem::zeroed();
            let mut actions: libc::posix_spawn_file_actions_t = std::mem::zeroed();
            let mut status = libc::posix_spawnattr_init(&mut attrs);
            if status != 0 {
                fail!("Could not launch the runtime: {}", std::io::Error::from_raw_os_error(status));
            }
            if launch.helper.is_some() {
                let symbol = CString::new("responsibility_spawnattrs_setdisclaim").unwrap();
                let function = libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr());
                if !function.is_null() {
                    let disclaim: extern "C" fn(*mut libc::posix_spawnattr_t, libc::c_int) -> libc::c_int = std::mem::transmute(function);
                    status = disclaim(&mut attrs, 1);
                }
            }
            if status == 0 {
                status = libc::posix_spawn_file_actions_init(&mut actions);
            }
            let fd = log.as_raw_fd();
            // A separate session survives this command and its terminal.
            const SETSID: libc::c_short = 0x0400;
            const CLOEXEC_DEFAULT: libc::c_short = 0x4000;
            if status == 0 { status = libc::posix_spawnattr_setflags(&mut attrs, SETSID | CLOEXEC_DEFAULT); }
            if status == 0 { status = libc::posix_spawn_file_actions_addopen(&mut actions, 0, null.as_ptr(), libc::O_RDONLY, 0); }
            if status == 0 { status = libc::posix_spawn_file_actions_adddup2(&mut actions, fd, 1); }
            if status == 0 { status = libc::posix_spawn_file_actions_adddup2(&mut actions, fd, 2); }
            if status == 0 { status = posix_spawn_file_actions_addchdir_np(&mut actions, cwd.as_ptr()); }
            let mut pid: libc::pid_t = 0;
            if status == 0 {
                status = libc::posix_spawn(&mut pid, argv[0].as_ptr(), &actions, &attrs, argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
            }
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attrs);
            if status != 0 {
                fail!("Could not launch the runtime: {}", std::io::Error::from_raw_os_error(status));
            }
            Ok(pid)
        }
    }

    #[cfg(target_os = "macos")]
    extern "C" {
        fn posix_spawn_file_actions_addchdir_np(actions: *mut libc::posix_spawn_file_actions_t, path: *const libc::c_char) -> libc::c_int;
    }

    /// macOS finds an app's permissions through Launch Services, which knows a copy only once it is registered.
    #[cfg(target_os = "macos")]
    fn register(app: &Path, log: &fs::File) {
        #[link(name = "CoreFoundation", kind = "framework")]
        extern "C" {
            fn CFURLCreateFromFileSystemRepresentation(allocator: *const libc::c_void, buffer: *const u8, length: isize, directory: u8) -> *const libc::c_void;
            fn CFRelease(object: *const libc::c_void);
        }
        #[link(name = "CoreServices", kind = "framework")]
        extern "C" {
            fn LSRegisterURL(url: *const libc::c_void, update: u8) -> i32;
        }
        let path = app.to_string_lossy();
        let status = unsafe {
            let url = CFURLCreateFromFileSystemRepresentation(std::ptr::null(), path.as_ptr(), path.len() as isize, 1);
            if url.is_null() {
                -1
            } else {
                let status = LSRegisterURL(url, 1);
                CFRelease(url);
                status
            }
        };
        if status != 0 {
            let _ = (&*log).write_all(
                format!("orc: cannot register {path} with Launch Services (error {status}); sessions may not reach the local network\n").as_bytes(),
            );
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn start(launch: &Launch, profile: &Path, log: &fs::File, env: Vec<(String, String)>) -> Result<i32> {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new(&launch.runtime);
        command
            .arg("--profile")
            .arg(profile)
            .current_dir(profile)
            .env_clear()
            .envs(env)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?);
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = command.spawn().map_err(|error| OrcError::new(format!("Could not launch the runtime: {error}")))?;
        Ok(child.id() as i32)
    }
}
