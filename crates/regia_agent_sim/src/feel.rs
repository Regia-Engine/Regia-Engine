// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for feel recordings (`regia_feel`, `regia_physics::feel`, ADR-14792).
//!
//! - `feel.compare { before, after, tolerance }` reads two `.feelrec` recordings and a
//!   `.feeltol.ron` tolerance (project-relative paths) and answers the `FeelReport` JSON: the
//!   verdict, the alignment, each channel's worst error and each metric of both runs.
//! - `feel.record { start: { scenario, channels? } }` starts the app's `FeelRecorder` (added by
//!   `regia_physics::feel::FeelPlugin`); it samples every fixed tick from then on.
//!   `feel.record { stop: { out } }` stops it and writes the recording to the project-relative
//!   `out`.
//!
//! Feel errors keep their `regia_feel` codes (`feel_recording_invalid`, `feel_tolerance_invalid`,
//! `feel_compare_invalid`, `feel_record_invalid`, `feel_io`, ...) in `data.code`. An app without a
//! `FeelRecorder` answers `feel_recorder_missing`. See `book/agents/feel.md`.

use std::io::Read;
use std::path::Path;

use regia_ecs::prelude::*;
use regia_feel::{FeelError, FeelTolerance, Recording};
use regia_physics::feel::FeelRecorder;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError, UNSUPPORTED};

/// Largest tolerance file `feel.compare` reads: a spec is a few kilobytes of RON.
const MAX_TOLERANCE_BYTES: u64 = 1 << 20;
/// Largest recording `feel.compare` reads: an hour at 240 Hz with a few dozen channels.
const MAX_RECORDING_BYTES: u64 = 512 << 20;

/// A `regia_feel` error as an RPC error that keeps the feel code in `data.code`.
fn feel_error(error: &FeelError) -> RpcError {
    let hint = match error {
        FeelError::Recording { .. } | FeelError::RecordingVersion { .. } => {
            "the file must be a feel-recording v1 (.feelrec); see docs/formats/feel-recording-v1.md"
        }
        FeelError::Tolerance(_) | FeelError::ToleranceVersion { .. } => {
            "the file must be a feel-tolerance v1 (.feeltol.ron); see docs/formats/feel-tolerance-v1.md"
        }
        FeelError::Compare(_) => {
            "both recordings need the channels and metrics the tolerance names, in the same units"
        }
        FeelError::Record { .. } => "see book/agents/feel.md (Record from a running game)",
        FeelError::Io(_) => "check the path and that the directory is writable",
    };
    RpcError::new(INVALID_PARAMS, error.code(), error.to_string(), hint)
}

/// The required string parameter `key` of `params`.
fn string_param<'a>(params: &'a Value, key: &str, what: &str) -> Result<&'a str, RpcError> {
    match params.get(key) {
        Some(Value::String(s)) => Ok(s.as_str()),
        Some(_) => Err(RpcError::wrong_type(key, "a string")),
        None => Err(RpcError::invalid_params(format!("`{key}` ({what}) is required"))),
    }
}

/// Reads the project file named by parameter `key`, refusing one larger than `cap` bytes.
fn read_project_file(
    world: &World,
    params: &Value,
    key: &str,
    what: &str,
    cap: u64,
) -> Result<String, RpcError> {
    let rel = string_param(params, key, what)?;
    let path = crate::req_path::project_file(world, key, rel)?;
    read_capped(&path, cap).map_err(|e| feel_error(&e))
}

/// The text of `path`, refusing a file over `cap` bytes before reading it all.
fn read_capped(path: &Path, cap: u64) -> Result<String, FeelError> {
    let io = |e: std::io::Error| FeelError::Io(format!("{}: {e}", path.display()));
    let file = crate::confined_fs::open(path).map_err(io)?;
    let mut text = String::new();
    file.take(cap + 1).read_to_string(&mut text).map_err(io)?;
    if text.len() as u64 > cap {
        return Err(FeelError::Io(format!(
            "{}: larger than {cap} bytes",
            path.display()
        )));
    }
    Ok(text)
}

/// `feel.compare`: the report of two recordings under a tolerance.
///
/// # Errors
/// `F0002` for a missing, mistyped or out-of-project path; `F0003` when a file is not there; the
/// feel codes for a recording or tolerance that does not parse or a comparison the tolerance cannot
/// make.
#[doc(hidden)]
pub fn compare(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let before = read_project_file(
        world,
        params,
        "before",
        "the baseline .feelrec",
        MAX_RECORDING_BYTES,
    )?;
    let after = read_project_file(world, params, "after", "the new .feelrec", MAX_RECORDING_BYTES)?;
    let tolerance = read_project_file(
        world,
        params,
        "tolerance",
        "the .feeltol.ron",
        MAX_TOLERANCE_BYTES,
    )?;
    let before = Recording::parse(&before).map_err(|e| feel_error(&e))?;
    let after = Recording::parse(&after).map_err(|e| feel_error(&e))?;
    let tolerance = FeelTolerance::from_ron_str(&tolerance).map_err(|e| feel_error(&e))?;
    let report = regia_feel::compare(&before, &after, &tolerance).map_err(|e| feel_error(&e))?;
    serde_json::from_str(&report.to_json())
        .map_err(|e| RpcError::internal(format!("feel report JSON did not parse: {e}")))
}

/// The error of an app that has no [`FeelRecorder`].
fn no_recorder() -> RpcError {
    RpcError::new(
        UNSUPPORTED,
        "feel_recorder_missing",
        "this app has no feel recorder",
        "the game adds regia_physics::feel::FeelPlugin and registers its channels on FeelRecorder",
    )
}

/// `feel.record`: starts or stops the app's feel recorder.
///
/// # Errors
/// `feel_recorder_missing` without a `FeelRecorder`; `F0002` when neither or both of `start` and
/// `stop` are given or a field is missing; `feel_record_invalid` when a recording already runs (on
/// start), none runs (on stop), a channel is unknown or a probe read a non-finite value; `feel_io`
/// when the file cannot be written.
#[doc(hidden)]
pub fn record(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let start = params.get("start").filter(|v| !v.is_null());
    let stop = params.get("stop").filter(|v| !v.is_null());
    match (start, stop) {
        (Some(start), None) => record_start(world, start),
        (None, Some(stop)) => record_stop(world, stop),
        _ => Err(RpcError::invalid_params(
            "give exactly one of `start` { scenario, channels? } or `stop` { out }",
        )),
    }
}

/// `feel.record { start }`.
fn record_start(world: &mut World, start: &Value) -> Result<Value, RpcError> {
    if !start.is_object() {
        return Err(RpcError::wrong_type("start", "an object { scenario, channels? }"));
    }
    let scenario = string_param(start, "scenario", "the scenario name written to the recording")?.to_string();
    let channels = match start.get("channels").filter(|v| !v.is_null()) {
        None => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<Vec<String>>>()
                .ok_or_else(|| RpcError::wrong_type("channels", "an array of channel names"))?,
        ),
        Some(_) => return Err(RpcError::wrong_type("channels", "an array of channel names")),
    };
    if !world.contains_resource::<FeelRecorder>() {
        return Err(no_recorder());
    }
    regia_physics::feel::start_in_world(world, &scenario, channels.as_deref()).map_err(|e| feel_error(&e))?;
    let recorder = world.resource::<FeelRecorder>();
    let names: Vec<&str> = match &channels {
        Some(list) => list.iter().map(String::as_str).collect(),
        None => recorder.probes().iter().map(|p| p.name.as_str()).collect(),
    };
    Ok(json!({ "scenario": scenario, "channels": names, "recording": recorder.is_recording() }))
}

/// `feel.record { stop }`.
fn record_stop(world: &mut World, stop: &Value) -> Result<Value, RpcError> {
    if !stop.is_object() {
        return Err(RpcError::wrong_type("stop", "an object { out }"));
    }
    let rel = string_param(stop, "out", "the project-relative .feelrec to write")?;
    // The path is checked before the recorder stops, so a refused path keeps the run going.
    let out = crate::req_path::project_path(world, "out", rel)?;
    let Some(mut recorder) = world.get_resource_mut::<FeelRecorder>() else {
        return Err(no_recorder());
    };
    let recording = recorder.stop_to_file(&out).map_err(|e| feel_error(&e))?;
    let duration = recording.rows.last().map_or(0.0, |row| row.t);
    Ok(json!({
        "out": rel,
        "scenario": recording.meta_value("scenario"),
        "rows": recording.rows.len(),
        "channels": recording.channels.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        "duration_s": duration,
    }))
}
