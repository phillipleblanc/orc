//! Other hosts of this runtime's group, which this computer reaches through its own runtime.

use crate::error::Result;
use crate::runtime;
use serde_json::{json, Value};
use std::sync::Mutex;

/// Whether this runtime's group has a host of that name.
pub fn in_group(name: &str) -> Result<bool> {
    let result = runtime::call("host.connection", json!({ "host": name }), 15)?;
    Ok(result.get("known").and_then(Value::as_bool) == Some(true))
}

/// The host this process's requests are for, when it is another host of the group. A process chooses it once, before
/// it makes any request.
static REMOTE: Mutex<Option<String>> = Mutex::new(None);

/// Sends this process's requests to `name`, which must be a host of the group.
pub fn use_remote(name: &str) -> Result<()> {
    if !in_group(name)? {
        crate::fail!("No host named '{name}' is in this runtime's group.");
    }
    *REMOTE.lock().unwrap() = Some(name.to_string());
    Ok(())
}

pub fn current_remote() -> Option<String> {
    REMOTE.lock().unwrap().clone()
}

/// A request of the runtime this process works with: this host's, or another host's through this host's runtime.
pub fn call(method: &str, params: Value, timeout: u64) -> Result<Value> {
    match current_remote() {
        // The runtime waits for the other host at least a minute, and longer for a request that says it takes longer.
        Some(host) => runtime::call("host.call", json!({ "host": host, "method": method, "params": params }), timeout.max(60) + 30),
        None => runtime::call(method, params, timeout),
    }
}
