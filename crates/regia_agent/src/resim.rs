// SPDX-License-Identifier: MPL-2.0
//! Diagnose a saved Strict simulation without driving the live world (ADR-17317).

use regia_app::prelude::World;
use regia_detsim::arena::ArenaScenario;
use regia_detsim::replay::{DesyncReplay, DesyncReplayRegistry, ReplayHook, Resim, read_input_log_header};
use regia_detsim::state::DetReadLimits;
use regia_ecs::prelude::{Resource, bevy_ecs};
use serde_json::{Value, json};

use crate::params::{check_known_and_types, opt_str, opt_u64};
use crate::protocol::{INVALID_PARAMS, RpcError};

/// Game steps available to `sim.resim`, looked up by the log's simulation tag.
///
/// Register a [`ReplayHook`] per game and insert this resource into the agent world.
/// Without a registered hook, only the built-in arena recording is understood.
#[derive(Resource, Default, Debug)]
pub struct ResimHooks(pub DesyncReplayRegistry);

fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: message.into(),
        data: Some(json!({
            "code": "F0002", "reason": reason,
            "hint": "Check the simulator, snapshot and recorded system hashes in book/agents/sim-resim.md",
        })),
    }
}

pub(crate) fn resim(world: &World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("sim.resim", params, &[])?;
    let window_ticks = opt_u64(params, "window_ticks")?
        .filter(|ticks| (1..=10_000).contains(ticks))
        .ok_or_else(|| RpcError::invalid_params("`window_ticks` must be an integer from 1 through 10000"))?;
    let _span = tracing::debug_span!("agent_sim_resim", window_ticks).entered();
    let limits = DetReadLimits::DEFAULT;
    let read = |name: &str| {
        let file = crate::replay::confine_replay_path(world, name)?;
        crate::req_path::read_file_capped(&file, limits.max_bytes as u64)
            .map_err(|error| refused("resim_read", format!("cannot read {name}: {error}")))
    };
    let path = opt_str(params, "path")?.ok_or_else(|| RpcError::invalid_params("`path` is required"))?;
    let log = read(path)?;
    let header = read_input_log_header(&log, limits).map_err(|e| refused(e.code(), e.to_string()))?;
    let arena = ReplayHook::<ArenaScenario, 3>::new();
    let hook = world
        .get_resource::<ResimHooks>()
        .and_then(|hooks| hooks.0.get(header.sim_tag))
        .or_else(|| (header.sim_tag == arena.sim_tag()).then_some(&arena as &dyn DesyncReplay))
        .ok_or_else(|| refused("unknown_sim", "no simulator registered for this input log"))?;
    let snapshot = opt_str(params, "snapshot")?.map(read).transpose()?;
    let ring = opt_str(params, "ring")?.map(read).transpose()?;
    let report = hook
        .resim(
            Resim { window_ticks },
            snapshot.as_deref(),
            &log,
            ring.as_deref(),
            limits,
        )
        .map_err(|e| refused(e.code(), e.to_string()))?;
    Ok(json!({
        "passed": report.systems.is_empty(),
        "start_tick": report.start_tick,
        "ticks_run": report.ticks_run,
        "first_diverging_tick": report.first_diverging_tick(),
        "system": report.systems.first().map(|d| d.system),
        "systems": report.systems.iter().map(|d| d.system).collect::<Vec<_>>(),
        "last_agreed": report.last_agreed,
        "desync_report": report.desync_report,
    }))
}

#[cfg(test)]
mod tests;
