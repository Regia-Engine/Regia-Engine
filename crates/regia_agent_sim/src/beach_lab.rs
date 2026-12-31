// SPDX-License-Identifier: MPL-2.0
//! Beach lab scenarios on the agent protocol (ADR-16534, `book/agents/beach-lab.md`):
//! - `beach_lab.load`: read the bundled driftwood and pebble sidecars.
//! - `beach_lab.pebble_cost`: time rapier's step at 100, 500 and 2000 dynamic pebbles.
//! - `beach_lab.crater_flood`: dig a crater beside a swash strip and check volume.
//! - `beach_lab.driftwood`: buoyancy and off-centre roll of `root_flare` and `limb_fork`.

use regia_app::prelude::*;
use regia_physics::beach_pebbles::{self, PebbleCostError};
use regia_terrain::beach_lab::{self, BeachLabError};
use serde_json::{Value, json};

use crate::params::{check_known_and_types, opt_u64};
use crate::protocol::{self, RpcError};

const HINT: &str = "see book/agents/beach-lab.md";

/// Last beach-lab scenario results, for `play.expect` and `play.wait_until`.
#[derive(Resource, Debug, Clone, Default)]
pub struct BeachLabReport {
    /// `beach_lab.load` has run.
    pub loaded: bool,
    /// Driftwood bodies in the bundled sidecars.
    pub driftwood_count: u32,
    /// Pebble bodies in the bundled kit.
    pub pebble_bodies: u32,
    /// The flood met the volume, depth and wetness checks.
    pub crater_flooded: bool,
    /// Water depth in the crater cell, meters.
    pub crater_depth_m: f32,
    /// Relative volume error across the flood.
    pub crater_rel_error: f64,
    /// Swash volume before the dig, cubic meters.
    pub crater_volume_before: f64,
    /// Swash volume after the flood, cubic meters.
    pub crater_volume_after: f64,
    /// Wetness at the crater center, 0..=1.
    pub wetness: f32,
    /// Both named pieces displace more than their weight when submerged.
    pub driftwood_floats: bool,
    /// Both named pieces rolled toward their centers of mass.
    pub driftwood_rolled: bool,
    /// The last pebble run slept, woke, and ordered its percentiles.
    pub pebble_ready: bool,
    /// `p95_ms >= p50_ms` on the last pebble run.
    pub pebble_p95_ge_p50: bool,
    /// Upper-median step time of the last pebble run, milliseconds.
    pub pebble_p50_ms: f64,
    /// 95th percentile step time of the last pebble run, milliseconds.
    pub pebble_p95_ms: f64,
    /// Sphere count of the last pebble run.
    pub pebble_count: u32,
}

/// `BeachLab` predicate snapshot.
#[doc(hidden)]
pub fn snapshot(world: &World) -> Result<Value, String> {
    let report = world
        .get_resource::<BeachLabReport>()
        .ok_or_else(|| "no BeachLab in this app".to_owned())?;
    Ok(json!({
        "loaded": report.loaded,
        "driftwood_count": report.driftwood_count,
        "pebble_bodies": report.pebble_bodies,
        "crater_flooded": report.crater_flooded,
        "crater_depth_m": report.crater_depth_m,
        "crater_rel_error": report.crater_rel_error,
        "crater_volume_before": report.crater_volume_before,
        "crater_volume_after": report.crater_volume_after,
        "wetness": report.wetness,
        "driftwood_floats": report.driftwood_floats,
        "driftwood_rolled": report.driftwood_rolled,
        "pebble_ready": report.pebble_ready,
        "pebble_p95_ge_p50": report.pebble_p95_ge_p50,
        "pebble_p50_ms": report.pebble_p50_ms,
        "pebble_p95_ms": report.pebble_p95_ms,
        "pebble_count": report.pebble_count,
    }))
}

fn coded(reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(protocol::INVALID_PARAMS, reason, message, HINT)
}

fn report_mut(world: &mut World) -> Mut<'_, BeachLabReport> {
    if !world.contains_resource::<BeachLabReport>() {
        world.insert_resource(BeachLabReport::default());
    }
    world.resource_mut::<BeachLabReport>()
}

/// `beach_lab.load`.
#[doc(hidden)]
pub fn load(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("beach_lab.load", params, &[])?;
    let bundled = beach_lab::load_bundled_sidecars().map_err(import_error)?;
    let mut report = report_mut(world);
    report.loaded = true;
    report.driftwood_count = bundled.driftwood.len() as u32;
    report.pebble_bodies = bundled.pebbles.len() as u32;
    Ok(json!({
        "driftwood": report.driftwood_count,
        "pebbles": report.pebble_bodies,
        "sea_density": beach_lab::BEACH_SEA_DENSITY,
    }))
}

/// `beach_lab.pebble_cost`.
#[doc(hidden)]
pub fn pebble_cost(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("beach_lab.pebble_cost", params, &[])?;
    let Some(count) = opt_u64(params, "count")? else {
        return Err(coded("beach_lab_bad_count", "`count` is required"));
    };
    let Some(count) = u32::try_from(count)
        .ok()
        .filter(|count| beach_pebbles::PEBBLE_COST_COUNTS.contains(count))
    else {
        return Err(coded("beach_lab_bad_count", "count must be 100, 500 or 2000"));
    };
    let steps = opt_u64(params, "steps")?.unwrap_or(8);
    let Some(steps) = u32::try_from(steps)
        .ok()
        .filter(|steps| (1..=beach_pebbles::PEBBLE_COST_MAX_STEPS).contains(steps))
    else {
        return Err(coded(
            "beach_lab_bad_steps",
            format!("steps must be 1..={}", beach_pebbles::PEBBLE_COST_MAX_STEPS),
        ));
    };
    let timed = beach_pebbles::pebble_step_cost(count, steps).map_err(pebble_error)?;
    let p50_ms = timed.p50_ms;
    let p95_ms = timed.p95_ms;
    println!("beach-lab pebble count={count} p50_ms={p50_ms:.4} ms p95_ms={p95_ms:.4} ms");
    let ready = beach_pebbles::pebble_step_ok(&timed);
    let mut report = report_mut(world);
    report.pebble_ready = ready;
    report.pebble_p95_ge_p50 = timed.p95_ms >= timed.p50_ms;
    report.pebble_p50_ms = timed.p50_ms;
    report.pebble_p95_ms = timed.p95_ms;
    report.pebble_count = timed.count;
    Ok(json!({
        "count": timed.count,
        "steps": timed.steps,
        "asleep_at_spawn": timed.asleep_at_spawn,
        "awake_after_impulse": timed.awake_after_impulse,
        "p50_ms": timed.p50_ms,
        "p95_ms": timed.p95_ms,
        "ready": ready,
    }))
}

/// `beach_lab.crater_flood`.
#[doc(hidden)]
pub fn crater_flood(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("beach_lab.crater_flood", params, &[])?;
    let flood = beach_lab::crater_flood().map_err(flood_error)?;
    let volume_before_m3 = flood.volume_before_m3;
    let volume_after_sync_m3 = flood.volume_after_sync_m3;
    let volume_after_m3 = flood.volume_after_m3;
    let rel_error = flood.rel_error;
    let sync_rel_error = flood.sync_rel_error;
    let depth_m = flood.depth_m;
    let wetness = flood.wetness;
    println!(
        "beachlab crater volume_before={volume_before_m3:.8} volume_after_sync={volume_after_sync_m3:.8} volume_after={volume_after_m3:.8} rel={rel_error:.3e} sync_rel={sync_rel_error:.3e} depth={depth_m:.4} wetness={wetness:.4}"
    );
    let flooded = beach_lab::crater_flood_ok(&flood);
    let mut report = report_mut(world);
    report.crater_flooded = flooded;
    report.crater_depth_m = flood.depth_m;
    report.crater_rel_error = flood.rel_error;
    report.crater_volume_before = flood.volume_before_m3;
    report.crater_volume_after = flood.volume_after_m3;
    report.wetness = flood.wetness;
    Ok(json!({
        "volume_before_m3": flood.volume_before_m3,
        "volume_after_sync_m3": flood.volume_after_sync_m3,
        "volume_after_m3": flood.volume_after_m3,
        "rel_error": flood.rel_error,
        "sync_rel_error": flood.sync_rel_error,
        "depth_m": flood.depth_m,
        "wetness": flood.wetness,
        "generation": flood.generation,
        "started_dry": flood.started_dry,
        "flooded": flooded,
    }))
}

/// `beach_lab.driftwood`.
#[doc(hidden)]
pub fn driftwood(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("beach_lab.driftwood", params, &[])?;
    let rolls = beach_lab::driftwood_rolls().map_err(import_error)?;
    let keys = ["driftwood_root_flare_s1", "driftwood_limb_fork_s1"];
    let mut pieces = Vec::with_capacity(rolls.len());
    for (index, roll) in rolls.iter().enumerate() {
        let key = keys.get(index).copied().unwrap_or("driftwood");
        pieces.push(json!({
            "key": key,
            "name_hash": roll.name_hash,
            "mass_kg": roll.mass_kg,
            "hull_count": roll.hull_count,
            "floats": roll.floats,
            "rolled": roll.rolled,
            "com_y_before": roll.com_y_before,
            "com_y_after": roll.com_y_after,
        }));
    }
    let floats = rolls.iter().all(|roll| roll.floats) && rolls.len() == 2;
    let rolled = rolls.iter().all(|roll| roll.rolled) && rolls.len() == 2;
    let mut report = report_mut(world);
    report.driftwood_floats = floats;
    report.driftwood_rolled = rolled;
    Ok(json!({
        "floats": floats,
        "rolled": rolled,
        "pieces": pieces,
    }))
}

fn import_error(err: BeachLabError) -> RpcError {
    coded("beach_lab_import", err.to_string())
}

fn flood_error(err: BeachLabError) -> RpcError {
    coded("beach_lab_flood", err.to_string())
}

fn pebble_error(err: PebbleCostError) -> RpcError {
    match err {
        PebbleCostError::Count(_) => coded("beach_lab_bad_count", err.to_string()),
        PebbleCostError::Steps(_) => coded("beach_lab_bad_steps", err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn a_missing_pebble_count_is_refused_before_any_step() {
        let mut world = World::new();
        let err = pebble_cost(&mut world, &json!({})).expect_err("missing count");
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(Value::as_str),
            Some("beach_lab_bad_count")
        );
        assert!(world.get_resource::<BeachLabReport>().is_none());
    }
}
