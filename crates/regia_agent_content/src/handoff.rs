// SPDX-License-Identifier: MPL-2.0
//! Agent methods for LAN bundle handoff (ADR-16512, `book/agents/companion-handoff.md`).
//!
//! - `handoff.serve` binds a port and returns the pairing URI.
//! - `handoff.status` drains events from the running serve or receive.
//! - `handoff.cancel` asks that transfer to stop.
//! - `handoff.receive` pulls a bundle on desktop, for tests.
//!
//! Error reasons (`data.reason`): `handoff_bad_params`, `handoff_busy`, `handoff_not_running`,
//! `handoff_io`, `handoff_expired`, `invalid_value`, `unknown_field`, `path_outside_project`.

use std::path::PathBuf;
use std::time::Duration;

use regia_app::prelude::*;
use regia_handoff::{
    BundleManifest, BundleOffer, BundleReceiver, BundleServer, DEFAULT_CHUNK_SIZE, DEFAULT_IDLE,
    HandoffError, PairingPayload, PlatformPackages, PortChoice, ReceiveEvent, ServeEvent, ServeHandle,
    file_sha256,
};
use serde_json::{Map, Value, json};

use crate::extension::AgentExtension;
use crate::protocol::{self, RpcError};
use crate::schema::{MethodSchema, ParamSchema, Permission};

const HINT: &str = "see book/agents/companion-handoff.md";

const fn p(name: &'static str, kind: &'static str, required: bool, description: &'static str) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}

const SERVE_PARAMS: &[ParamSchema] = &[
    p("path", "string", true, "Path of the plaintext bundle file."),
    p(
        "game_id",
        "string",
        true,
        "Stable game id. Must match the manifest.",
    ),
    p(
        "package_id",
        "string",
        true,
        "Package id of the app that should receive the bundle.",
    ),
    p(
        "game_display_name",
        "string",
        true,
        "Name shown while the bundle is in flight.",
    ),
    p(
        "name",
        "string",
        true,
        "Single path segment written into the receiver inbox.",
    ),
    p("kind", "string", true, "Game-defined kind tag."),
    p("kind_version", "integer", true, "Game-defined kind revision."),
    p(
        "rules_id",
        "string",
        true,
        "Id of the rules the bundle was built with.",
    ),
    p(
        "min_game_version",
        "string",
        true,
        "Oldest game version that can unpack the bundle.",
    ),
    p(
        "packages",
        "object",
        false,
        "Package ids: android, ios, windows, linux, macos. A missing key is an empty string.",
    ),
    p(
        "chunk_size",
        "integer",
        false,
        "Plaintext bytes per chunk. Default 1048576. At most 4194304.",
    ),
    p(
        "port",
        "integer",
        false,
        "TCP port. 0, the default, asks the OS for a port.",
    ),
    p(
        "idle_timeout_secs",
        "integer",
        false,
        "Quiet seconds before the serve stops. Default 600.",
    ),
    p(
        "sha256",
        "string",
        false,
        "Hex SHA-256 of the file. Omitted: the method hashes the file.",
    ),
];

const RECEIVE_PARAMS: &[ParamSchema] = &[
    p(
        "uri",
        "string",
        false,
        "Pairing URI from handoff.serve. Supply either uri or key_hex.",
    ),
    p(
        "key_hex",
        "string",
        false,
        "64-hex pairing secret for the typed-code mDNS fallback path.",
    ),
    p(
        "dest_dir",
        "string",
        false,
        "Existing directory used as the inbox. Required on desktop; defaults to Documents/inbox on iOS.",
    ),
];

fn serve_schema() -> MethodSchema {
    MethodSchema {
        name: "handoff.serve",
        tool: "handoff_serve",
        description: "Serve a player-owned bundle on the LAN and return the pairing URI, port, expiry, QR size and short code.",
        params: SERVE_PARAMS,
        result: "{ uri, port, expiry_unix, qr: { size }, short_code }",
        mutating: true,
        permission: Permission::Play,
    }
}

fn status_schema() -> MethodSchema {
    MethodSchema {
        name: "handoff.status",
        tool: "handoff_status",
        description: "Events since the previous poll plus platform scanner state/availability, camera permission state, and inbox info/entries.",
        params: &[],
        result: "{ running, role, events, scanner, camera_permission, inbox }",
        mutating: false,
        permission: Permission::Read,
    }
}

fn cancel_schema() -> MethodSchema {
    MethodSchema {
        name: "handoff.cancel",
        tool: "handoff_cancel",
        description: "Stop the running serve or receive. handoff_not_running when nothing is running.",
        params: &[],
        result: "{ cancelled }",
        mutating: true,
        permission: Permission::Play,
    }
}

fn receive_schema() -> MethodSchema {
    MethodSchema {
        name: "handoff.receive",
        tool: "handoff_receive",
        description: "Pull a bundle from a pairing URI or a typed 64-hex key over mDNS into dest_dir (or Documents/inbox on iOS).",
        params: RECEIVE_PARAMS,
        result: "{ started }",
        mutating: true,
        permission: Permission::Play,
    }
}

/// Registers the handoff methods on the world's [`AgentExtension`].
pub fn install_handoff_methods(world: &mut World) {
    let mut extension = world
        .get_resource::<AgentExtension>()
        .cloned()
        .unwrap_or_default();
    extension.register(serve_schema(), handoff_serve);
    extension.register(status_schema(), handoff_status);
    extension.register(cancel_schema(), handoff_cancel);
    extension.register(receive_schema(), handoff_receive);
    world.insert_resource(extension);
    #[cfg(target_os = "ios")]
    {
        if let Ok(Some(inbox)) = regia_handoff::platform::default_inbox_dir() {
            let game_id = std::env::var("REGIA_HANDOFF_GAME_ID")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "sample.game".to_owned());
            let _ = regia_handoff::platform::install_open_url_handler(game_id, inbox.path, None);
        }
    }
}

#[derive(Resource, Default)]
struct HandoffSession {
    serve: Option<ServeHandle>,
    receive: Option<regia_handoff::ReceiveHandle>,
    inbox_dir: Option<PathBuf>,
}

fn fail(reason: &str, message: String) -> RpcError {
    let (code, regia) = match reason {
        "handoff_io" => (protocol::INTERNAL_ERROR, "F0001"),
        "handoff_not_running" => (protocol::NOT_FOUND, "F0003"),
        _ => (protocol::INVALID_PARAMS, "F0002"),
    };
    let mut err = RpcError::new(code, regia, message, HINT);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".to_owned(), Value::String(reason.to_owned()));
    }
    err
}

fn from_handoff(err: &HandoffError) -> RpcError {
    let reason = match err {
        HandoffError::Io(_) => "handoff_io",
        HandoffError::Expired => "handoff_expired",
        HandoffError::Busy => "handoff_busy",
        HandoffError::NotRunning => "handoff_not_running",
        _ => "handoff_bad_params",
    };
    fail(reason, err.to_string())
}

fn session_mut(world: &mut World) -> Result<Mut<'_, HandoffSession>, RpcError> {
    if world.get_resource::<HandoffSession>().is_none() {
        world.insert_resource(HandoffSession::default());
    }
    world
        .get_resource_mut::<HandoffSession>()
        .ok_or_else(|| fail("handoff_io", "session missing".to_owned()))
}

fn busy(session: &HandoffSession) -> Result<(), RpcError> {
    if session.serve.is_some() || session.receive.is_some() {
        Err(fail("handoff_busy", "a handoff is already running".to_owned()))
    } else {
        Ok(())
    }
}

fn no_params(params: &Value) -> Result<(), RpcError> {
    match params {
        Value::Null => Ok(()),
        Value::Object(map) => match map.keys().next() {
            None => Ok(()),
            Some(key) => Err(fail("unknown_field", format!("unknown field `{key}`"))),
        },
        _ => Err(fail("invalid_value", "params must be an object".to_owned())),
    }
}

fn object(params: &Value) -> Result<&Map<String, Value>, RpcError> {
    match params {
        Value::Object(map) => Ok(map),
        _ => Err(fail("invalid_value", "params must be an object".to_owned())),
    }
}

fn known_only(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), RpcError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(fail("unknown_field", format!("unknown field `{key}`")));
        }
    }
    Ok(())
}

fn req_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Err(fail("handoff_bad_params", format!("missing `{key}`"))),
        Some(Value::String(text)) if text.is_empty() => {
            Err(fail("handoff_bad_params", format!("empty `{key}`")))
        }
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(fail("invalid_value", format!("`{key}` must be a string"))),
    }
}

fn opt_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(fail("invalid_value", format!("`{key}` must be a string"))),
    }
}

fn opt_u64(map: &Map<String, Value>, key: &str) -> Result<Option<u64>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(Some)
            .ok_or_else(|| fail("invalid_value", format!("`{key}` must be an integer"))),
        Some(_) => Err(fail("invalid_value", format!("`{key}` must be an integer"))),
    }
}

fn req_u32(map: &Map<String, Value>, key: &str) -> Result<u32, RpcError> {
    let Some(value) = opt_u64(map, key)? else {
        return Err(fail("handoff_bad_params", format!("missing `{key}`")));
    };
    u32::try_from(value).map_err(|_| fail("invalid_value", format!("`{key}` is out of range")))
}

fn packages_of(map: &Map<String, Value>) -> Result<PlatformPackages, RpcError> {
    let Some(obj) = map.get("packages") else {
        return Ok(empty_packages());
    };
    let Value::Object(obj) = obj else {
        return Err(fail("invalid_value", "`packages` must be an object".to_owned()));
    };
    const KEYS: &[&str] = &["android", "ios", "windows", "linux", "macos"];
    known_only(obj, KEYS)?;
    Ok(PlatformPackages {
        android: pkg(obj, "android")?,
        ios: pkg(obj, "ios")?,
        windows: pkg(obj, "windows")?,
        linux: pkg(obj, "linux")?,
        macos: pkg(obj, "macos")?,
    })
}

fn pkg(map: &Map<String, Value>, key: &str) -> Result<String, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(fail(
            "invalid_value",
            format!("`packages.{key}` must be a string"),
        )),
    }
}

fn empty_packages() -> PlatformPackages {
    PlatformPackages {
        android: String::new(),
        ios: String::new(),
        windows: String::new(),
        linux: String::new(),
        macos: String::new(),
    }
}

/// The bundle file named by `path`: a regular file under the project or the temp directory. The
/// server hands its bytes to the network, so `output_roots` do not count, and a FIFO or device is
/// refused before anything reads it.
fn bundle_file(world: &World, path: &str) -> Result<PathBuf, RpcError> {
    let file = crate::req_path::document_path(world, "path", path)?;
    match std::fs::metadata(&file) {
        Ok(meta) if meta.is_file() => Ok(file),
        Ok(_) => Err(fail("handoff_io", "bundle is not a regular file".to_owned())),
        Err(_) => Err(fail("handoff_io", "bundle file is missing".to_owned())),
    }
}

/// The directory named by `dest_dir`: under the project, the temp directory or an output root, or
/// the platform's own app-private inbox.
fn inbox_dir(world: &World, path: String) -> Result<PathBuf, RpcError> {
    if regia_handoff::platform::app_inbox_dir().is_some_and(|inbox| inbox.as_os_str() == path.as_str()) {
        return Ok(PathBuf::from(path));
    }
    crate::req_path::allowed_path(world, "dest_dir", &path)
}

fn handoff_serve(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    known_only(
        map,
        &[
            "path",
            "game_id",
            "package_id",
            "game_display_name",
            "name",
            "kind",
            "kind_version",
            "rules_id",
            "min_game_version",
            "packages",
            "chunk_size",
            "port",
            "idle_timeout_secs",
            "sha256",
        ],
    )?;
    let path = bundle_file(world, req_str(map, "path")?)?;
    let game_id = req_str(map, "game_id")?.to_owned();
    let package_id = req_str(map, "package_id")?.to_owned();
    let game_display_name = req_str(map, "game_display_name")?.to_owned();
    let name = req_str(map, "name")?.to_owned();
    let kind = req_str(map, "kind")?.to_owned();
    let kind_version = req_u32(map, "kind_version")?;
    let rules_id = req_str(map, "rules_id")?.to_owned();
    let min_game_version = req_str(map, "min_game_version")?.to_owned();
    let packages = packages_of(map)?;
    let chunk_size = match opt_u64(map, "chunk_size")? {
        None => DEFAULT_CHUNK_SIZE,
        Some(value) => u32::try_from(value)
            .map_err(|_| fail("invalid_value", "`chunk_size` is out of range".to_owned()))?,
    };
    let port = match opt_u64(map, "port")? {
        None | Some(0) => PortChoice::Ephemeral,
        Some(value) => {
            let port = u16::try_from(value)
                .map_err(|_| fail("invalid_value", "`port` is out of range".to_owned()))?;
            PortChoice::Fixed(port)
        }
    };
    let idle = match opt_u64(map, "idle_timeout_secs")? {
        None => DEFAULT_IDLE,
        Some(secs) => Duration::from_secs(secs),
    };
    let sha256 = match opt_string(map, "sha256")? {
        Some(hex) => hex,
        None => file_sha256(&path).map_err(|err| from_handoff(&err))?,
    };
    let manifest = BundleManifest {
        schema: regia_handoff::BUNDLE_SCHEMA.to_owned(),
        game_id: game_id.clone(),
        game_display_name,
        packages,
        name,
        size: std::fs::metadata(&path)
            .map_err(|_| fail("handoff_io", "bundle file is missing".to_owned()))?
            .len(),
        sha256,
        chunk_size,
        kind,
        kind_version,
        rules_id,
        min_game_version,
    };
    let mut session = session_mut(world)?;
    busy(&session)?;
    let handle = BundleServer::start(BundleOffer {
        path,
        manifest,
        game_id,
        package_id,
        port,
        idle_timeout: idle,
    })
    .map_err(|err| from_handoff(&err))?;
    let payload = handle.payload();
    let modules = handle.qr_modules().map_err(|err| from_handoff(&err))?;
    let size = u64::try_from(modules.size).map_err(|_| fail("handoff_bad_params", "qr size".to_owned()))?;
    let body = json!({
        "uri": payload.to_uri().map_err(|err| from_handoff(&err))?,
        "port": handle.port(),
        "expiry_unix": payload.expiry_unix,
        "qr": { "size": size },
        "short_code": payload.short_code(),
    });
    session.serve = Some(handle);
    Ok(body)
}

fn status_body(
    running: bool,
    role: &str,
    mut events: Vec<Value>,
    configured_inbox: Option<&std::path::Path>,
) -> Value {
    for ev in regia_handoff::platform::poll_inbound_events() {
        if let Some(val) = receive_json(ev) {
            events.push(val);
        }
    }
    let plat = regia_handoff::platform::platform_status();
    let snap = regia_handoff::platform::poll_qr_scan();
    let (inbox_dir, excluded_from_backup) = match configured_inbox {
        Some(dir) => (Some(dir.to_path_buf()), false),
        None => match plat.inbox {
            Some(info) => (Some(info.path), info.excluded_from_backup),
            None => (regia_handoff::platform::app_inbox_dir(), false),
        },
    };
    let inbox = match inbox_dir {
        Some(dir) => {
            let entries: Vec<Value> = regia_handoff::platform::list_inbox(&dir)
                .into_iter()
                .map(|entry| json!({ "name": entry.name, "size": entry.size }))
                .collect();
            json!({
                "path": dir.display().to_string(),
                "excluded_from_backup": excluded_from_backup,
                "entries": entries,
            })
        }
        None => json!({ "path": Value::Null, "excluded_from_backup": false, "entries": [] }),
    };
    json!({
        "running": running,
        "role": role,
        "events": events,
        "scanner": {
            "supported": plat.scanner.supported,
            "available": plat.scanner.available,
            "fallback_reason": plat.scanner.fallback_reason,
            "state": snap.state.as_str(),
            "error": snap.error,
        },
        "camera_permission": plat.scanner.camera_permission.as_str(),
        "inbox": inbox,
    })
}

fn handoff_status(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    no_params(params)?;
    let mut session = session_mut(world)?;
    let configured_inbox = session.inbox_dir.clone();
    if session.serve.is_some() {
        let (events, terminal) = poll_serve(session.serve.as_ref());
        if terminal {
            session.serve.take();
        }
        return Ok(status_body(
            !terminal,
            "serve",
            events,
            configured_inbox.as_deref(),
        ));
    }
    if session.receive.is_some() {
        let (events, terminal) = poll_receive(session.receive.as_ref());
        if terminal {
            session.receive.take();
        }
        return Ok(status_body(
            !terminal,
            "receive",
            events,
            configured_inbox.as_deref(),
        ));
    }
    Ok(status_body(
        false,
        "idle",
        Vec::new(),
        configured_inbox.as_deref(),
    ))
}

fn poll_serve(handle: Option<&ServeHandle>) -> (Vec<Value>, bool) {
    let Some(handle) = handle else {
        return (Vec::new(), true);
    };
    let events = handle.poll();
    let terminal = events.iter().any(serve_terminal);
    let json_events = events.into_iter().map(serve_json).collect();
    (json_events, terminal)
}

fn poll_receive(handle: Option<&regia_handoff::ReceiveHandle>) -> (Vec<Value>, bool) {
    let Some(handle) = handle else {
        return (Vec::new(), true);
    };
    let events = handle.poll();
    let terminal = events.iter().any(receive_terminal);
    let json_events = events.into_iter().filter_map(receive_json).collect();
    (json_events, terminal)
}

fn serve_terminal(event: &ServeEvent) -> bool {
    matches!(
        event,
        ServeEvent::Completed | ServeEvent::Cancelled | ServeEvent::TimedOut | ServeEvent::Error { .. }
    )
}

fn receive_terminal(event: &ReceiveEvent) -> bool {
    matches!(event, ReceiveEvent::Verified { .. } | ReceiveEvent::Failed { .. })
}

fn serve_json(event: ServeEvent) -> Value {
    match event {
        ServeEvent::PeerConnected { address } => json!({ "kind": "peer_connected", "address": address }),
        ServeEvent::Progress { sent, total } => json!({ "kind": "progress", "sent": sent, "total": total }),
        ServeEvent::Completed => json!({ "kind": "completed" }),
        ServeEvent::Cancelled => json!({ "kind": "cancelled" }),
        ServeEvent::TimedOut => json!({ "kind": "timed_out" }),
        ServeEvent::Error { message } => json!({ "kind": "error", "message": message }),
    }
}

fn receive_json(event: ReceiveEvent) -> Option<Value> {
    Some(match event {
        ReceiveEvent::Connecting { address } => json!({ "kind": "connecting", "address": address }),
        ReceiveEvent::Progress { received, total } => {
            json!({ "kind": "progress", "received": received, "total": total })
        }
        ReceiveEvent::Verified { path, manifest } => {
            let manifest = serde_json::to_value(&manifest).ok()?;
            json!({ "kind": "verified", "path": path.display().to_string(), "manifest": manifest })
        }
        ReceiveEvent::Failed { reason } => json!({ "kind": "failed", "reason": reason }),
    })
}

fn handoff_cancel(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    no_params(params)?;
    let mut session = session_mut(world)?;
    if session.serve.is_none() && session.receive.is_none() {
        return Err(fail("handoff_not_running", "no handoff is running".to_owned()));
    }
    if let Some(handle) = session.serve.as_ref() {
        handle.cancel();
    }
    if let Some(handle) = session.receive.as_ref() {
        handle.cancel();
    }
    for _ in 0..32 {
        let serve_done = session
            .serve
            .as_ref()
            .is_some_and(|handle| handle.poll().iter().any(serve_terminal));
        if serve_done {
            session.serve.take();
        }
        let receive_done = session
            .receive
            .as_ref()
            .is_some_and(|handle| handle.poll().iter().any(receive_terminal));
        if receive_done {
            session.receive.take();
        }
        if session.serve.is_none() && session.receive.is_none() {
            break;
        }
        std::thread::yield_now();
    }
    Ok(json!({ "cancelled": true }))
}

fn handoff_receive(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    known_only(map, &["uri", "key_hex", "dest_dir"])?;
    let uri = opt_string(map, "uri")?.filter(|s| !s.is_empty());
    let key_hex = opt_string(map, "key_hex")?.filter(|s| !s.is_empty());
    let dest = match opt_string(map, "dest_dir")?.filter(|s| !s.is_empty()) {
        Some(path) => inbox_dir(world, path)?,
        None => match regia_handoff::platform::default_inbox_dir().map_err(|err| from_handoff(&err))? {
            Some(info) => info.path,
            None => return Err(fail("handoff_bad_params", "missing `dest_dir`".to_owned())),
        },
    };
    let mut session = session_mut(world)?;
    busy(&session)?;
    let handle = match (uri, key_hex) {
        (Some(uri), None) => {
            let payload = PairingPayload::parse(&uri).map_err(|err| from_handoff(&err))?;
            if payload.expired(std::time::SystemTime::now()) {
                return Err(fail("handoff_expired", "pairing key expired".to_owned()));
            }
            BundleReceiver::start(payload, &dest).map_err(|err| from_handoff(&err))?
        }
        (None, Some(key_hex)) => {
            BundleReceiver::start_typed(&key_hex, &dest).map_err(|err| from_handoff(&err))?
        }
        (Some(_), Some(_)) => {
            return Err(fail(
                "handoff_bad_params",
                "supply either `uri` or `key_hex`, not both".to_owned(),
            ));
        }
        (None, None) => {
            return Err(fail(
                "handoff_bad_params",
                "missing `uri` or `key_hex`".to_owned(),
            ));
        }
    };
    session.inbox_dir = Some(dest);
    session.receive = Some(handle);
    Ok(json!({ "started": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_testing as testing;

    const METHOD_NAMES: &[&str] = &[
        "handoff.serve",
        "handoff.status",
        "handoff.cancel",
        "handoff.receive",
    ];

    fn reason_of(err: RpcError) -> String {
        err.data
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|map| map.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    }

    #[test]
    fn method_names_are_the_protocol_surface() {
        assert_eq!(
            METHOD_NAMES,
            [
                "handoff.serve",
                "handoff.status",
                "handoff.cancel",
                "handoff.receive"
            ]
        );
    }

    #[test]
    fn bad_calls_use_the_documented_reasons() {
        let mut world = World::new();
        let missing = handoff_serve(&mut world, &json!({})).err();
        assert_eq!(missing.map(reason_of).as_deref(), Some("handoff_bad_params"));
        let unknown = handoff_serve(&mut world, &json!({ "nope": 1 })).err();
        assert_eq!(unknown.map(reason_of).as_deref(), Some("unknown_field"));
        let typed = handoff_serve(&mut world, &json!({ "path": 1 })).err();
        assert_eq!(typed.map(reason_of).as_deref(), Some("invalid_value"));
        let status = handoff_status(&mut world, &json!({})).ok();
        assert_eq!(
            status
                .as_ref()
                .and_then(|v| v.get("role"))
                .and_then(Value::as_str),
            Some("idle")
        );
        assert!(
            status
                .as_ref()
                .and_then(|v| v.get("scanner"))
                .and_then(|s| s.get("state"))
                .and_then(Value::as_str)
                .is_some(),
            "handoff.status must report scanner.state"
        );
        assert!(
            status
                .as_ref()
                .and_then(|v| v.get("inbox"))
                .and_then(|i| i.get("entries"))
                .and_then(Value::as_array)
                .is_some(),
            "handoff.status must report inbox.entries"
        );
        let cancel = handoff_cancel(&mut world, &Value::Null).err();
        assert_eq!(cancel.map(reason_of).as_deref(), Some("handoff_not_running"));
        let extra = handoff_status(&mut world, &json!({ "now": true })).err();
        assert_eq!(extra.map(reason_of).as_deref(), Some("unknown_field"));
        let not_obj = handoff_receive(&mut world, &json!([1])).err();
        assert_eq!(not_obj.map(reason_of).as_deref(), Some("invalid_value"));
        let neither = handoff_receive(&mut world, &json!({ "dest_dir": "inbox" })).err();
        assert_eq!(neither.map(reason_of).as_deref(), Some("handoff_bad_params"));
        let both = handoff_receive(
            &mut world,
            &json!({ "uri": "regia-companion:1?x=1", "key_hex": "00", "dest_dir": "inbox" }),
        )
        .err();
        assert_eq!(both.map(reason_of).as_deref(), Some("handoff_bad_params"));
        assert!(status.as_ref().and_then(|v| v.get("scanner")).is_some());
        assert!(
            status
                .as_ref()
                .and_then(|v| v.get("camera_permission"))
                .and_then(Value::as_str)
                .is_some()
        );
        assert!(status.as_ref().and_then(|v| v.get("inbox")).is_some());
    }

    #[test]
    fn serve_and_receive_a_tiny_bundle() -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("regia-handoff-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("inbox")).map_err(|err| err.to_string())?;
        let file = dir.join("bundle.bin");
        std::fs::write(&file, b"0123456789abcdef").map_err(|err| err.to_string())?;
        let mut serve_world = World::new();
        let mut recv_world = World::new();
        let started = handoff_serve(
            &mut serve_world,
            &json!({
                "path": file,
                "game_id": "sample.game",
                "package_id": "org.example.sample",
                "game_display_name": "Sample",
                "name": "save.bin",
                "kind": "save",
                "kind_version": 1,
                "rules_id": "rules.sample",
                "min_game_version": "1",
                "chunk_size": 8,
                "port": 0,
                "idle_timeout_secs": 60
            }),
        )
        .map_err(|err| err.message)?;
        let uri = started
            .get("uri")
            .and_then(Value::as_str)
            .ok_or("uri")?
            .to_owned();
        let mut payload = PairingPayload::parse(&uri).map_err(|err| err.to_string())?;
        payload.addresses = vec!["127.0.0.1".to_owned()];
        let uri = payload.to_uri().map_err(|err| err.to_string())?;
        let recv = handoff_receive(
            &mut recv_world,
            &json!({
                "uri": uri,
                "dest_dir": dir.join("inbox"),
            }),
        )
        .map_err(|err| err.message)?;
        if recv.get("started").and_then(Value::as_bool) != Some(true) {
            return Err("receive did not start".to_owned());
        }
        let mut verified = false;
        for _ in 0..200_000 {
            let _ = handoff_status(&mut serve_world, &json!({})).map_err(|err| err.message)?;
            let status = handoff_status(&mut recv_world, &json!({})).map_err(|err| err.message)?;
            if let Some(events) = status.get("events").and_then(Value::as_array) {
                for event in events {
                    if event.get("kind").and_then(Value::as_str) == Some("verified") {
                        verified = true;
                    }
                }
            }
            if verified {
                break;
            }
            std::thread::yield_now();
        }
        if !verified {
            return Err("bundle was not verified".to_owned());
        }
        let post = handoff_status(&mut recv_world, &json!({})).map_err(|err| err.message)?;
        let entries = post
            .get("inbox")
            .and_then(|i| i.get("entries"))
            .and_then(Value::as_array)
            .ok_or("inbox entries")?;
        if !entries
            .iter()
            .any(|e| e.get("name").and_then(Value::as_str) == Some("save.bin"))
        {
            return Err(format!("save.bin missing from inbox status: {entries:?}"));
        }
        let saved = std::fs::read(dir.join("inbox").join("save.bin")).map_err(|err| err.to_string())?;
        if saved.as_slice() != b"0123456789abcdef" {
            return Err("saved bytes differ".to_owned());
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    fn serve_params(path: &std::path::Path) -> Value {
        json!({
            "path": path, "game_id": "sample.game", "package_id": "org.example.sample",
            "game_display_name": "Sample", "name": "save.bin", "kind": "save", "kind_version": 1,
            "rules_id": "rules.sample", "min_game_version": "1", "chunk_size": 65536, "port": 0,
            "idle_timeout_secs": 5
        })
    }

    /// A file outside the project and the temp directory is not put on the network.
    #[test]
    fn serve_refuses_a_file_outside_the_project() {
        let root = regia_test_utils::unique_temp_dir("handoff-serve-outside");
        let mut world = testing::project_world(&root);
        let answer = handoff_serve(&mut world, &serve_params(&testing::outside_file()));
        let error = answer.expect_err("an outside file is not served");
        assert_eq!(testing::reason(&error), "path_outside_project", "{error:?}");
        assert!(
            world
                .get_resource::<HandoffSession>()
                .is_none_or(|s| s.serve.is_none())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The bundle is hashed inside the call, so a FIFO would block the app.
    #[cfg(unix)]
    #[test]
    fn serve_refuses_a_fifo() {
        let root = regia_test_utils::unique_temp_dir("handoff-serve-fifo");
        testing::fifo(&root.join("bundle.bin"));
        let project = root.clone();
        let error = testing::answers(move || {
            let mut world = testing::project_world(&project);
            handoff_serve(&mut world, &serve_params(&project.join("bundle.bin"))).err()
        })
        .expect("a FIFO is not served");
        assert_eq!(testing::reason(&error), "handoff_io", "{error:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A bundle from the network is written only under the project, the temp directory or an output
    /// root.
    #[test]
    fn receive_refuses_a_directory_outside_the_project() {
        let root = regia_test_utils::unique_temp_dir("handoff-receive-outside");
        let mut world = testing::project_world(&root);
        let bundle = root.join("bundle.bin");
        std::fs::write(&bundle, b"0123456789abcdef").expect("bundle");
        let served = handoff_serve(&mut world, &serve_params(&bundle)).expect("serves");
        let mut payload = PairingPayload::parse(served["uri"].as_str().expect("uri")).expect("parses");
        payload.addresses = vec!["127.0.0.1".to_owned()];
        let uri = payload.to_uri().expect("uri");
        let mut receiver = testing::project_world(&root);
        // A path below a file: nothing could be written there even without the check.
        let dest = testing::outside_file().join("inbox");
        let answer = handoff_receive(&mut receiver, &json!({ "uri": uri, "dest_dir": dest }));
        let _ = handoff_cancel(&mut world, &Value::Null);
        let error = answer.expect_err("an outside directory is refused");
        assert_eq!(testing::reason(&error), "path_outside_project", "{error:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
