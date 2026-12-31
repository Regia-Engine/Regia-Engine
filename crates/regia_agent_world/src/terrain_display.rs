// SPDX-License-Identifier: MPL-2.0
//! Terrain display displacement on the agent protocol (ADR-16086,
//! `book/agents/terrain-display-displacement.md`): `terrain.display_displacement` reads the
//! [`TerrainDisplayDisplacement`] resource (waves, display clock, bounds),
//! `terrain.set_display_displacement` replaces the waves and/or sets the clock, and
//! `terrain.displayed_height` compares the exact height (what physics and simulation use) with
//! the displayed one (what is drawn and picked) at points.
//!
//! Refusals carry `data.reason`, a lowercase code: `no_terrain`, `not_finite`,
//! `negative_amplitude`, `wavelength_out_of_range`, `speed_out_of_range`, `amplitude_sum`,
//! `slope_sum`, `too_many_waves`, `bad_wave`.

use regia_app::prelude::*;
use regia_terrain::{
    DisplayDisplacement, DisplayDisplacementError, DisplayWave, MAX_DISPLAY_AMPLITUDE_M, MAX_DISPLAY_SLOPE,
    MAX_DISPLAY_WAVES, Terrain, TerrainDisplayDisplacement,
};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// Points one `terrain.displayed_height` call probes at most.
const PROBES_MAX: usize = 64;

/// `err` with `data.reason = reason`.
fn with_reason(mut err: RpcError, reason: &str) -> RpcError {
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(reason.into()));
    }
    err
}

fn handle(world: &World) -> Result<TerrainDisplayDisplacement, RpcError> {
    world
        .get_resource::<TerrainDisplayDisplacement>()
        .cloned()
        .ok_or_else(|| {
            RpcError::not_found(
                "no TerrainDisplayDisplacement resource in this app",
                "insert TerrainSharedDraw::display_displacement_handle() as a resource",
            )
        })
}

fn report(displacement: &DisplayDisplacement, time_s: f64) -> Result<Value, RpcError> {
    let waves = serde_json::to_value(displacement.waves)
        .map_err(|e| RpcError::internal(format!("display displacement serialization failed: {e}")))?;
    Ok(json!({
        "active": displacement.is_active(),
        "waves": waves,
        "time_s": time_s,
        "total_amplitude_m": displacement.total_amplitude_m(),
        "total_slope": displacement.total_slope(),
        "max_amplitude_m": MAX_DISPLAY_AMPLITUDE_M,
        "max_slope": MAX_DISPLAY_SLOPE,
        "max_waves": MAX_DISPLAY_WAVES,
    }))
}

fn reason(err: &DisplayDisplacementError) -> &'static str {
    match err {
        DisplayDisplacementError::NotFinite { .. } => "not_finite",
        DisplayDisplacementError::NegativeAmplitude { .. } => "negative_amplitude",
        DisplayDisplacementError::Wavelength { .. } => "wavelength_out_of_range",
        DisplayDisplacementError::Speed { .. } => "speed_out_of_range",
        DisplayDisplacementError::Amplitude { .. } => "amplitude_sum",
        DisplayDisplacementError::Slope { .. } => "slope_sum",
    }
}

/// `terrain.display_displacement`: the waves, the display clock, whether any wave is on, and the
/// amplitude and slope sums against their bounds.
pub fn get(world: &mut World) -> Result<Value, RpcError> {
    let (displacement, time_s) = handle(world)?.get();
    report(&displacement, time_s)
}

/// `terrain.set_display_displacement`: `waves` (up to four objects with any of `amplitude_m`,
/// `wavelength_m`, `direction_deg`, `speed_m_s`, `phase_turns`; missing fields take the defaults,
/// missing waves are off, `[]` turns the displacement off) and/or `time_s` (the display clock).
/// Validated as a whole; a refusal keeps the waves in use. The draw applies them on its next frame.
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let waves = params.get("waves");
    let time_s =
        match params.get("time_s") {
            Some(v) => Some(v.as_f64().filter(|t| t.is_finite()).ok_or_else(|| {
                with_reason(RpcError::wrong_type("time_s", "a finite number"), "not_finite")
            })?),
            None => None,
        };
    if waves.is_none() && time_s.is_none() {
        return Err(RpcError::invalid_params("pass `waves` and/or `time_s`"));
    }
    let handle = handle(world)?;
    let (before, before_t) = handle.get();
    if let Some(waves) = waves {
        let list = waves.as_array().ok_or_else(|| {
            with_reason(
                RpcError::wrong_type("waves", "an array of wave objects"),
                "bad_wave",
            )
        })?;
        if list.len() > MAX_DISPLAY_WAVES {
            return Err(with_reason(
                RpcError::invalid_params(format!("at most {MAX_DISPLAY_WAVES} waves (got {})", list.len())),
                "too_many_waves",
            ));
        }
        let mut displacement = DisplayDisplacement::default();
        for (i, w) in list.iter().enumerate() {
            displacement.waves[i] = serde_json::from_value::<DisplayWave>(w.clone())
                .map_err(|e| with_reason(RpcError::invalid_params(format!("waves[{i}]: {e}")), "bad_wave"))?;
        }
        handle
            .set(displacement)
            .map_err(|e| with_reason(RpcError::invalid_params(e.to_string()), reason(&e)))?;
    }
    if let Some(t) = time_s {
        handle.set_time(t);
    }
    let (after, after_t) = handle.get();
    Ok(json!({ "before": report(&before, before_t)?, "after": report(&after, after_t)? }))
}

/// `terrain.displayed_height`: at each of `at` (`[[x, z], ...]`, at most 64) on the first
/// terrain, the exact bilinear height, the display offset, the displayed height and the displayed
/// normal, at `time_s` (default: the display clock). Without the resource the offset is 0.
pub fn displayed_height(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let points = params
        .get("at")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::wrong_type("at", "an array of [x, z] points"))?;
    if points.len() > PROBES_MAX {
        return Err(RpcError::invalid_params(format!(
            "at most {PROBES_MAX} points (got {})",
            points.len()
        )));
    }
    let mut xz = Vec::with_capacity(points.len());
    for (i, p) in points.iter().enumerate() {
        let pair = p.as_array().filter(|a| a.len() == 2);
        let coords = pair.and_then(|a| Some([a[0].as_f64()?, a[1].as_f64()?]));
        match coords {
            Some([x, z]) if x.is_finite() && z.is_finite() => xz.push([x, z]),
            _ => {
                return Err(with_reason(
                    RpcError::invalid_params(format!("at[{i}] must be [x, z] with finite numbers")),
                    "not_finite",
                ));
            }
        }
    }
    let (displacement, clock) = world.get_resource::<TerrainDisplayDisplacement>().map_or(
        (DisplayDisplacement::default(), 0.0),
        TerrainDisplayDisplacement::get,
    );
    let time_s = match params.get("time_s") {
        Some(v) => v
            .as_f64()
            .filter(|t| t.is_finite())
            .ok_or_else(|| with_reason(RpcError::wrong_type("time_s", "a finite number"), "not_finite"))?,
        None => clock,
    };
    let mut query = world.query::<(Entity, &Terrain)>();
    let Some((entity, terrain)) = query.iter(world).next() else {
        return Err(with_reason(
            RpcError::not_found(
                "no Terrain in the world",
                "spawn an entity with regia_terrain::Terrain (the level's heightfield)",
            ),
            "no_terrain",
        ));
    };
    let probes: Vec<Value> = xz
        .iter()
        .map(|&[x, z]| {
            let exact = f64::from(terrain.map.sample_bilinear(x as f32, z as f32));
            let [offset, gx, gz] = displacement.offset_and_gradient(x, z, time_s);
            // The exact normal tilted by the waves' gradient, as the color pass does:
            // n ∝ (-hx, 1, -hz), so n - (gx, 0, gz)·n.y ∝ (-hx - gx, 1, -hz - gz).
            let [ex, ey, ez] = terrain.map.normal_at(x as f32, z as f32).map(f64::from);
            let ny = ey.max(1e-9);
            let (nx, nz) = (ex / ny - gx, ez / ny - gz);
            let len = (nx * nx + 1.0 + nz * nz).sqrt();
            json!({
                "at": [x, z],
                "exact_height": exact,
                "offset": offset,
                "displayed_height": exact + offset,
                "displayed_normal": [nx / len, 1.0 / len, nz / len],
            })
        })
        .collect();
    Ok(json!({
        "entity": entity.to_bits(),
        "active": displacement.is_active(),
        "time_s": time_s,
        "probes": probes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 128 m flat terrain at y = 2.
    fn flat_terrain() -> Terrain {
        let n = 129u32;
        let map =
            regia_terrain::TerrainMap::from_heights(n, n, vec![2.0; (n * n) as usize], 128.0, 10.0, -5.0)
                .expect("map");
        Terrain::new(
            &map.to_heightfield(),
            128.0,
            10.0,
            -5.0,
            regia_terrain::CdlodConfig::default(),
            3,
            regia_terrain::TerrainLayers::default(),
        )
        .expect("terrain")
    }

    fn data_reason(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn methods_set_read_and_probe_the_display_waves() {
        let mut world = World::new();
        assert!(get(&mut world).is_err(), "no resource");
        world.insert_resource(TerrainDisplayDisplacement::default());
        let off = get(&mut world).expect("get");
        assert_eq!(off["active"], false);

        let wave =
            json!({ "amplitude_m": 0.5, "wavelength_m": 20.0, "direction_deg": 90.0, "speed_m_s": 0.0 });
        let set_result = set(&mut world, &json!({ "waves": [wave], "time_s": 0.0 })).expect("set");
        assert_eq!(set_result["before"]["active"], false);
        assert_eq!(set_result["after"]["active"], true);
        assert_eq!(set_result["after"]["total_amplitude_m"], 0.5);

        // A refusal names its reason and keeps the waves in use.
        let too_tall = json!({ "waves": [{ "amplitude_m": 9.0, "wavelength_m": 4000.0 }] });
        let err = set(&mut world, &too_tall).expect_err("amplitude sum over the bound");
        assert_eq!(data_reason(&err), "amplitude_sum");
        let err = set(
            &mut world,
            &json!({ "waves": [{ "amplitude_m": 0.1, "wavelength_m": 0.01 }] }),
        )
        .expect_err("wavelength");
        assert_eq!(data_reason(&err), "wavelength_out_of_range");
        let err = set(
            &mut world,
            &json!({ "waves": [{ "amplitude_m": 0.1, "color": 1 }] }),
        )
        .expect_err("field");
        assert_eq!(data_reason(&err), "bad_wave");
        assert_eq!(get(&mut world).expect("get")["total_amplitude_m"], 0.5);

        let err = displayed_height(&mut world, &json!({ "at": [[0.0, 0.0]] })).expect_err("no terrain");
        assert_eq!(data_reason(&err), "no_terrain");
        world.spawn(flat_terrain());
        // Direction 90° travels along +X: a quarter wavelength in, the offset is the amplitude.
        let probe = displayed_height(&mut world, &json!({ "at": [[5.0, 7.0], [0.0, 0.0]] })).expect("probe");
        let p = &probe["probes"][0];
        let exact = p["exact_height"].as_f64().expect("exact");
        let offset = p["offset"].as_f64().expect("offset");
        // The terrain stores 16-bit heights over its 10 m scale: the exact height is 2 m within a step.
        assert!((exact - 2.0).abs() < 10.0 / 65535.0, "{exact}");
        assert!((offset - 0.5).abs() < 1e-12, "{offset}");
        let displayed = p["displayed_height"].as_f64().expect("displayed");
        assert!((displayed - (exact + 0.5)).abs() < 1e-9, "{displayed}");
        // At a crest the slope is zero: the displayed normal is up.
        assert!((p["displayed_normal"][1].as_f64().expect("ny") - 1.0).abs() < 1e-9);
        // At x = 0 the surface rises at 2π·a/λ along +X: the normal leans to -X.
        let n0 = &probe["probes"][1]["displayed_normal"];
        let slope = std::f64::consts::TAU * 0.5 / 20.0;
        let nx = n0[0].as_f64().expect("nx");
        assert!((nx + slope / (1.0 + slope * slope).sqrt()).abs() < 1e-9, "{nx}");

        // `[]` turns the waves off.
        set(&mut world, &json!({ "waves": [] })).expect("off");
        let probe = displayed_height(&mut world, &json!({ "at": [[5.0, 7.0]] })).expect("probe");
        assert_eq!(probe["probes"][0]["offset"], 0.0);
        assert!(set(&mut world, &json!({})).is_err(), "nothing to set");
        assert!(set(&mut world, &json!({ "time_s": "soon" })).is_err());
    }
}
