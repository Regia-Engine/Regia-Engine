// SPDX-License-Identifier: MPL-2.0
//! The shared world displacement field on the agent protocol (ADR-16462,
//! `book/agents/world-displacement.md`): `world_displacement.set_waves` replaces the radial waves,
//! `world_displacement.set_tick` sets the game tick the field is drawn at, and
//! `world_displacement.status` reports the waves, the counts and the height bound, and probes the
//! field at points. Terrain, water, lava and grass all read the same field.
//!
//! Refusals carry `data.reason`, a lowercase code: `no_world_displacement`, `not_finite`,
//! `out_of_range`, `too_many_waves`, `bad_wave`, `bad_tick`.

use regia_app::prelude::*;
use regia_terrain::{
    DisplacementWave, MAX_WORLD_WAVE_HEIGHT_M, MAX_WORLD_WAVES, MAX_WORLD_WAVES_LOW_TIER, WorldDisplacement,
    WorldDisplacementError,
};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// Points one `world_displacement.status` call probes at most.
const PROBES_MAX: usize = 64;

/// Waves one `world_displacement.set_waves` call may list: past the cap the oldest are dropped,
/// so a longer list only costs parse time.
const LIST_MAX: usize = 256;

/// `err` with `data.reason = reason`.
fn with_reason(mut err: RpcError, reason: &str) -> RpcError {
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(reason.into()));
    }
    err
}

fn handle(world: &World) -> Result<WorldDisplacement, RpcError> {
    world.get_resource::<WorldDisplacement>().cloned().ok_or_else(|| {
        with_reason(
            RpcError::not_found(
                "no WorldDisplacement resource in this app",
                "add regia_terrain::TerrainPlugin, or insert regia_terrain::WorldDisplacement",
            ),
            "no_world_displacement",
        )
    })
}

fn report(handle: &WorldDisplacement) -> Result<Value, RpcError> {
    let status = serde_json::to_value(handle.status())
        .map_err(|e| RpcError::internal(format!("world displacement status serialization failed: {e}")))?;
    let waves = serde_json::to_value(handle.waves())
        .map_err(|e| RpcError::internal(format!("world displacement wave serialization failed: {e}")))?;
    Ok(json!({
        "status": status,
        "waves": waves,
        "max_waves": MAX_WORLD_WAVES,
        "max_waves_low_tier": MAX_WORLD_WAVES_LOW_TIER,
        "max_height_m": MAX_WORLD_WAVE_HEIGHT_M,
    }))
}

fn reason(err: &WorldDisplacementError) -> &'static str {
    match err {
        WorldDisplacementError::NotFinite { .. } => "not_finite",
        WorldDisplacementError::OutOfRange { .. } => "out_of_range",
    }
}

/// `world_displacement.set_waves`: `waves` (an array of wave objects with any of `center`,
/// `start_tick`, `tick_hz`, `speed`, `front_start`, `profile`, `max_height`, `ramp_up`,
/// `ramp_down`; missing fields take the defaults; `[]` clears the field) and optionally `cap`
/// (1 to 32 waves kept, the oldest dropped past it). Validated as a whole; a refusal keeps the waves
/// in use. Every draw applies them on its next frame.
pub fn set_waves(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let list = params.get("waves").and_then(Value::as_array).ok_or_else(|| {
        with_reason(
            RpcError::wrong_type("waves", "an array of wave objects"),
            "bad_wave",
        )
    })?;
    if list.len() > LIST_MAX {
        return Err(with_reason(
            RpcError::invalid_params(format!("at most {LIST_MAX} waves per call (got {})", list.len())),
            "too_many_waves",
        ));
    }
    let cap = match params.get("cap") {
        Some(v) => Some(
            v.as_u64()
                .filter(|c| (1..=MAX_WORLD_WAVES as u64).contains(c))
                .ok_or_else(|| {
                    with_reason(
                        RpcError::wrong_type("cap", "an integer from 1 to 32"),
                        "out_of_range",
                    )
                })?,
        ),
        None => None,
    };
    let mut waves = Vec::with_capacity(list.len());
    for (i, w) in list.iter().enumerate() {
        waves.push(
            serde_json::from_value::<DisplacementWave>(w.clone())
                .map_err(|e| with_reason(RpcError::invalid_params(format!("waves[{i}]: {e}")), "bad_wave"))?,
        );
    }
    let handle = handle(world)?;
    let before = report(&handle)?;
    let refused =
        |e: WorldDisplacementError| with_reason(RpcError::invalid_params(e.to_string()), reason(&e));
    // Before the cap: lowering it already drops waves.
    for (i, wave) in waves.iter().enumerate() {
        wave.validate(i).map_err(refused)?;
    }
    if let Some(cap) = cap {
        handle.set_wave_cap(cap as usize);
    }
    handle.set_waves(&waves).map_err(refused)?;
    Ok(json!({ "before": before, "after": report(&handle)? }))
}

/// `world_displacement.set_tick`: `tick` (the game tick, an unsigned integer) and optionally
/// `fraction` (the way to the next tick, `[0, 1)`, default 0). The field is a function of the
/// game tick only: the host calls this from its simulation step, and the previous tick it held
/// becomes the motion vectors' previous frame.
pub fn set_tick(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let tick = params
        .get("tick")
        .and_then(Value::as_u64)
        .ok_or_else(|| with_reason(RpcError::wrong_type("tick", "an unsigned integer"), "bad_tick"))?;
    let fraction = match params.get("fraction") {
        Some(v) => v
            .as_f64()
            .filter(|f| f.is_finite() && (0.0..1.0).contains(f))
            .ok_or_else(|| with_reason(RpcError::wrong_type("fraction", "a number in [0, 1)"), "bad_tick"))?,
        None => 0.0,
    };
    let handle = handle(world)?;
    handle.set_tick(tick, fraction as f32);
    report(&handle)
}

/// `world_displacement.status`: the waves, the counts (`waves`, `running`, `drawn`, `cap`,
/// `dropped`), the drawn tick and the summed height bound; with `at` (`[[x, z], ...]`, at most 64)
/// the field's height, gradient and the up normal it tilts to at each point.
pub fn status(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let handle = handle(world)?;
    let mut out = report(&handle)?;
    if let Some(points) = params.get("at") {
        let points = points
            .as_array()
            .ok_or_else(|| RpcError::wrong_type("at", "an array of [x, z] points"))?;
        if points.len() > PROBES_MAX {
            return Err(RpcError::invalid_params(format!(
                "at most {PROBES_MAX} points (got {})",
                points.len()
            )));
        }
        let field = handle.field();
        let mut probes = Vec::with_capacity(points.len());
        for (i, p) in points.iter().enumerate() {
            let pair = p.as_array().filter(|a| a.len() == 2);
            let coords = pair.and_then(|a| Some([a[0].as_f64()?, a[1].as_f64()?]));
            let Some([x, z]) = coords.filter(|c| c.iter().all(|v| v.is_finite())) else {
                return Err(with_reason(
                    RpcError::invalid_params(format!("at[{i}] must be [x, z] with finite numbers")),
                    "not_finite",
                ));
            };
            let [h, gx, gz] = field.sample(x as f32, z as f32);
            let (gx, gz) = (f64::from(gx), f64::from(gz));
            let len = (gx * gx + 1.0 + gz * gz).sqrt();
            probes.push(json!({
                "at": [x, z],
                "height": h,
                "gradient": [gx, gz],
                "normal": [-gx / len, 1.0 / len, -gz / len],
            }));
        }
        if let Value::Object(map) = &mut out {
            map.insert("probes".into(), Value::Array(probes));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_reason(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn methods_set_tick_and_probe_the_field() {
        let mut world = World::new();
        let err = status(&mut world, &json!({})).expect_err("no resource");
        assert_eq!(data_reason(&err), "no_world_displacement");
        world.insert_resource(WorldDisplacement::default());
        let rest = status(&mut world, &json!({})).expect("status");
        assert_eq!(rest["status"]["waves"], 0);
        assert_eq!(rest["status"]["height_bound_m"], 0.0);

        let wave = json!({
            "center": [10.0, -4.0],
            "start_tick": 100,
            "speed": 0.0,
            "front_start": 0.0,
            "profile": { "kind": "bell", "half_width": 6.0 },
            "max_height": 2.0,
            "ramp_up": 0.5,
            "ramp_down": 2.0,
        });
        let set = set_waves(&mut world, &json!({ "waves": [wave] })).expect("set");
        assert_eq!(set["before"]["status"]["waves"], 0);
        assert_eq!(set["after"]["status"]["waves"], 1);
        assert_eq!(set["after"]["status"]["height_bound_m"], 2.0);

        // Half a second into the ramp (30 ticks at 60 Hz) the crest is at full height.
        let ticked = set_tick(&mut world, &json!({ "tick": 130 })).expect("tick");
        assert_eq!(ticked["status"]["tick"], 130);
        assert_eq!(ticked["status"]["drawn"], 1);
        let probe = status(&mut world, &json!({ "at": [[10.0, -4.0], [100.0, 0.0]] })).expect("probe");
        let crest = probe["probes"][0]["height"].as_f64().expect("height");
        assert!((crest - 2.0).abs() < 1e-5, "{crest}");
        assert_eq!(probe["probes"][1]["height"], 0.0);
        assert!((probe["probes"][1]["normal"][1].as_f64().expect("ny") - 1.0).abs() < 1e-12);

        // Refusals name their reason and keep the waves in use.
        let err = set_waves(&mut world, &json!({ "waves": [{ "max_height": 1.0e9 }] })).expect_err("height");
        assert_eq!(data_reason(&err), "out_of_range");
        let err = set_waves(&mut world, &json!({ "waves": [{ "tint": 1 }] })).expect_err("field");
        assert_eq!(data_reason(&err), "bad_wave");
        let err = set_waves(&mut world, &json!({ "waves": [], "cap": 0 })).expect_err("cap");
        assert_eq!(data_reason(&err), "out_of_range");
        assert_eq!(
            status(&mut world, &json!({})).expect("status")["status"]["waves"],
            1
        );
        let err = set_tick(&mut world, &json!({ "tick": -1 })).expect_err("tick");
        assert_eq!(data_reason(&err), "bad_tick");
        let err = set_tick(&mut world, &json!({ "tick": 1, "fraction": 1.0 })).expect_err("fraction");
        assert_eq!(data_reason(&err), "bad_tick");
        let err = status(&mut world, &json!({ "at": [[f64::MAX, "x"]] })).expect_err("point");
        assert_eq!(data_reason(&err), "not_finite");

        // `[]` clears the field.
        set_waves(&mut world, &json!({ "waves": [] })).expect("clear");
        assert_eq!(
            status(&mut world, &json!({})).expect("status")["status"]["drawn"],
            0
        );
    }

    /// "Validated as a whole; a refusal keeps the waves in use": the cap too.
    #[test]
    fn a_refused_wave_list_keeps_the_cap_and_the_waves() {
        let mut world = World::new();
        world.insert_resource(WorldDisplacement::default());
        set_waves(&mut world, &json!({ "waves": [{}, {}, {}] })).expect("three waves");
        let before = status(&mut world, &json!({})).expect("status");
        let err = set_waves(
            &mut world,
            &json!({ "waves": [{ "max_height": 1.0e9 }], "cap": 1 }),
        )
        .expect_err("a bad wave");
        assert_eq!(data_reason(&err), "out_of_range");
        assert_eq!(status(&mut world, &json!({})).expect("status"), before);
        let set = set_waves(&mut world, &json!({ "waves": [{}, {}], "cap": 1 })).expect("set");
        assert_eq!(set["after"]["status"]["cap"], 1);
        assert_eq!(set["after"]["status"]["waves"], 1);
    }
}
