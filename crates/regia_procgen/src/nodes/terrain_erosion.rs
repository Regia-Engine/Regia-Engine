// SPDX-License-Identifier: MPL-2.0
//! `terrain.erode_grid` and `terrain.erode_thermal_aniso`: the grid hydraulic and anisotropic
//! thermal passes of `regia_terrain::erosion_maps` as bake-only terrain edits (ADR-15404).
//!
//! Each takes a `Ground` item, erodes it, records one terrain edit with the changed samples and
//! passes the eroded ground on (pin `out`), so the nodes chain with the other terrain operators.
//! The three erosion maps leave on the `flow`, `deposit` and `wear` mask pins, scaled to 0..1 by
//! their largest value (flow squared to emphasize concentrated channels over diffuse sheet water), on the same
//! texel grid as `terrain.slope_mask`.

use std::sync::Arc;

use regia_terrain::erosion_maps::{
    AnisoThermalParams, ErosionMap, ErosionMaps, GridErosionParams, grid_erode_checked,
    grid_erosion_peak_bytes, thermal_aniso_peak_bytes, thermal_erode_aniso_checked,
};
use regia_terrain::ops::GridFrame;
use regia_terrain::{BakeError, PlatformClass};

use crate::data::{Bundle, DataItem, DataKind, KindSet, MaskData, Payload};
use crate::exec::NodeCtx;
use crate::nodes::roads::GROUND;
use crate::nodes::terrain_ops::{commit, gate, ground_of, seed_of};
use crate::nodes::{BuiltinNode, NodeError, PinSpec, SettingType as T, Settings, num, pin_out, pin_req};

const MASK: KindSet = KindSet(1 << DataKind::Mask as u16);

/// The family table.
pub(crate) const NODES: &[BuiltinNode] = &[
    BuiltinNode::new(
        "terrain.erode_grid",
        "terrain",
        "Bake only: pipe-model water and sediment erosion on the ground grid; outputs the eroded ground and flow, deposit and wear masks",
        &[
            num("iterations", T::Int, "200", 1.0, 100_000.0, "Simulation steps"),
            num("dt", T::Float, "0.05", 0.0001, 1.0, "Time step, seconds"),
            num("rain", T::Float, "0.01", 0.0, 10.0, "Water added per cell per step, meters"),
            num("rain_jitter", T::Float, "0.5", 0.0, 1.0, "Random spread of the rain per cell, fraction"),
            num("capacity", T::Float, "0.1", 0.0, 100.0, "Sediment capacity factor"),
            num("min_tilt", T::Float, "0.05", 0.0, 1.0, "Smallest slope sine used for capacity on flat ground"),
            num("erode_rate", T::Float, "0.1", 0.0, 1.0, "Fraction of the capacity shortfall picked up per step"),
            num("deposit_rate", T::Float, "0.1", 0.0, 1.0, "Fraction of the capacity excess laid down per step"),
            num("evaporate", T::Float, "0.02", 0.0, 1.0, "Fraction of the water lost per step"),
            num("seed", T::Int, "0", 0.0, 4_294_967_295.0, "Added to the node seed (rain jitter)"),
        ],
        pins_erosion,
        eval_grid,
    )
    .uncached()
    .world(),
    BuiltinNode::new(
        "terrain.erode_thermal_aniso",
        "terrain",
        "Bake only: talus slumping with one talus down the strata dip and another against it; outputs the eroded ground and flow (contributing area), deposit and wear masks",
        &[
            num("dip_deg", T::Float, "0.0", -360.0, 360.0, "Dip direction, degrees from +X toward +Z"),
            num("talus_dip", T::Float, "0.6", 0.0, 100.0, "Steepest stable height step down the dip, meters per cell"),
            num("talus_scarp", T::Float, "1.2", 0.0, 100.0, "Steepest stable height step against the dip, meters per cell"),
            num("amount", T::Float, "0.5", 0.0, 1.0, "Fraction of the excess moved per sweep"),
            num("iterations", T::Int, "50", 1.0, 100_000.0, "Sweeps (stops early when nothing moves)"),
        ],
        pins_erosion,
        eval_thermal,
    )
    .uncached()
    .world(),
];

fn pins_erosion(_: &Settings) -> PinSpec {
    PinSpec::new(
        vec![pin_req("ground", GROUND)],
        vec![
            pin_out("out", GROUND),
            pin_out("flow", MASK),
            pin_out("deposit", MASK),
            pin_out("wear", MASK),
        ],
    )
}

/// Bounds the solver plus its retained input, and the edit records plus normalized output maps,
/// before cloning the source grid. The evaluator separately accounts for other nodes' outputs.
fn precheck(ctx: &NodeCtx<'_>, id: &str, size: [u32; 2], solver_peak: u64) -> Result<u64, NodeError> {
    let cells = u64::from(size[0]) * u64::from(size[1]);
    let estimate = solver_peak
        .saturating_add(cells.saturating_mul(4))
        .max(cells.saturating_mul(48));
    let budget = (ctx.limits().memory_bytes as u64).min(PlatformClass::Desktop.memory_budget());
    if estimate > budget {
        return Err(bake_error(
            id,
            &BakeError::LimitExceeded {
                limit: "memory_bytes",
                estimate,
                budget,
            },
        ));
    }
    Ok(budget)
}

fn bake_error(id: &str, e: &BakeError) -> NodeError {
    match e {
        BakeError::LimitExceeded { estimate, budget, .. } => NodeError::new(
            "limit_exceeded",
            format!("{id}: estimated peak {estimate} bytes is above the {budget}-byte budget"),
        ),
        BakeError::InvalidParams { param, message } => {
            NodeError::new("op_bad_param", format!("{id}: `{param}`: {message}"))
        }
    }
}

fn eval_grid(ctx: &mut NodeCtx<'_>, inputs: &[Bundle], s: &Settings) -> Result<Vec<Bundle>, NodeError> {
    let _span = tracing::info_span!(target: "regia_procgen", "procgen.terrain_erode_grid").entered();
    const ID: &str = "terrain.erode_grid";
    gate(ctx, ID)?;
    let (item, g, frame) = ground_of(inputs, 0, ID)?;
    let cell_m = frame.cell_m[0] as f32;
    let params = GridErosionParams {
        iterations: s.i("iterations").clamp(1, 100_000) as u32,
        dt: s.f("dt") as f32,
        cell_m,
        pipe_area: cell_m * cell_m,
        rain: s.f("rain") as f32,
        rain_jitter: s.f("rain_jitter") as f32,
        capacity: s.f("capacity") as f32,
        min_tilt: s.f("min_tilt") as f32,
        erode_rate: s.f("erode_rate") as f32,
        deposit_rate: s.f("deposit_rate") as f32,
        evaporate: s.f("evaporate") as f32,
        ..GridErosionParams::default()
    };
    let size = [frame.cols, frame.rows];
    let budget = precheck(ctx, ID, size, grid_erosion_peak_bytes(size))?;
    let mut heights = g.heights.clone();
    let run = grid_erode_checked(
        &mut heights,
        [frame.cols, frame.rows],
        &params,
        u64::from(seed_of(ctx, s)),
        budget,
    )
    .map_err(|e| bake_error(ID, &e))?;
    let ground = commit(ctx, &item, &g, &frame, heights);
    outputs(ground, &run.maps, &frame)
}

fn eval_thermal(ctx: &mut NodeCtx<'_>, inputs: &[Bundle], s: &Settings) -> Result<Vec<Bundle>, NodeError> {
    let _span = tracing::info_span!(target: "regia_procgen", "procgen.terrain_erode_thermal_aniso").entered();
    const ID: &str = "terrain.erode_thermal_aniso";
    gate(ctx, ID)?;
    let (item, g, frame) = ground_of(inputs, 0, ID)?;
    let params = AnisoThermalParams {
        dip: dip_vector(s.f("dip_deg")),
        talus_dip: s.f("talus_dip") as f32,
        talus_scarp: s.f("talus_scarp") as f32,
        amount: s.f("amount") as f32,
        iterations: s.i("iterations").clamp(1, 100_000) as u32,
        threads: 0,
    };
    let size = [frame.cols, frame.rows];
    let budget = precheck(ctx, ID, size, thermal_aniso_peak_bytes(size))?;
    let mut heights = g.heights.clone();
    let run =
        thermal_erode_aniso_checked(&mut heights, size, &params, budget).map_err(|e| bake_error(ID, &e))?;
    let ground = commit(ctx, &item, &g, &frame, heights);
    outputs(ground, &run.maps, &frame)
}

/// The dip vector for `deg` degrees from +X toward +Z. Exact on the axes; in between it uses a
/// rational sine approximation (no libm, length within 0.01 of 1), which only steers the talus
/// blend, and the pass normalizes the vector.
fn dip_vector(deg: f64) -> [f32; 2] {
    let t = deg.rem_euclid(360.0) / 90.0;
    let quarter = t.floor();
    let f = t - quarter;
    // sin(f · 90°) on [0, 1] by Bhaskara's rational approximation, then cos by symmetry.
    let bhaskara = |u: f64| {
        let x = u * 180.0;
        4.0 * x * (180.0 - x) / (40_500.0 - x * (180.0 - x))
    };
    let (s, c) = (bhaskara(f * 0.5), bhaskara((1.0 - f) * 0.5));
    let [x, z] = match quarter as i64 {
        0 => [c, s],
        1 => [-s, c],
        2 => [-c, -s],
        _ => [s, -c],
    };
    [x as f32, z as f32]
}

fn outputs(ground: Bundle, maps: &ErosionMaps, frame: &GridFrame) -> Result<Vec<Bundle>, NodeError> {
    let mut out = vec![ground];
    for map in ErosionMap::ALL {
        out.push(mask_of(maps.get(map), map, frame)?);
    }
    Ok(out)
}

/// One map as a 0..1 mask on the ground's samples.
fn mask_of(values: &[f32], map: ErosionMap, frame: &GridFrame) -> Result<Bundle, NodeError> {
    let scale = values
        .iter()
        .fold(0.0f32, |acc, v| if v.is_finite() && *v > acc { *v } else { acc });
    let normalized: Vec<f32> = values
        .iter()
        .map(|v| {
            if scale <= 0.0 || !v.is_finite() || *v <= 0.0 {
                return 0.0;
            }
            let t = (f64::from(*v) / f64::from(scale)).min(1.0);
            (if map == ErosionMap::Flow { t * t } else { t }) as f32
        })
        .collect();
    // Texel centers sit on the samples, so the rectangle reaches half a cell past them.
    let [x0, z0] = frame.position(0, 0);
    let [x1, z1] = frame.position(frame.cols - 1, frame.rows - 1);
    let (hx, hz) = (frame.cell_m[0] * 0.5, frame.cell_m[1] * 0.5);
    let rect = [
        (x0 - hx) as f32,
        (z0 - hz) as f32,
        (x1 + hx) as f32,
        (z1 + hz) as f32,
    ];
    let mask = MaskData::new(rect, frame.cols, frame.rows, normalized, true)
        .map_err(|e| NodeError::new("op_bad_grid", e))?;
    Ok(Bundle::one(DataItem::new(Payload::Mask(Arc::new(mask)))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dip_vector_is_exact_on_the_axes_and_unit_between() {
        assert_eq!(dip_vector(0.0), [1.0, 0.0]);
        assert_eq!(dip_vector(90.0), [0.0, 1.0]);
        assert_eq!(dip_vector(180.0), [-1.0, 0.0]);
        assert_eq!(dip_vector(-90.0), [0.0, -1.0]);
        for k in 0..72 {
            let [x, z] = dip_vector(f64::from(k) * 5.0 + 1.0);
            let len = (x * x + z * z).sqrt();
            assert!((len - 1.0).abs() < 0.01, "{k}: {len}");
        }
    }
}
