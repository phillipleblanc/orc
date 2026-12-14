//! Phones and other computers with access to this runtime: their grants, this computer's addresses, and pairing links.
//! Pairing requests are served only on the runtime's owner-only local socket.

use crate::error::{OrcError, Result};
use crate::fail;
use crate::pairing;
use crate::paths;
use crate::runtime::{Metadata, Starter};
use crate::url::Url;
use crate::util::{self, safe};
use crate::{emit, Args};
use base64::Engine;
use serde_json::{json, Value};

/// A pairing request and its response, which must come from the runtime the request reached.
fn request(method: &str, params: Value) -> Result<(Value, Metadata)> {
    let mut socket = Starter::new().connect(15)?;
    let response = socket.exchange(method, params, 15)?;
    if response.get("schemaVersion").and_then(Value::as_i64) != Some(1)
        || response.get("runtimeId").and_then(Value::as_str) != Some(socket.metadata.runtime_id.as_str())
    {
        fail!("Pairing returned an incompatible runtime response.");
    }
    Ok((response, socket.metadata))
}

/// Accepts an offer only for this runtime and its server key, at `address` and the runtime's port, in `scope`.
fn validated_offer(response: &Value, metadata: &Metadata, address: &str, scope: &str) -> Result<Value> {
    let profile = paths::runtime_dir();
    let current = Metadata::load(&profile)?.ok_or_else(|| OrcError::new("The runtime changed during pairing. No link was displayed."))?;
    if current.runtime_id != metadata.runtime_id {
        fail!("The runtime changed during pairing. No link was displayed.");
    }
    let key = pairing::server_key(&profile)?;
    let check = || -> Option<()> {
        let text = |key: &str| response.get(key).and_then(Value::as_str);
        let link = text("pairingUrl")?;
        if text("runtimeId")? != current.runtime_id || text("scope")? != scope || link.len() >= 8192 || !link.starts_with("orca://pair?") {
            return None;
        }
        let code = link["orca://pair?".len()..].split('&').find_map(|part| part.strip_prefix("code="))?;
        let claims: Value = serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(code.trim_end_matches('=')).ok()?).ok()?;
        let claim = |key: &str| claims.get(key).and_then(Value::as_str);
        let endpoint = Url::parse(text("endpoint")?)?;
        let bound = Url::parse(&current.endpoint("websocket").ok()?)?;
        let valid = claims.get("v").and_then(Value::as_i64) == Some(2)
            && claim("scope")? == scope
            && claim("pairedDeviceId")? == text("deviceId")?
            && !claim("deviceToken")?.is_empty()
            && claim("publicKeyB64")? == key
            && claim("endpoint")? == text("endpoint")?
            && endpoint.scheme == "ws"
            && endpoint.host.to_lowercase() == address.trim_matches(|c| c == '[' || c == ']').to_lowercase()
            && endpoint.port.is_some()
            && endpoint.port == bound.port
            && endpoint.path == bound.path
            && !endpoint.has_user
            && !endpoint.has_query
            && !endpoint.has_fragment;
        valid.then_some(())
    };
    check().ok_or_else(|| OrcError::new("The pairing offer did not match this runtime, address, or server key. No link was displayed."))?;
    Ok(json!({
        "runtimeId": response["runtimeId"], "pairingUrl": response["pairingUrl"], "endpoint": response["endpoint"],
        "deviceId": response["deviceId"], "scope": response["scope"],
    }))
}

fn addresses(status: &Value) -> Vec<(String, String)> {
    status
        .get("interfaces")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|i| (i.get("name").and_then(Value::as_str).unwrap_or("").to_string(), i.get("address").and_then(Value::as_str).unwrap_or("").to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn devices(status: &Value) -> Vec<Value> {
    status.get("devices").and_then(Value::as_array).cloned().unwrap_or_default()
}

pub fn pair_phone(mut options: Args, json: bool) -> Result<()> {
    let requested = options.value("--address")?;
    let relay = options.value("--relay")?;
    let rotate = options.flag("--rotate");
    let link_only = options.flag("--link");
    if options.len() != 0 || (json && link_only) || (requested.is_some() && relay.is_some()) {
        fail!("Usage: orc pair-phone [--address IP | --relay HOST] [--rotate] [--link | --json]");
    }
    let address = match &relay {
        Some(relay) => relay.clone(),
        None => {
            let (status, _) = request("orc.phone.status", json!({}))?;
            let chosen = requested.or_else(|| status.get("defaultAddress").and_then(Value::as_str).map(str::to_string));
            match chosen {
                Some(chosen) if addresses(&status).iter().any(|(_, a)| *a == chosen) => chosen,
                _ => fail!("Choose a reachable address with --address IP. Run `orc phones` to list this computer's addresses."),
            }
        }
    };
    let (response, metadata) = request("orc.phone.create", json!({ "address": address, "rotate": rotate, "relay": relay.is_some() }))?;
    let offer = validated_offer(&response, &metadata, &address, "mobile")?;
    let link = offer["pairingUrl"].as_str().unwrap_or("").to_string();
    if json {
        emit(&offer);
    } else if link_only {
        println!("{link}");
    } else {
        println!(
            "{}",
            if relay.is_none() {
                "On the same Wi-Fi or Tailscale network, open Orca Mobile → Pair and scan this private QR code.".to_string()
            } else {
                format!("On a network that reaches {address}, open Orca Mobile → Pair and scan this private QR code.")
            }
        );
        let qr = qr(&link)?;
        match util::terminal_size(1) {
            Some((cols, _)) if util::isatty(1) && (cols as usize) < qr.1 => {
                println!("The QR code needs {} columns. Widen the terminal, or paste this private link into Orca Mobile:", qr.1);
                println!("{link}");
            }
            _ => println!("{}", qr.0),
        }
        println!(
            "Server: {}\nFor a link to paste into the phone, run orc pair-phone {} {address} --link.",
            offer["endpoint"].as_str().unwrap_or(""),
            if relay.is_none() { "--address" } else { "--relay" }
        );
    }
    Ok(())
}

/// The link as a QR code of black modules on a white quiet zone, independent of the terminal's theme, and the
/// columns it needs.
fn qr(link: &str) -> Result<(String, usize)> {
    let code = qrcode::QrCode::with_error_correction_level(link.as_bytes(), qrcode::EcLevel::M)
        .map_err(|_| OrcError::new("Could not generate a QR code. Copy the pairing link instead."))?;
    let width = code.width();
    let colors = code.to_colors();
    let size = width + 8;
    let dark = |x: usize, y: usize| x >= 4 && y >= 4 && x < size - 4 && y < size - 4 && colors[(y - 4) * width + (x - 4)] == qrcode::Color::Dark;
    let rows: Vec<String> = (0..size)
        .step_by(2)
        .map(|y| {
            let cells: String = (0..size)
                .map(|x| match (dark(x, y), dark(x, y + 1)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    _ => ' ',
                })
                .collect();
            format!("\x1b[30;47m{cells}\x1b[0m")
        })
        .collect();
    Ok((rows.join("\n"), size))
}

pub fn phones(mut options: Args, json: bool) -> Result<()> {
    if options.first() == Some("revoke") {
        options.words.remove(0);
        if options.len() != 1 {
            fail!("Usage: orc phones revoke DEVICE_ID [--json]");
        }
        let (response, _) = request("orc.phone.revoke", json!({ "deviceId": options.words[0] }))?;
        if response.get("revoked").and_then(Value::as_bool) != Some(true) {
            fail!("The phone grant was not revoked. Refresh the device list.");
        }
        if json { emit(&json!({ "revoked": true })) } else { println!("Phone access revoked.") }
        return Ok(());
    }
    if options.len() != 0 {
        fail!("Usage: orc phones [--json]");
    }
    let (status, _) = request("orc.phone.status", json!({}))?;
    if json {
        emit(&json!({
            "runtimeId": status["runtimeId"],
            "addresses": addresses(&status).iter().map(|(name, address)| json!({ "interface": name, "address": address })).collect::<Vec<_>>(),
            "defaultAddress": status.get("defaultAddress").cloned().unwrap_or(Value::Null),
            "devices": devices(&status),
        }));
        return Ok(());
    }
    println!("NETWORK ADDRESSES");
    for (name, address) in addresses(&status) {
        println!("{}\t{}", safe(&name), safe(&address));
    }
    println!("\nPHONE\tSTATE\tDEVICE ID");
    for phone in devices(&status) {
        let paired = phone.get("lastSeenAt").and_then(Value::as_f64).unwrap_or(0.0) > 0.0;
        println!("{}\t{}\t{}", safe(phone.get("name").and_then(Value::as_str).unwrap_or("")), if paired { "paired" } else { "awaiting pairing" }, phone.get("deviceId").and_then(Value::as_str).unwrap_or(""));
    }
    Ok(())
}

pub fn pair_computer(mut options: Args, json: bool) -> Result<()> {
    let requested = options.value("--address")?;
    let name = options.value("--name")?;
    let rotate = options.flag("--rotate");
    let link_only = options.flag("--link");
    if options.len() != 0 || (json && link_only) {
        fail!("Usage: orc pair-computer [--address IP|HOST.local] [--name NAME] [--rotate] [--link | --json]");
    }
    let (status, _) = request("orc.desktop.status", json!({}))?;
    let hostnames: Vec<String> = status.get("hostnames").and_then(Value::as_array).map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let address = requested.or_else(|| status.get("defaultAddress").and_then(Value::as_str).map(str::to_string));
    let Some(address) = address.filter(|a| hostnames.contains(a) || addresses(&status).iter().any(|(_, x)| x == a)) else {
        fail!("Choose a reachable address with --address IP or HOST.local. Run `orc computers` to list this computer's addresses.");
    };
    let name = name.unwrap_or_else(|| "Windows PC".into()).trim().to_string();
    let (response, metadata) = request("orc.desktop.create", json!({ "address": address, "name": name, "rotate": rotate }))?;
    let offer = validated_offer(&response, &metadata, &address, "runtime")?;
    if json {
        emit(&offer);
    } else if link_only {
        println!("{}", offer["pairingUrl"].as_str().unwrap_or(""));
    } else {
        println!("In Orc for Windows, open the Host page, paste this private link and connect. It gives full control of this computer's sessions.");
        println!("{}", offer["pairingUrl"].as_str().unwrap_or(""));
        println!("Server: {}\nThe grant is named {}; `orc computers` shows when it connects.", offer["endpoint"].as_str().unwrap_or(""), safe(&name));
    }
    Ok(())
}

pub fn computers(mut options: Args, json: bool) -> Result<()> {
    if options.first() == Some("revoke") {
        options.words.remove(0);
        if options.len() != 1 {
            fail!("Usage: orc computers revoke DEVICE_ID [--json]");
        }
        let (response, _) = request("orc.desktop.revoke", json!({ "deviceId": options.words[0] }))?;
        if response.get("revoked").and_then(Value::as_bool) != Some(true) {
            fail!("The computer's grant was not revoked. Refresh the list.");
        }
        if json { emit(&json!({ "revoked": true })) } else { println!("Computer access revoked.") }
        return Ok(());
    }
    if options.len() != 0 {
        fail!("Usage: orc computers [--json]");
    }
    let (status, _) = request("orc.desktop.status", json!({}))?;
    let hostnames: Vec<String> = status.get("hostnames").and_then(Value::as_array).map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    if json {
        emit(&json!({
            "runtimeId": status["runtimeId"], "hostnames": hostnames,
            "addresses": addresses(&status).iter().map(|(name, address)| json!({ "interface": name, "address": address })).collect::<Vec<_>>(),
            "defaultAddress": status.get("defaultAddress").cloned().unwrap_or(Value::Null),
            "devices": devices(&status),
        }));
        return Ok(());
    }
    println!("NETWORK ADDRESSES");
    for host in &hostnames {
        println!("local name\t{}", safe(host));
    }
    for (name, address) in addresses(&status) {
        println!("{}\t{}", safe(&name), safe(&address));
    }
    println!("\nCOMPUTER\tSTATE\tLAST SEEN\tDEVICE ID");
    for computer in devices(&status) {
        let seen_at = computer.get("lastSeenAt").and_then(Value::as_f64).unwrap_or(0.0);
        let paired = seen_at > 0.0;
        let state = if computer.get("connected").and_then(Value::as_bool) == Some(true) { "connected" } else if paired { "paired" } else { "awaiting pairing" };
        let seen = if paired { util::local_time(seen_at, "%b %-d, %Y at %-I:%M %p") } else { "-".into() };
        println!("{}\t{state}\t{seen}\t{}", safe(computer.get("name").and_then(Value::as_str).unwrap_or("")), computer.get("deviceId").and_then(Value::as_str).unwrap_or(""));
    }
    Ok(())
}
