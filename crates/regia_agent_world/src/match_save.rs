// SPDX-License-Identifier: MPL-2.0
//! `match.save_info`, `match.verify`, `match.save` and `match.load` (spec 123 § 13, ADR-10372,
//! ADR-10403, `book/agents/match-saves.md`).
//!
//! `match.save_info` and `match.verify` read one `.matchsave` file and check the container only.
//! The world load needs a game hook, so `match.verify` reports that line as not checked.
//!
//! `match.save` and `match.load` are the lockstep arms. A lockstep save does not open a socket.

use std::path::{Path, PathBuf};

use regia_app::prelude::World;
use serde_json::{Value, json};

use regia_net::lockstep::{
    LockstepSaveParts, prepare_lockstep_header, read_lockstep_corroborated, write_lockstep_save,
};
use regia_net::match_save::{
    Identity, MAX_MATCH_SAVE_BYTES, MatchSaveError, MatchSaveReader, MatchSeat, Occupant, SaveId, SaveKind,
    SavedPauseKind, SeatRecord, StateCheck, check_file_cap,
};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// The world-load line when no game hook is installed.
pub const NOT_CHECKED: &str = "not checked: no game hook";

/// `match.save_info { path }`.
///
/// # Errors
///
/// `F0002` when `path` is absent or not a string.
/// `F0002` with `data.reason` `path_outside_project` when the path leaves the allowed roots.
/// `match_save_io` when the path is empty or the file cannot be read.
/// `match_save_corrupt`, `match_save_newer_format` or `match_save_too_large` when the container
/// refuses the bytes.
pub fn save_info(world: &World, params: &Value) -> Result<Value, RpcError> {
    let reader = read_path(world, params)?;
    let header = reader.header();
    let seats = reader.seat_records().map_err(coded)?;
    let sections: Vec<Value> = reader
        .sections()
        .iter()
        .map(|section| {
            json!({
                "name": section.name,
                "version": section.version,
                "length": section.body.len(),
            })
        })
        .collect();
    let seat_rows: Vec<Value> = seats
        .iter()
        .map(|seat| {
            let (occupant, name) = occupant_of(&seat.occupant);
            json!({
                "seat": seat.seat.0,
                "team": seat.team,
                "occupant": occupant,
                "name": name,
                "roles": seat.roles,
            })
        })
        .collect();
    Ok(json!({
        "game_id": header.game_id,
        "game_version": header.game_version,
        "sim_tag": sim_tag(&header.sim_tag),
        "sim_version": header.sim_version,
        "engine_version": header.engine_version,
        "tick": header.tick,
        "tick_hz": header.tick_hz,
        "label": header.meta.label,
        "kind": kind_name(&header.kind),
        "save_id": reader.save_id().to_string(),
        "paused": header.paused.as_ref().map(pause_json),
        "sections": sections,
        "seats": seat_rows,
    }))
}

/// `match.verify { path }`.
///
/// # Errors
///
/// The same container codes as [`save_info`]. A file that loads answers `ok: true`. The world
/// load is [`NOT_CHECKED`].
pub fn verify(world: &World, params: &Value) -> Result<Value, RpcError> {
    let reader = read_path(world, params)?;
    Ok(json!({
        "ok": true,
        "container": "ok",
        "save_id": reader.save_id().to_string(),
        "world_load": NOT_CHECKED,
        "version_policy": NOT_CHECKED,
    }))
}

fn read_path(world: &World, params: &Value) -> Result<MatchSaveReader, RpcError> {
    let path = save_path(world, required_str(params, "path")?)?;
    read_save(&path).map_err(coded)
}

/// Reads a save on the app thread: a FIFO or device, which could block it, is an IO error, and a
/// file over the container's own limit is refused by its length.
fn read_save(path: &Path) -> Result<MatchSaveReader, MatchSaveError> {
    let io = |source| MatchSaveError::Io {
        path: path.to_path_buf(),
        source,
    };
    let meta = std::fs::metadata(path).map_err(io)?;
    if meta.is_file() {
        check_file_cap(meta.len())?;
    }
    let bytes = crate::req_path::read_file_capped(path, MAX_MATCH_SAVE_BYTES).map_err(io)?;
    MatchSaveReader::read_bytes(&bytes)
}

fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    match crate::params::opt_str(params, key)? {
        Some(text) => Ok(text),
        None => Err(RpcError::invalid_params(format!("`{key}` is required"))),
    }
}

fn coded(error: MatchSaveError) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        error.code(),
        error.to_string(),
        "pass a readable .matchsave file",
    )
}

fn sim_tag(tag: &[u8; 8]) -> String {
    let end = tag.iter().position(|byte| *byte == 0).unwrap_or(tag.len());
    String::from_utf8_lossy(&tag[..end]).into_owned()
}

fn kind_name(kind: &SaveKind) -> &'static str {
    match kind {
        SaveKind::ServerWorld => "server-world",
        SaveKind::Lockstep { .. } => "lockstep",
    }
}

fn pause_json(paused: &regia_net::match_save::PauseRecord) -> Value {
    json!({
        "kind": pause_kind(paused.kind),
        "by_seat": paused.by_seat.map(|seat| seat.0),
        "by_name": paused.by_name,
        "at_world_tick": paused.at_world_tick,
        "paused_ticks": paused.paused_ticks,
    })
}

fn pause_kind(kind: SavedPauseKind) -> &'static str {
    match kind {
        SavedPauseKind::Direct => "direct",
        SavedPauseKind::Granted => "granted",
        SavedPauseKind::Voted => "voted",
        SavedPauseKind::Admin => "admin",
        SavedPauseKind::Loaded => "loaded",
        SavedPauseKind::Engine => "engine",
    }
}

fn occupant_of(occupant: &Occupant) -> (&'static str, String) {
    match occupant {
        Occupant::Human { name, .. } => ("human", name.clone()),
        Occupant::Ai { profile } => ("ai", profile.clone()),
        Occupant::Vacant => ("vacant", String::new()),
    }
}

/// `match.save`: write one lockstep `.matchsave` (spec 123 § 6, ADR-10403).
///
/// A relative `path` is inside the project. An absolute `path` is that file. Pending frames are
/// stored and are not a replay input. This call does not read a running host: the caller passes
/// the stepped tick. A missing `tick` is `match_save_not_started`.
///
/// # Errors
///
/// `match_save_not_started` when `tick` is absent. `F0002` when `path` is missing, a hex field is
/// not hex, or a number is out of range. `match_save_io` when `path` is empty or the write fails.
/// `match_save_corrupt` or `match_save_too_large` when the container refuses the bytes.
pub fn save(world: &World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_types("match.save", params)?;
    if params.get("tick").is_none_or(Value::is_null) {
        return Err(not_started());
    }
    let raw = required_str(params, "path")?;
    let path = save_path(world, raw)?;
    let tick = crate::params::opt_u64(params, "tick")?.ok_or_else(not_started)?;
    let delay = match crate::params::opt_u64(params, "delay")? {
        None => 0,
        Some(value) => {
            u16::try_from(value).map_err(|_| RpcError::invalid_params("`delay` does not fit in 16 bits"))?
        }
    };
    let world_hash = crate::params::opt_u64(params, "world_hash")?.unwrap_or(0);
    let world_bytes = match crate::params::opt_str(params, "world_hex")? {
        Some(text) => decode_hex("world_hex", text)?,
        None => Vec::new(),
    };
    let corroborated = crate::params::opt_bool(params, "corroborated")?.unwrap_or(false);
    let label = crate::params::opt_str(params, "label")?.unwrap_or("");
    let game_id = crate::params::opt_str(params, "game_id")?.unwrap_or("regia.lockstep");
    let game_id = if game_id.is_empty() {
        "regia.lockstep"
    } else {
        game_id
    };
    let seats = seats_of(params)?;
    let pending_frames = pending_of(params)?;
    let parts = LockstepSaveParts {
        header: prepare_lockstep_header(tick, 60, game_id, label),
        world: world_bytes,
        world_hash,
        tick,
        delay,
        seats,
        pending_frames,
        corroborated,
    };
    let bytes = write_lockstep_save(&parts).map_err(coded)?;
    regia_net::match_save::write_atomic(&path, &bytes).map_err(coded)?;
    let save_id = SaveId(*blake3::hash(&bytes).as_bytes());
    Ok(json!({
        "save_id": save_id.to_string(),
        "tick": tick,
        "path": path.display().to_string(),
        "kind": "lockstep",
        "bytes": bytes.len(),
        "delay": delay,
        "corroborated": corroborated,
    }))
}

/// `match.load`: read one lockstep `.matchsave` and drop its pending frames (spec 123 § 6.2).
///
/// Does not open a socket and does not start a match. A server-world file is `match_save_kind`.
///
/// # Errors
///
/// The container codes of [`save_info`], plus `match_save_kind` when the file is not lockstep.
/// `F0002` when `path` is missing.
pub fn load(world: &World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_types("match.load", params)?;
    let raw = required_str(params, "path")?;
    let path = save_path(world, raw)?;
    let reader = read_save(&path).map_err(coded)?;
    let header = reader.header();
    let delay = match header.kind {
        SaveKind::Lockstep { delay } => delay,
        SaveKind::ServerWorld => {
            return Err(coded(MatchSaveError::Kind {
                saved: SaveKind::ServerWorld,
                running: SaveKind::Lockstep { delay: 0 },
            }));
        }
    };
    let state_check = match header.state_check {
        StateCheck::WorldHash(hash) => json!(hash),
        StateCheck::Digest(bytes) => json!(encode_hex(&bytes)),
    };
    let corroborated = reader
        .game("lockstep")
        .is_some_and(|section| read_lockstep_corroborated(&section.body));
    Ok(json!({
        "tick": header.tick,
        "kind": "lockstep",
        "delay": delay,
        "state_check": state_check,
        "pending_dropped": true,
        "corroborated": corroborated,
        "save_id": reader.save_id().to_string(),
    }))
}

fn not_started() -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "match_save_not_started",
        "no running lockstep source: `tick` is required",
        "pass the stepped tick the save was taken at",
    )
}

/// Resolves the `path` of a `match.*` request: relative to the project, or absolute under the
/// project, the temp directory, an output root or the game's own `saves/match` folder (spec 123
/// § 4.1).
fn save_path(world: &World, raw: &str) -> Result<PathBuf, RpcError> {
    if raw.contains('\0') {
        return Err(coded(MatchSaveError::Io {
            path: PathBuf::from(raw),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "path holds a NUL"),
        }));
    }
    if raw.is_empty() {
        return Err(coded(MatchSaveError::Io {
            path: PathBuf::new(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "path is empty"),
        }));
    }
    crate::req_path::allowed_path(world, "path", raw).or_else(|refused| {
        let saves = world
            .get_resource::<regia_framework::save_game::SaveDirectory>()
            .cloned()
            .unwrap_or_default()
            .0;
        if !Path::new(raw).starts_with(saves.join("match")) {
            return Err(refused);
        }
        regia_core::project_path::resolve_in_roots(&[saves], raw).map_err(|_| refused)
    })
}

fn seats_of(params: &Value) -> Result<Vec<SeatRecord>, RpcError> {
    let Some(rows) = crate::params::opt_array(params, "seats")? else {
        return Ok(Vec::new());
    };
    let mut seats = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let Some(object) = row.as_object() else {
            return Err(RpcError::invalid_params(format!(
                "`seats[{index}]` must be an object"
            )));
        };
        let seat = object
            .get("seat")
            .and_then(Value::as_u64)
            .ok_or_else(|| RpcError::invalid_params(format!("`seats[{index}].seat` is required")))?;
        let seat = u16::try_from(seat).map_err(|_| {
            RpcError::invalid_params(format!("`seats[{index}].seat` does not fit in 16 bits"))
        })?;
        let kind = match object.get("occupant") {
            None | Some(Value::Null) => "vacant",
            Some(Value::String(text)) => text.as_str(),
            Some(_) => {
                return Err(RpcError::invalid_params(format!(
                    "`seats[{index}].occupant` must be a string"
                )));
            }
        };
        let name = match object.get("name") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(_) => {
                return Err(RpcError::invalid_params(format!(
                    "`seats[{index}].name` must be a string"
                )));
            }
        };
        let occupant = match kind {
            "human" => {
                let identity = match object.get("identity_hex") {
                    None | Some(Value::Null) => [0u8; 16],
                    Some(Value::String(text)) => decode_identity(text)?,
                    Some(_) => {
                        return Err(RpcError::invalid_params(format!(
                            "`seats[{index}].identity_hex` must be a string"
                        )));
                    }
                };
                Occupant::Human {
                    identity: Identity {
                        kind: "player".to_owned(),
                        id_hash: identity,
                    },
                    name,
                }
            }
            "ai" => {
                let profile = match object.get("profile") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(text)) => text.clone(),
                    Some(_) => {
                        return Err(RpcError::invalid_params(format!(
                            "`seats[{index}].profile` must be a string"
                        )));
                    }
                };
                Occupant::Ai { profile }
            }
            "vacant" => Occupant::Vacant,
            _ => {
                return Err(RpcError::invalid_params(format!(
                    "`seats[{index}].occupant` must be human, ai or vacant"
                )));
            }
        };
        seats.push(SeatRecord {
            seat: MatchSeat(seat),
            rules_seat: None,
            team: 0,
            roles: Vec::new(),
            occupant,
            stints: Vec::new(),
            closed: false,
        });
    }
    Ok(seats)
}

fn pending_of(params: &Value) -> Result<Vec<(u64, Vec<u8>)>, RpcError> {
    let Some(rows) = crate::params::opt_array(params, "pending")? else {
        return Ok(Vec::new());
    };
    let mut frames = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let Some(object) = row.as_object() else {
            return Err(RpcError::invalid_params(format!(
                "`pending[{index}]` must be an object"
            )));
        };
        let tick = object
            .get("tick")
            .and_then(Value::as_u64)
            .ok_or_else(|| RpcError::invalid_params(format!("`pending[{index}].tick` is required")))?;
        let body = match object.get("body_hex") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(text)) => decode_hex("body_hex", text)?,
            Some(_) => {
                return Err(RpcError::invalid_params(format!(
                    "`pending[{index}].body_hex` must be a string"
                )));
            }
        };
        frames.push((tick, body));
    }
    Ok(frames)
}

fn decode_identity(text: &str) -> Result<[u8; 16], RpcError> {
    let bytes = decode_hex("identity_hex", text)?;
    <[u8; 16]>::try_from(bytes.as_slice())
        .map_err(|_| RpcError::invalid_params("`identity_hex` must be 32 hex characters"))
}

fn decode_hex(key: &str, text: &str) -> Result<Vec<u8>, RpcError> {
    if !text.len().is_multiple_of(2) {
        return Err(RpcError::invalid_params(format!(
            "`{key}` must be an even number of hex characters"
        )));
    }
    let raw = text.as_bytes();
    let mut out = Vec::with_capacity(raw.len() / 2);
    let mut index = 0;
    while index < raw.len() {
        let hi = hex_nibble(raw[index])
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` is not hexadecimal")))?;
        let lo = hex_nibble(raw[index + 1])
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` is not hexadecimal")))?;
        out.push((hi << 4) | lo);
        index += 2;
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_testing as testing;

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    fn fixture() -> String {
        // The corpus belongs to `regia_agent`, outside this crate's directory, and the methods
        // only open paths inside the project or the temp directory.
        let copy = temp_file("v1.matchsave");
        let corpus = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_agent/tests/fixtures/format-corpus/match-save/v1.matchsave");
        std::fs::copy(corpus, &copy).expect("the fixture");
        copy.display().to_string()
    }

    #[test]
    fn save_info_on_the_fixture_returns_the_header_and_seats() {
        let value = save_info(&bare_world(), &json!({ "path": fixture() })).expect("info");
        assert_eq!(value["game_id"], "g");
        assert_eq!(value["sim_tag"], "SIMTEST");
        assert_eq!(value["label"], "checkpoint");
        assert_eq!(value["paused"]["kind"], "direct");
        assert_eq!(value["paused"]["by_name"], "Ada");
        assert_eq!(value["seats"][0]["seat"], 0);
        assert_eq!(value["seats"][0]["occupant"], "vacant");
        let names: Vec<&str> = value["sections"]
            .as_array()
            .expect("sections")
            .iter()
            .filter_map(|row| row["name"].as_str())
            .collect();
        assert!(names.contains(&"pause"), "{names:?}");
    }

    #[test]
    fn verify_on_the_fixture_skips_the_world_load() {
        let value = verify(&bare_world(), &json!({ "path": fixture() })).expect("verify");
        assert_eq!(value["ok"], true);
        assert_eq!(value["container"], "ok");
        assert_eq!(value["world_load"], NOT_CHECKED);
        assert_eq!(value["world_load"], "not checked: no game hook");
    }

    #[test]
    fn an_empty_path_is_match_save_io_before_open() {
        let err = save_info(&bare_world(), &json!({ "path": "" })).expect_err("empty info");
        assert_eq!(code(&err), "match_save_io");
        assert!(err.message.contains("path is empty"), "{}", err.message);
        let err = verify(&bare_world(), &json!({ "path": "" })).expect_err("empty verify");
        assert_eq!(code(&err), "match_save_io");
        let missing = save_info(&bare_world(), &json!({})).expect_err("no path");
        assert_eq!(code(&missing), "F0002");
    }

    #[test]
    fn a_weird_path_is_an_io_error_and_does_not_panic() {
        let err = verify(&bare_world(), &json!({ "path": "\u{0}é" })).expect_err("nul");
        assert_eq!(code(&err), "match_save_io");
        let _methods = ["match.save_info", "match.verify", "match.save", "match.load"];
    }

    fn bare_world() -> regia_app::prelude::World {
        regia_app::prelude::World::new()
    }

    fn temp_file(name: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "regia-msave-lockstep-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.join(name)
    }

    #[test]
    fn match_save_writes_a_lockstep_file_and_match_load_drops_pending() {
        let world = bare_world();
        let path = temp_file("start.matchsave");
        let missing = save(&world, &json!({ "path": path.display().to_string() })).expect_err("no tick");
        assert_eq!(code(&missing), "match_save_not_started");
        let bad = save(
            &world,
            &json!({
                "path": path.display().to_string(),
                "tick": 40,
                "world_hex": "zz",
            }),
        )
        .expect_err("hex");
        assert_eq!(code(&bad), "F0002");
        let written = save(
            &world,
            &json!({
                "path": path.display().to_string(),
                "tick": 40,
                "delay": 9,
                "world_hash": 0xABC,
                "world_hex": "010203",
                "corroborated": true,
                "label": "checkpoint",
                "game_id": "regia.lockstep.save.test",
                "pending": [{ "tick": 41, "body_hex": "ffee" }],
                "seats": [{ "seat": 0, "occupant": "human", "name": "Ada", "identity_hex": "11" }],
            }),
        )
        .expect_err("short identity");
        assert_eq!(code(&written), "F0002");
        let written = save(
            &world,
            &json!({
                "path": path.display().to_string(),
                "tick": 40,
                "delay": 9,
                "world_hash": 0xABC,
                "world_hex": "010203",
                "corroborated": true,
                "label": "checkpoint",
                "game_id": "regia.lockstep.save.test",
                "pending": [{ "tick": 41, "body_hex": "ffee" }],
                "seats": [{
                    "seat": 0,
                    "occupant": "human",
                    "name": "Ada",
                    "identity_hex": "11111111111111111111111111111111",
                }],
            }),
        )
        .expect("save");
        assert_eq!(written["kind"], "lockstep");
        assert_eq!(written["tick"], 40);
        assert_eq!(written["delay"], 9);
        assert_eq!(written["corroborated"], true);
        let loaded = load(&world, &json!({ "path": path.display().to_string() })).expect("load");
        assert_eq!(loaded["kind"], "lockstep");
        assert_eq!(loaded["tick"], 40);
        assert_eq!(loaded["delay"], 9);
        assert_eq!(loaded["state_check"], 0xABC);
        assert_eq!(loaded["pending_dropped"], true);
        assert_eq!(loaded["corroborated"], true);
        assert_eq!(loaded["save_id"], written["save_id"]);
        let info = save_info(&bare_world(), &json!({ "path": path.display().to_string() })).expect("info");
        assert_eq!(info["kind"], "lockstep");
        assert_eq!(info["tick"], 40);
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn match_load_refuses_a_server_world_save() {
        let world = bare_world();
        let path = temp_file("server.matchsave");
        let mut header = regia_net::lockstep::prepare_lockstep_header(3, 60, "g", "server");
        header.kind = SaveKind::ServerWorld;
        let mut writer = regia_net::match_save::MatchSaveWriter::new(header);
        writer.set_world(1, vec![1, 2, 3]).expect("world");
        writer.set_seats(1, &[]).expect("seats");
        writer.write_atomic(&path).expect("write");
        let err = load(&world, &json!({ "path": path.display().to_string() })).expect_err("kind");
        assert_eq!(code(&err), "match_save_kind");
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    fn ask(world: &mut regia_app::prelude::World, method: &str, params: Value) -> Result<Value, RpcError> {
        match crate::call_local(world, method, params, None) {
            crate::LocalReply::Done(answer) => answer,
            crate::LocalReply::Pending(_) => panic!("{method} answers at once"),
        }
    }

    /// Every `match.*` path is confined: an absolute path is no way around the project root.
    #[test]
    fn a_path_outside_the_project_is_refused_by_every_method() {
        let root = regia_test_utils::unique_temp_dir("match-save-outside");
        let mut world = testing::project_world(&root);
        let read = testing::outside_file();
        // Below a file, so nothing can be created there.
        let write = read.join("x.matchsave");
        for (method, params) in [
            (
                "match.save",
                json!({ "path": write, "tick": 1, "world_hex": "01" }),
            ),
            ("match.load", json!({ "path": read })),
            ("match.save_info", json!({ "path": read })),
            ("match.verify", json!({ "path": read })),
        ] {
            let error = ask(&mut world, method, params).expect_err(method);
            assert_eq!(
                testing::reason(&error),
                "path_outside_project",
                "{method}: {error:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Spec 123 § 4.1 keeps match saves in the user's save folder, so that folder stays reachable;
    /// what lies beside it does not.
    #[test]
    fn the_match_save_folder_is_an_allowed_root() {
        let root = regia_test_utils::unique_temp_dir("match-save-user-dir");
        let mut world = testing::project_world(&root);
        let saves = testing::outside_file().with_file_name("");
        world.insert_resource(regia_framework::save_game::SaveDirectory(saves.clone()));
        let params = |path: std::path::PathBuf| json!({ "path": path });
        let error = ask(
            &mut world,
            "match.save_info",
            params(saves.join("match/none.matchsave")),
        )
        .expect_err("missing");
        assert_eq!(code(&error), "match_save_io", "{error:?}");
        let error = ask(
            &mut world,
            "match.save_info",
            params(saves.join("none.matchsave")),
        )
        .expect_err("outside");
        assert_eq!(testing::reason(&error), "path_outside_project", "{error:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The reads run on the app thread: a FIFO is refused, not waited on.
    #[cfg(unix)]
    #[test]
    fn a_fifo_is_an_io_error() {
        let root = regia_test_utils::unique_temp_dir("match-save-fifo");
        testing::fifo(&root.join("a.matchsave"));
        for method in ["match.load", "match.save_info", "match.verify"] {
            let project = root.clone();
            let error = testing::answers(move || {
                ask(
                    &mut testing::project_world(&project),
                    method,
                    json!({ "path": project.join("a.matchsave") }),
                )
                .err()
            })
            .expect(method);
            assert_eq!(code(&error), "match_save_io", "{method}: {error:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
