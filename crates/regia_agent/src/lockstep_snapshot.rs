// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of the ECS lockstep snapshot (ADR-8527, `book/agents/desync-hash-ecs.md`):
//! `sim.lockstep_snapshot` and `sim.lockstep_restore`.
//!
//! `sim.lockstep_snapshot` saves the world's lockstep state with
//! [`regia_framework::lockstep_ecs::save_lockstep_world`] and answers its size, tick and header hash;
//! debug builds also answer the bytes (hex). `sim.lockstep_restore` loads such bytes back (a rollback,
//! or a late-join rehearsal): debug builds only, a release build refuses it with
//! `lockstep_restore_disabled`.

use regia_app::prelude::*;
use regia_detsim::state::{DetReadLimits, read_header};
use regia_framework::lockstep_ecs::{LockstepSnapshotError, load_lockstep_world, save_lockstep_world};
use serde_json::{Value, json};

use crate::protocol::RpcError;

const SNAPSHOT: &str = "sim.lockstep_snapshot";
const RESTORE: &str = "sim.lockstep_restore";

/// Largest snapshot `sim.lockstep_restore` accepts, in bytes (the hex text is twice that).
pub const MAX_RESTORE_BYTES: usize = 16 << 20;

fn snapshot_error(method: &str, error: &LockstepSnapshotError) -> RpcError {
    match error {
        LockstepSnapshotError::NoLockstepWorld => RpcError::not_found(
            format!("{method}: this app registers no lockstep state [no_lockstep_world]"),
            "add regia_framework::desync_hash::DesyncHashPlugin::lockstep with lockstep_component / lockstep_resource",
        ),
        other => RpcError::invalid_params(format!("{method}: {other} [{}]", other.code())),
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
        out.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
    }
    out
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let raw = text.as_bytes();
    if !raw.len().is_multiple_of(2) {
        return None;
    }
    let (pairs, _) = raw.as_chunks::<2>();
    pairs
        .iter()
        .map(|&[high, low]| Some((digit(high)? << 4) | digit(low)?))
        .collect()
}

/// `sim.lockstep_snapshot {}`: `{ size, tick, header_hash, bytes_included, bytes? }`. `bytes` (hex) only in
/// debug builds.
pub fn sim_lockstep_snapshot(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    snapshot_with(world, cfg!(debug_assertions))
}

fn snapshot_with(world: &World, with_bytes: bool) -> Result<Value, RpcError> {
    let bytes = save_lockstep_world(world).map_err(|e| snapshot_error(SNAPSHOT, &e))?;
    let header = read_header(&bytes, DetReadLimits::DEFAULT)
        .map_err(|e| RpcError::internal(format!("{SNAPSHOT}: the saved frame does not read back: {e}")))?;
    let mut out = json!({
        "size": bytes.len(),
        "tick": header.tick,
        "header_hash": format!("{:016x}", header.body_hash),
        "bytes_included": with_bytes,
    });
    if with_bytes {
        out["bytes"] = Value::String(hex(&bytes));
    }
    Ok(out)
}

/// `sim.lockstep_restore { bytes }`: load a `sim.lockstep_snapshot` (hex) into the world; answers
/// `{ tick, entities, recorded }`. Debug builds only (`lockstep_restore_disabled` otherwise).
pub fn sim_lockstep_restore(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    restore_with(world, params, cfg!(debug_assertions))
}

fn restore_with(world: &mut World, params: &Value, allowed: bool) -> Result<Value, RpcError> {
    if !allowed {
        return Err(RpcError::new(
            crate::protocol::UNSUPPORTED,
            "F0013",
            format!(
                "{RESTORE}: restoring a lockstep world is a debug-build tool [lockstep_restore_disabled]"
            ),
            "run a debug build of the game (a release build never takes lockstep state from the agent)",
        ));
    }
    let bytes = match params.get("bytes") {
        Some(Value::String(text)) if text.len() <= MAX_RESTORE_BYTES * 2 => unhex(text).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "{RESTORE}: `bytes` must be the hex text sim.lockstep_snapshot answers [bad_bytes]"
            ))
        })?,
        Some(Value::String(_)) => {
            return Err(RpcError::invalid_params(format!(
                "{RESTORE}: `bytes` is over {MAX_RESTORE_BYTES} bytes [bad_bytes]"
            )));
        }
        _ => {
            return Err(RpcError::invalid_params(format!(
                "{RESTORE}: `bytes` (hex text from sim.lockstep_snapshot) is required [bad_bytes]"
            )));
        }
    };
    let restored = load_lockstep_world(world, &bytes).map_err(|e| snapshot_error(RESTORE, &e))?;
    Ok(json!({
        "tick": restored.tick,
        "entities": restored.entities,
        "recorded": restored.recorded,
    }))
}

#[cfg(test)]
mod tests;
