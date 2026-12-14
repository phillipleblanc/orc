//! Other hosts' runtimes: a host of this runtime's group, which this computer reaches directly, or a Mac saved from a
//! pairing link (`ORC_CONFIG_DIR/hosts`).

use crate::error::{OrcError, Result};
use crate::fail;
use crate::pairing::Pairing;
use crate::paths;
use crate::runtime;
use crate::ws::{Connection, Event};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct RemoteHost {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub public_key_b64: String,
    pub device_token: String,
    /// A host of this runtime's group, rather than a Mac saved from a pairing link.
    pub in_group: bool,
}

impl RemoteHost {
    pub fn pairing(&self) -> Pairing {
        Pairing { endpoint: self.endpoint.clone(), device_token: self.device_token.clone(), public_key_b64: self.public_key_b64.clone(), scope: Some("runtime".into()) }
    }
}

/// A host of this runtime's group that this computer reaches directly, with the grant the runtime holds for it; None
/// when the group has no host of that name.
pub fn group(name: &str) -> Result<Option<RemoteHost>> {
    let result = runtime::call("host.connection", json!({ "host": name }), 15)?;
    if result.get("known").and_then(Value::as_bool) != Some(true) {
        return Ok(None);
    }
    if let Some(error) = result.get("error").and_then(Value::as_str) {
        fail!("{error}");
    }
    let field = |key: &str| result.get(key).and_then(Value::as_str).map(str::to_string);
    let (Some(endpoint), Some(device_token), Some(public_key_b64)) = (field("endpoint"), field("deviceToken"), field("publicKeyB64")) else {
        fail!("The runtime did not say how to reach {name}.");
    };
    // A stable id per host name, as Orc.app keys what it keeps about the host's sessions.
    let mut digest: [u8; 16] = Sha256::digest(format!("orc-group-host:{name}").as_bytes())[..16].try_into().unwrap();
    digest[6] = (digest[6] & 0x0f) | 0x50;
    digest[8] = (digest[8] & 0x3f) | 0x80;
    let hex: String = digest.iter().map(|b| format!("{b:02X}")).collect();
    let id = format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32]);
    Ok(Some(RemoteHost { id, name: name.to_string(), endpoint, public_key_b64, device_token, in_group: true }))
}

/// A host by id or name: a Mac saved from a pairing link, which needs no runtime here, or one of this runtime's group.
pub fn named(name: &str) -> Result<RemoteHost> {
    let mut saved: Vec<RemoteHost> = saved()?.into_iter().filter(|host| host.name == name || host.id == name).collect();
    if saved.len() > 1 {
        fail!("More than one paired Mac is named '{name}'. Use its id.");
    }
    if let Some(host) = saved.pop() {
        return Ok(host);
    }
    match group(name)? {
        Some(host) => Ok(host),
        None => fail!("No host named '{name}' is in this runtime's group or paired with Orc."),
    }
}

fn saved() -> Result<Vec<RemoteHost>> {
    let Ok(entries) = std::fs::read_dir(paths::config_dir().join("hosts")) else { return Ok(Vec::new()) };
    let mut hosts = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let value: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        hosts.push(RemoteHost { id: field("id"), name: field("name"), endpoint: field("endpoint"), public_key_b64: field("publicKeyB64"), device_token: field("deviceToken"), in_group: false });
    }
    Ok(hosts)
}

/// The runtime this process works with: this host's own, or another host's. A process chooses it once, before it
/// makes any request.
static REMOTE: Mutex<Option<(RemoteHost, Option<Arc<Connection>>)>> = Mutex::new(None);

pub fn use_remote(host: RemoteHost) {
    *REMOTE.lock().unwrap() = Some((host, None));
}

pub fn current_remote() -> Option<RemoteHost> {
    REMOTE.lock().unwrap().as_ref().map(|(host, _)| host.clone())
}

/// A request of the runtime this process works with: over the local socket for this host's, over the WebSocket of
/// the other host otherwise.
pub fn call(method: &str, params: Value, timeout: u64) -> Result<Value> {
    let connection = {
        let mut remote = REMOTE.lock().unwrap();
        let Some((host, connection)) = remote.as_mut() else {
            drop(remote);
            return runtime::call(method, params, timeout);
        };
        match connection {
            Some(open) if !open.is_closed() => open.clone(),
            _ => {
                let opened = Connection::open(&host.endpoint, &host.pairing(), |_: Event| {})
                    .map_err(|error| refused(error, host))?;
                check_compatible(&opened, &host.name)?;
                *connection = Some(opened.clone());
                opened
            }
        }
    };
    connection.request(method, params, timeout)
}

pub fn refused(error: OrcError, host: &RemoteHost) -> OrcError {
    let name = &host.name;
    match error.code.as_deref() {
        Some("unauthorized") if host.in_group => OrcError::new(format!("{name} refused this computer. Join its group again with a new invite: `orc host join`.")),
        Some("unauthorized") => OrcError::new(format!("{name} refused this Mac. Pair it again from Orc's Host menu, with a new link from that Mac.")),
        _ => error,
    }
}

/// The protocol and capabilities Orc needs of another host's runtime, as it requires of its own.
pub fn check_compatible(connection: &Connection, name: &str) -> Result<()> {
    let status = connection.request("status.get", json!({}), 15)?;
    let capabilities: Vec<&str> = status.get("capabilities").and_then(Value::as_array).map(|l| l.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    if status.get("runtimeProtocolVersion").and_then(Value::as_i64) != Some(3)
        || !["terminal.binary-stream.v1", "terminal.multiplex.v1", "orc.agents.v1"].iter().all(|c| capabilities.contains(c))
    {
        fail!("{name}'s Orc is too old or too new for this one. Update Orc on both.");
    }
    Ok(())
}
