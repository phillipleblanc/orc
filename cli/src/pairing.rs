use crate::error::{OrcError, Result};
use crate::paths;
use base64::Engine;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// A grant to a runtime's WebSocket: where it listens, the device token and the runtime's public key, which the
/// connection pins. Orc's own grant to this profile's runtime is `connection.json` in its configuration directory.
#[derive(Debug, Clone)]
pub struct Pairing {
    pub endpoint: String,
    pub device_token: String,
    pub public_key_b64: String,
    pub scope: Option<String>,
}

impl Pairing {
    /// A runtime-scope `orca://pair?code=` link.
    pub fn parse(input: &str) -> Result<Pairing> {
        let invalid = || OrcError::new("Invalid runtime access link.");
        let input = input.trim();
        if input.len() > 32768 || !input.starts_with("orca://pair") {
            return Err(invalid());
        }
        let code = input
            .split(|c| c == '?' || c == '&' || c == '#')
            .find_map(|part| part.strip_prefix("code="))
            .ok_or_else(invalid)?;
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(code.trim_end_matches('='))
            .map_err(|_| invalid())?;
        let value: Value = serde_json::from_slice(&decoded).map_err(|_| invalid())?;
        let pairing = Pairing::from_value(&value).ok_or_else(invalid)?;
        let scheme_ok = pairing.endpoint.starts_with("ws://") || pairing.endpoint.starts_with("wss://");
        let key_ok = B64.decode(&pairing.public_key_b64).map(|key| key.len() == 32).unwrap_or(false);
        if !scheme_ok || !key_ok || pairing.device_token.is_empty() || pairing.scope.as_deref().map_or(false, |s| s != "runtime") {
            return Err(invalid());
        }
        Ok(pairing)
    }

    pub fn from_value(value: &Value) -> Option<Pairing> {
        Some(Pairing {
            endpoint: value.get("endpoint")?.as_str()?.to_string(),
            device_token: value.get("deviceToken")?.as_str()?.to_string(),
            public_key_b64: value.get("publicKeyB64")?.as_str()?.to_string(),
            scope: value.get("scope").and_then(Value::as_str).map(str::to_string),
        })
    }

    pub fn public_key(&self) -> Vec<u8> {
        B64.decode(&self.public_key_b64).unwrap_or_default()
    }

    /// Orc's grant to `profile`'s runtime, from `connection.json`.
    pub fn load(profile: &Path) -> Result<Pairing> {
        let path = paths::config_dir().join("connection.json");
        let value: Value = fs::read(&path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .ok_or_else(|| OrcError::new("Runtime access is not set up yet. Run `orc status` to start the runtime."))?;
        let pairing = Pairing::from_value(&value)
            .ok_or_else(|| OrcError::new("Runtime access is not set up yet. Run `orc status` to start the runtime."))?;
        if let Some(saved) = value.get("profilePath").and_then(Value::as_str) {
            if paths::resolved(Path::new(saved)) != paths::resolved(profile) {
                return Err(OrcError::new("The saved connection belongs to another runtime profile."));
            }
        }
        if pairing.public_key_b64 != server_key(profile)? {
            return Err(OrcError::new("The saved connection does not match this runtime's server key."));
        }
        Ok(pairing)
    }

    pub fn save(&self, profile: &Path) -> Result<()> {
        let directory = paths::config_dir();
        fs::create_dir_all(&directory)?;
        let mut record = json!({ "endpoint": self.endpoint, "deviceToken": self.device_token, "publicKeyB64": self.public_key_b64,
                                 "profilePath": paths::resolved(profile).to_string_lossy() });
        if let Some(scope) = &self.scope { record["scope"] = json!(scope) }
        write_private(&directory.join("connection.json"), &serde_json::to_vec(&record)?)
    }
}

/// The runtime's public key, which every connection to it pins.
pub fn server_key(profile: &Path) -> Result<String> {
    let data = fs::read(profile.join("orca-e2ee-keypair.json")).map_err(|_| OrcError::new("Cannot read the runtime server key."))?;
    let value: Value = serde_json::from_slice(&data).map_err(|_| OrcError::new("Cannot read the runtime server key."))?;
    let key = value.get("publicKeyB64").and_then(Value::as_str).unwrap_or_default().to_string();
    if B64.decode(&key).map(|k| k.len() == 32).unwrap_or(false) { Ok(key) } else { Err(OrcError::new("Cannot read the runtime server key.")) }
}

/// Replaces `path` with `data` in one rename, readable only by its owner.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let temporary = path.with_file_name(format!(".{}-{}", path.file_name().unwrap().to_string_lossy(), crate::util::uuid()));
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
        file.write_all(data)?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(|_| OrcError::new(format!("Cannot save {}.", path.file_name().unwrap().to_string_lossy())))
}
