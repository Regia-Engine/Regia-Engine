// SPDX-License-Identifier: MPL-2.0
//! `terrain.carve_channel`, `terrain.carve_fjord`, `terrain.grooves`, `terrain.open_pit` and
//! `terrain.slope_mask`: the carving and analysis operators of `regia_gen::terrain_ops` as
//! bake-only terrain edits (partner absorb row C-19, ADR-8515).
//!
//! Channels and fjords follow each input spline (flattened to a polyline within 0.05 m; flow runs
//! from the first control point to the last); an open pit fills each closed spline or polygon
//! outer ring. Like the C-18 operators (`terrain.terrace`, …) they take a `Ground` item, record one
//! terrain edit holding the samples they changed and their heights before, and pass the changed
//! ground on, so they chain. `terrain.open_pit` also outputs its gallery portals as points (`y` is
//! the bench height, rotated so local +X runs into the wall). `terrain.slope_mask` turns the ground
//! into a mask of slope for scatter and biome rules; it edits nothing.

use std::sync::Arc;

use regia_gen::terrain_ops::{
    ChannelParams, FjordParams, GrooveParams, GrooveSet, OpGrid, PitParams, TerrainOpError, carve_channel,
    carve_fjord, carve_open_pit, groove_field, slope_map,
};
use regia_terrain::ops::GridFrame;

use crate::data::{Bundle, DataItem, DataKind, KindSet, MaskData, Payload, Point, PointSet};
use crate::exec::NodeCtx;
use crate::nodes::roads::GROUND;
use crate::nodes::spline::{POLYGON, SPLINE};
use crate::nodes::terrain_ops::{commit, gate, ground_of, seed_of};
use crate::nodes::{
    BuiltinNode, NodeError, POINTS, PinSpec, SettingType as T, Settings, input, num, pin_out, pin_req, set,
};

/// The family table.
pub(crate) const NODES: &[BuiltinNode] = &[
    BuiltinNode::new(
        "terrain.carve_channel",
        "terrain",
        "Bake only: carves a flat-floored channel along each spline; the floor never rises downstream, banks at a fixed angle, optional islands",
        &[
            num("width_m", T::Float, "20.0", 0.01, 1.0e5, "Floor width, meters"),
            num("depth_m", T::Float, "5.0", 0.0, 1.0e4, "Cut below the ground along the line, meters"),
            num("bank_slope_deg", T::Float, "30.0", 1.0, 89.0, "Bank angle above horizontal, degrees"),
            set("downhill_only", T::Bool, "true", "Keep the floor non-increasing from the first control point to the last"),
            num("islands", T::Int, "0", 0.0, 64.0, "Teardrop islands left standing"),
            num("island_length_m", T::Float, "0.0", 0.0, 1.0e5, "Island length along the flow, meters (0 = 4 x width)"),
            num("island_width_m", T::Float, "0.0", 0.0, 1.0e5, "Island width, meters (0 = 0.4 x width)"),
            num("seed", T::Int, "0", 0.0, 4_294_967_295.0, "Added to the node seed (island placement)"),
        ],
        pins_line_ground,
        eval_channel,
    )
    .uncached()
    .world(),
    BuiltinNode::new(
        "terrain.carve_fjord",
        "terrain",
        "Bake only: carves a U-shaped valley along each spline: a flat floor, a rounded fillet and steep walls",
        &[
            num("floor_height_m", T::Float, "0.0", -1.0e5, 1.0e5, "Floor height, meters"),
            num("floor_width_m", T::Float, "40.0", 0.01, 1.0e5, "Flat floor width, meters"),
            num("wall_slope_deg", T::Float, "65.0", 1.0, 89.0, "Wall angle above horizontal, degrees"),
            num("fillet_m", T::Float, "-1.0", -1.0, 1.0e5, "Floor-to-wall rounding, meters (-1 = floor width / 4)"),
        ],
        pins_line_ground,
        eval_fjord,
    )
    .uncached()
    .world(),
    BuiltinNode::new(
        "terrain.grooves",
        "terrain",
        "Bake only: cuts parallel grooves (striations, plough lines), optionally crossed by a second set",
        &[
            num("spacing_m", T::Float, "40.0", 0.01, 1.0e5, "Groove spacing, meters"),
            num("depth_m", T::Float, "3.0", -1.0e4, 1.0e4, "Groove depth, meters"),
            num("angle_deg", T::Float, "0.0", -360.0, 360.0, "Direction the grooves run, degrees from +X toward +Z"),
            num("width_frac", T::Float, "0.3", 0.001, 1.0, "Groove width as a fraction of the spacing"),
            num("wobble_m", T::Float, "0.0", 0.0, 1.0e4, "Sideways meander, meters"),
            num("depth_variation", T::Float, "0.2", 0.0, 1.0, "Per-groove random depth scaling"),
            set("cross", T::Bool, "false", "Cut a second set across the first"),
            num("cross_spacing_m", T::Float, "60.0", 0.01, 1.0e5, "Second set spacing, meters"),
            num("cross_depth_m", T::Float, "3.0", -1.0e4, 1.0e4, "Second set depth, meters"),
            num("cross_angle_deg", T::Float, "90.0", -360.0, 360.0, "Second set direction, degrees"),
            num("cross_width_frac", T::Float, "0.3", 0.001, 1.0, "Second set width fraction"),
            num("seed", T::Int, "0", 0.0, 4_294_967_295.0, "Added to the node seed"),
        ],
        pins_ground,
        eval_grooves,
    )
    .uncached()
    .world(),
    BuiltinNode::new(
        "terrain.open_pit",
        "terrain",
        "Bake only: carves an open-pit mine inside each closed outline: benches, haul ramps at a grade limit, slumps; outputs gallery portals",
        &[
            num("bench_height_m", T::Float, "12.0", 0.01, 1.0e4, "Drop of each face, meters"),
            num("bench_width_m", T::Float, "20.0", 0.01, 1.0e4, "Width of each flat bench, meters"),
            num("face_angle_deg", T::Float, "62.0", 20.0, 85.0, "Face angle above horizontal, degrees"),
            num("benches", T::Int, "4", 1.0, 64.0, "Benches including the floor"),
            num("ramp_width_m", T::Float, "14.0", 0.01, 1.0e4, "Haul ramp width, meters"),
            num("ramp_grade_pct", T::Float, "10.0", 0.5, 40.0, "Haul ramp grade limit, percent"),
            num("ramps", T::Int, "1", 0.0, 8.0, "Haul ramps"),
            num("slumps", T::Int, "0", 0.0, 32.0, "Talus slumps on the walls"),
            num("slump_repose_deg", T::Float, "35.0", 1.0, 89.0, "Slump angle of repose, degrees"),
            num("portals_per_bench", T::Int, "2", 0.0, 64.0, "Gallery portals per bench face"),
            set("winding", T::Enum(&["seed", "clockwise", "counter_clockwise"]), "seed", "Ramp winding"),
            num("seed", T::Int, "0", 0.0, 4_294_967_295.0, "Added to the node seed"),
        ],
        pins_pit,
        eval_open_pit,
    )
    .uncached()
    .world(),
    BuiltinNode::new(
        "terrain.slope_mask",
        "terrain",
        "A mask of ground slope over the captured rectangle: 1 at or below min_deg, 0 at or above max_deg, linear between",
        &[
            num("min_deg", T::Float, "15.0", 0.0, 90.0, "Slope at and below which the mask is 1, degrees"),
            num("max_deg", T::Float, "35.0", 0.0, 90.0, "Slope at and above which the mask is 0, degrees"),
            set("invert", T::Bool, "false", "Mark steep ground instead (1 - mask)"),
        ],
        pins_mask,
        eval_slope_mask,
    )
    .world(),
];

const LINE: KindSet = KindSet(SPLINE.0 | POLYGON.0);
const MASK: KindSet = KindSet(1 << DataKind::Mask as u16);

fn pins_ground(_: &Settings) -> PinSpec {
    PinSpec::new(vec![pin_req("ground", GROUND)], vec![pin_out("out", GROUND)])
}

fn pins_line_ground(_: &Settings) -> PinSpec {
    PinSpec::new(
        vec![pin_req("in", SPLINE), pin_req("ground", GROUND)],
        vec![pin_out("out", GROUND)],
    )
}

fn pins_pit(_: &Settings) -> PinSpec {
    PinSpec::new(
        vec![pin_req("in", LINE), pin_req("ground", GROUND)],
        vec![pin_out("out", GROUND), pin_out("portals", POINTS)],
    )
}

fn pins_mask(_: &Settings) -> PinSpec {
    PinSpec::new(vec![pin_req("ground", GROUND)], vec![pin_out("out", MASK)])
}

fn op_error(e: &TerrainOpError) -> NodeError {
    NodeError::new(e.code(), e.to_string())
}

/// C-18's frame as this crate's frame (the same fields).
fn op_grid(f: &GridFrame) -> OpGrid {
    OpGrid {
        cols: f.cols,
        rows: f.rows,
        cell_m: f.cell_m,
        origin: f.origin,
        first: f.first,
    }
}

/// The open polylines of input pin 0 (splines flattened within 0.05 m), in item order.
fn polylines(inputs: &[Bundle]) -> Vec<Vec<[f64; 2]>> {
    input(inputs, 0)
        .0
        .iter()
        .filter_map(|i| match &i.payload {
            Payload::Spline(sp) => Some(
                sp.spline
                    .to_polyline(0.05)
                    .iter()
                    .map(|p| [f64::from(p.x), f64::from(p.z)])
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

/// The closed outlines of input pin 0: closed splines and polygon outer rings, in item order,
/// without a repeated closing point.
fn outlines(inputs: &[Bundle]) -> Vec<Vec<[f64; 2]>> {
    let mut out = Vec::new();
    for item in &input(inputs, 0).0 {
        let mut ring: Vec<[f64; 2]> = match &item.payload {
            Payload::Spline(sp) if sp.spline.closed => sp
                .spline
                .to_polyline(0.05)
                .iter()
                .map(|p| [f64::from(p.x), f64::from(p.z)])
                .collect(),
            Payload::Polygon(pg) => match pg.rings.first() {
                Some(r) => r
                    .iter()
                    .map(|p| [pg.origin[0] + p[0], pg.origin[2] + p[1]])
                    .collect(),
                None => continue,
            },
            _ => continue,
        };
        while ring.len() > 1 && ring.first() == ring.last() {
            ring.pop();
        }
        out.push(ring);
    }
    out
}

fn eval_channel(ctx: &mut NodeCtx<'_>, inputs: &[Bundle], s: &Settings) -> Result<Vec<Bundle>, NodeError> {
    let _span = tracing::info_span!(target: "regia_procgen", "procgen.terrain_carve_channel").entered();
    gate(ctx, "terrain.carve_channel")?;
    let (item, g, frame) = ground_of(inputs, 1, "terrain.carve_channel")?;
    let grid = op_grid(&frame);
    let mut heights = g.heights.clone();
    for line in polylines(inputs) {
        ctx.check_cancel()?;
        let mut p = ChannelParams::new(line, s.f("width_m"), s.f("depth_m"));
        p.bank_slope_deg = s.f("bank_slope_deg");
        p.downhill_only = s.b("downhill_only");
        p.islands = s.i("islands").clamp(0, 64) as u32;
        p.island_length_m = Some(s.f("island_length_m")).filter(|v| *v > 0.0);
        p.island_width_m = Some(s.f("island_width_m")).filter(|v| *v > 0.0);
        p.seed = seed_of(ctx, s);
        heights = carve_channel(&grid, &heights, &p).map_err(|e| op_error(&e))?;
    }
    Ok(vec![commit(ctx, &item, &g, &frame, heights)])
}

fn eval_fjord(ctx: &mut NodeCtx<'_>, inputs: &[Bundle], s: &Settings) -> Result<Vec<Bundle>, NodeError> {
    let _span = tracing::info_span!(target: "regia_procgen", "procgen.terrain_carve_fjord").entered();
    gate(ctx, "terrain.carve_fjord")?;
    let (item, g, frame) = ground_of(inputs, 1, "terrain.carve_fjord")?;
    let grid = op_grid(&frame);
    let mut heights = g.heights.clone();
    for line in polylines(inputs) {
        ctx.check_cancel()?;
        let mut p = FjordParams::new(line, s.f("floor_height_m"), s.f("floor_width_m"));
        p.wall_slope_deg = s.f("wall_slope_deg");
        p.fillet_m = Some(s.f("fillet_m")).filter(|v| *v >= 0.0);
        heights = carve_fjord(&grid, &heights, &p).map_err(|e| op_error(&e))?;
    }
    Ok(vec![commit(ctx, &item, &g, &frame, heights)])
}

fn eval_grooves(ctx: &mut NodeCtx<'_>, inputs: &[Bundle], s: &Settings) -> Result<Vec<Bundle>, NodeError> {
    let _span = tracing::info_span!(target: "regia_procgen", "procgen.terrain_grooves").entered();
    gate(ctx, "terrain.grooves")?;
    let (item, g, frame) = ground_of(inputs, 0, "terrain.grooves")?;
    let mut p = GrooveParams::new(GrooveSet::new(
        s.f("spacing_m"),
        s.f("depth_m"),
        s.f("angle_deg"),
        s.f("width_frac"),
    ));
    p.wobble_m = s.f("wobble_m");
    p.depth_variation = s.f("depth_variation");
    p.seed = seed_of(ctx, s);
    if s.b("cross") {
        p.cross = Some(GrooveSet::new(
            s.f("cross_spacing_m"),
            s.f("cross_depth_m"),
            s.f("cross_angle_deg"),
            s.f("cross_width_frac"),
        ));
    }
    let out = groove_field(&op_grid(&frame), &g.heights, &p).map_err(|e| op_error(&e))?;
    Ok(vec![commit(ctx, &item, &g, &frame, out)])
}

/// A rotation about +Y turning local +X onto `dir` (x, z).
fn yaw_toward(dir: [f64; 2]) -> [f32; 4] {
    // Half-angle form without trigonometry: q = normalize(1 + cos θ, axis · sin θ) about −Y
    // (a positive angle from +X toward +Z is a negative rotation about +Y).
    let (c, s) = (dir[0], dir[1]);
    let (w, y) = (1.0 + c, -s);
    let n = (w * w + y * y).sqrt();
    if n < 1e-9 {
        return [0.0, 1.0, 0.0, 0.0];
    }
    [0.0, (y / n) as f32, 0.0, (w / n) as f32]
}

fn eval_open_pit(ctx: &mut NodeCtx<'_>, inputs: &[Bundle], s: &Settings) -> Result<Vec<Bundle>, NodeError> {
    let _span = tracing::info_span!(target: "regia_procgen", "procgen.terrain_open_pit").entered();
    gate(ctx, "terrain.open_pit")?;
    let (item, g, frame) = ground_of(inputs, 1, "terrain.open_pit")?;
    let grid = op_grid(&frame);
    let mut heights = g.heights.clone();
    let mut portals = PointSet::new();
    for (k, outline) in outlines(inputs).into_iter().enumerate() {
        ctx.check_cancel()?;
        let mut p = PitParams::new(outline);
        p.bench_height_m = s.f("bench_height_m");
        p.bench_width_m = s.f("bench_width_m");
        p.face_angle_deg = s.f("face_angle_deg");
        p.benches = s.i("benches").clamp(1, 64) as u32;
        p.ramp_width_m = s.f("ramp_width_m");
        p.ramp_grade_pct = s.f("ramp_grade_pct");
        p.ramps = s.i("ramps").clamp(0, 8) as u32;
        p.slumps = s.i("slumps").clamp(0, 32) as u32;
        p.slump_repose_deg = s.f("slump_repose_deg");
        p.portals_per_bench = s.i("portals_per_bench").clamp(0, 64) as u32;
        p.clockwise = match s.text("winding") {
            "clockwise" => Some(true),
            "counter_clockwise" => Some(false),
            _ => None,
        };
        p.seed = seed_of(ctx, s).wrapping_add(k as u32);
        let res = carve_open_pit(&grid, &heights, &p).map_err(|e| op_error(&e))?;
        for w in &res.warnings {
            ctx.warn("pit_warning", w.clone());
        }
        ctx.count("pit_ramps", res.ramps.len() as u64);
        for q in &res.portals {
            portals.push(Point {
                position: [q.position[0] as f32, q.elevation_m as f32, q.position[1] as f32],
                rotation: yaw_toward(q.tunnel_direction),
                ..Point::default()
            });
        }
        heights = res.heights;
    }
    Ok(vec![
        commit(ctx, &item, &g, &frame, heights),
        Bundle::one(DataItem::new(Payload::Points(portals))),
    ])
}

fn eval_slope_mask(
    _ctx: &mut NodeCtx<'_>,
    inputs: &[Bundle],
    s: &Settings,
) -> Result<Vec<Bundle>, NodeError> {
    let _span = tracing::info_span!(target: "regia_procgen", "procgen.terrain_slope_mask").entered();
    let (_, g, frame) = ground_of(inputs, 0, "terrain.slope_mask")?;
    let (lo, hi) = (s.f("min_deg"), s.f("max_deg"));
    if hi < lo {
        return Err(NodeError::new(
            "op_bad_param",
            "terrain.slope_mask: max_deg is below min_deg",
        ));
    }
    let slope = slope_map(&op_grid(&frame), &g.heights, true).map_err(|e| op_error(&e))?;
    let invert = s.b("invert");
    let values: Vec<f32> = slope
        .iter()
        .map(|d| {
            let d = f64::from(*d);
            let m = if d <= lo {
                1.0
            } else if d >= hi {
                0.0
            } else {
                (hi - d) / (hi - lo)
            };
            (if invert { 1.0 - m } else { m }) as f32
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
    let mask = MaskData::new(rect, frame.cols, frame.rows, values, true)
        .map_err(|e| NodeError::new("op_bad_grid", e))?;
    Ok(vec![Bundle::one(DataItem::new(Payload::Mask(Arc::new(mask))))])
}
