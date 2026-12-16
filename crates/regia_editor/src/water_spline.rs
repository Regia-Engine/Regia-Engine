// SPDX-License-Identifier: MPL-2.0
//! Spline water bodies (WLD-13, ADR-14915): rivers, lakes and ocean edges drawn with a spline.
//!
//! A water spline is an entity with a [`Spline`] whose points carry the water attributes below
//! ([`ATTR_KIND`] names the kind). The [`WaterBody`] on the same entity is derived from it: the
//! curve is walked in world space at a fixed arc-length step and turned into a ribbon (river) or
//! a level outline (lake, ocean edge). The body is rebuilt whenever the spline or the entity's
//! transform changes and written only when it differs, so a saved scene reloads without a rebuild.
//! Both live in already saved components, so no scene format changes.
//!
//! Carving: a body can lower (or set, or raise) the terrain under it. A carve owns only the
//! samples it changed and keeps their earlier values; removing the body or turning carving off
//! puts back every sample still holding the carved value bit for bit, while a sample sculpted
//! since then keeps the sculpt. Carves are applied once the shape holds still (after a handle is
//! released, an edit is committed or an undo lands), never during a drag. The project's
//! `[procgen] terrain_edits` key refuses carving when it is off; the water is still built.
//!
//! Agent surface: `editor.water_spline` (`book/agents/water-splines.md`).

use std::collections::{BTreeMap, BTreeSet};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Affine3A, Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_scene::spline::{Spline, SplineAttrDecl, SplineCurve, SplineValue};
use regia_terrain::water_body::{
    MAX_FLOW_SPEED, MAX_OUTLINE_POINTS, RibbonPoint, WaterBody, WaterBodyError, WaterLook, WaterShape,
};
use regia_terrain::{DirtyRect, Terrain, TerrainEdits, TerrainMap};
use serde_json::{Value, json};

use crate::command::{CommandGroup, DespawnEntities, EditorCommand, resolve_entity};
use crate::handles::{DragPhase, Handle, SnapSet};
use crate::hierarchy_ops::world_affine;
use crate::selection::Selection;
use crate::viewport_agent::Handler;
use crate::views::ViewCamera;

/// Spline-wide attribute (`Name`): the water kind, [`WaterKind::name`].
pub const ATTR_KIND: &str = "water_kind";
/// Per-point attribute (`F32`): water width bank to bank, meters.
pub const ATTR_WIDTH: &str = "water_width";
/// Per-point attribute (`F32`): water depth on the centerline, meters.
pub const ATTR_DEPTH: &str = "water_depth";
/// Per-point attribute (`F32`): surface speed along the point order, meters per second.
pub const ATTR_SPEED: &str = "water_speed";
/// Spline-wide attribute (`Name`): the carve blend, [`CarveBlend::name`].
pub const ATTR_BLEND: &str = "water_carve_blend";
/// Spline-wide attribute (`F32`): width of the band beyond the water's edge where the carve
/// fades back into the terrain (also a lake's shelf width), meters.
pub const ATTR_FALLOFF: &str = "water_carve_falloff";
/// Spline-wide attribute (`F32`): how far below the surface the carved ground sits at the
/// water's edge, meters.
pub const ATTR_EDGE: &str = "water_carve_edge";

/// Allowed width range, meters.
pub const WIDTH_RANGE: (f32, f32) = (0.1, 500.0);
/// Allowed depth range, meters.
pub const DEPTH_RANGE: (f32, f32) = (0.0, 200.0);
/// Allowed speed range, meters per second: the water body's own flow limit. Flow runs along the
/// point order; [`reverse`] turns it around.
pub const SPEED_RANGE: (f32, f32) = (0.0, MAX_FLOW_SPEED);
/// Allowed carve falloff range, meters.
pub const FALLOFF_RANGE: (f32, f32) = (0.0, 100.0);
/// Allowed carve edge range, meters.
pub const EDGE_RANGE: (f32, f32) = (0.0, 10.0);
/// Longest step between two shape samples along the curve, meters.
pub const MAX_SEGMENT_M: f32 = 0.5;
/// Shortest step between two shape samples along the curve, meters.
pub const MIN_SEGMENT_M: f32 = 0.05;
/// Most samples of one derived ribbon or outline; a longer curve takes a longer step.
pub const MAX_SHAPE_POINTS: usize = 4096;
/// Most samples along either side of one carve rectangle.
pub const MAX_CARVE_SIDE: u32 = 1024;
/// How far an ocean edge's water reaches past its ends and out to sea, meters.
pub const OCEAN_REACH_M: f32 = 2000.0;
/// A river sample rising more than this above the one upstream of it is reported as uphill.
const UPHILL_TOLERANCE_M: f32 = 1.0e-3;
/// Flow arrow length per meter per second of speed, meters.
const FLOW_ARROW_SCALE: f32 = 2.0;
/// Shortest drawn flow arrow, meters.
const MIN_FLOW_ARROW_M: f32 = 0.5;

/// What a water spline makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WaterKind {
    /// An open spline making a ribbon that flows from the first point to the last.
    River,
    /// A closed spline making a level lake at the first point's height.
    Lake,
    /// An open spline making a sea shore: water to the right of the point order (looking along
    /// it, up = +Y), none to the left.
    OceanEdge,
}

impl WaterKind {
    /// Every kind, in Create menu order.
    pub const ALL: [Self; 3] = [Self::River, Self::Lake, Self::OceanEdge];

    /// Stable wire name: `river`, `lake`, `ocean_edge`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::River => "river",
            Self::Lake => "lake",
            Self::OceanEdge => "ocean_edge",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == text)
    }

    /// The Create menu sentence: the first paragraph of this variant's docs.
    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            Self::River => "An open spline making a ribbon that flows from the first point to the last.",
            Self::Lake => "A closed spline making a level lake at the first point's height.",
            Self::OceanEdge => {
                "An open spline making a sea shore: water to the right of the point order (looking along it, up = +Y), none to the left."
            }
        }
    }
}

/// How a carve combines its target heights with the terrain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CarveBlend {
    /// No carving.
    Off,
    /// Lowers samples toward the target and never raises one.
    Lower,
    /// Moves samples to the target, up or down.
    Set,
    /// Raises samples toward the target and never lowers one.
    Raise,
}

impl CarveBlend {
    /// Every blend.
    pub const ALL: [Self; 4] = [Self::Off, Self::Lower, Self::Set, Self::Raise];

    /// Stable wire name: `off`, `lower`, `set`, `raise`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Lower => "lower",
            Self::Set => "set",
            Self::Raise => "raise",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == text)
    }

    /// The blended height of one sample: `live` moved toward `target` by weight `w` (0..=1).
    #[must_use]
    pub fn apply(self, live: f32, target: f32, w: f32) -> f32 {
        match self {
            Self::Off => live,
            Self::Lower => live - w * (live - target).max(0.0),
            Self::Set => live + w * (target - live),
            Self::Raise => live + w * (target - live).max(0.0),
        }
    }
}

/// The spline-wide settings of a water spline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WaterSettings {
    /// What the spline makes.
    pub kind: WaterKind,
    /// How the carve combines with the terrain.
    pub blend: CarveBlend,
    /// Carve falloff, meters.
    pub falloff: f32,
    /// Carve edge depth below the surface, meters.
    pub edge: f32,
}

/// Why a water spline builds no water. Each has a stable agent code ([`Self::code`]).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum WaterSplineError {
    /// Too few control points for the kind (`water_spline_too_few_points`).
    #[error("a {kind} needs at least {need} points, got {got}")]
    TooFewPoints {
        /// The kind's wire name.
        kind: &'static str,
        /// Points given.
        got: usize,
        /// Fewest allowed.
        need: usize,
    },
    /// A lake or ocean outline crosses itself (`water_spline_self_intersects`).
    #[error("the water outline crosses itself")]
    SelfIntersects,
    /// The curve has no length or encloses no area (`water_spline_degenerate`).
    #[error("degenerate water shape: {0}")]
    Degenerate(String),
    /// The derived body fails validation for another reason (`water_spline_invalid`).
    #[error("invalid water shape: {0}")]
    Invalid(String),
}

impl WaterSplineError {
    /// The agent `data.code` value.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::TooFewPoints { .. } => "water_spline_too_few_points",
            Self::SelfIntersects => "water_spline_self_intersects",
            Self::Degenerate(_) => "water_spline_degenerate",
            Self::Invalid(_) => "water_spline_invalid",
        }
    }

    fn from_body(error: &WaterBodyError) -> Self {
        match error {
            WaterBodyError::OutlineSelfIntersects => Self::SelfIntersects,
            WaterBodyError::OutlineDegenerate(_) | WaterBodyError::DuplicatePoint(..) => {
                Self::Degenerate(error.to_string())
            }
            _ => Self::Invalid(error.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Attributes
// ---------------------------------------------------------------------------------------------

/// Clamps `value` into `range`, returning a hint naming the limit when it moved (or when it was
/// not a number, which becomes the low end).
#[must_use]
pub fn clamp_value(name: &str, value: f32, range: (f32, f32)) -> (f32, Option<String>) {
    if !value.is_finite() {
        return (
            range.0,
            Some(format!("{name} was not a number; set to {}", range.0)),
        );
    }
    let clamped = value.clamp(range.0, range.1);
    if clamped == value {
        (value, None)
    } else {
        (
            clamped,
            Some(format!(
                "{name} {value} is outside {}..={}; clamped to {clamped}",
                range.0, range.1
            )),
        )
    }
}

fn name_of(spline: &Spline, attr: &str) -> Option<String> {
    let i = spline.attr_index(attr)?;
    match spline.points.first()?.values.get(i)? {
        SplineValue::Name(n) => Some(n.clone()),
        _ => None,
    }
}

/// The `F32` attribute `attr` of point `index`.
#[must_use]
pub fn point_value(spline: &Spline, index: usize, attr: &str) -> Option<f32> {
    let i = spline.attr_index(attr)?;
    match spline.points.get(index)?.values.get(i)? {
        SplineValue::F32(v) => Some(*v),
        _ => None,
    }
}

/// The kind of a water spline; `None` for any other spline.
#[must_use]
pub fn water_kind(spline: &Spline) -> Option<WaterKind> {
    name_of(spline, ATTR_KIND).and_then(|n| WaterKind::parse(&n))
}

/// The spline-wide settings of a water spline, read from its first point; `None` for any other
/// spline. Missing or out-of-range numbers fall back to the defaults or are clamped.
#[must_use]
pub fn settings(spline: &Spline) -> Option<WaterSettings> {
    let kind = water_kind(spline)?;
    let blend = name_of(spline, ATTR_BLEND)
        .and_then(|n| CarveBlend::parse(&n))
        .unwrap_or(default_blend(kind));
    let falloff = point_value(spline, 0, ATTR_FALLOFF).unwrap_or(DEFAULT_FALLOFF_M);
    let edge = point_value(spline, 0, ATTR_EDGE).unwrap_or(DEFAULT_EDGE_M);
    Some(WaterSettings {
        kind,
        blend,
        falloff: clamp_value("falloff", falloff, FALLOFF_RANGE).0,
        edge: clamp_value("edge", edge, EDGE_RANGE).0,
    })
}

/// Default carve falloff, meters.
pub const DEFAULT_FALLOFF_M: f32 = 3.0;
/// Default carve edge depth, meters.
pub const DEFAULT_EDGE_M: f32 = 0.1;

/// The carve blend a new spline of `kind` starts with: lower for rivers and lakes, off for an
/// ocean edge (which never carves).
#[must_use]
pub fn default_blend(kind: WaterKind) -> CarveBlend {
    match kind {
        WaterKind::River | WaterKind::Lake => CarveBlend::Lower,
        WaterKind::OceanEdge => CarveBlend::Off,
    }
}

/// `(width, depth, speed)` a new spline of `kind` starts with.
#[must_use]
pub fn default_point_values(kind: WaterKind) -> (f32, f32, f32) {
    match kind {
        WaterKind::River => (4.0, 1.5, 1.0),
        WaterKind::Lake => (4.0, 2.0, 0.0),
        WaterKind::OceanEdge => (4.0, 5.0, 0.0),
    }
}

/// Declares every water attribute on `spline` (adding missing ones with the defaults of `kind`)
/// and sets its kind on every point.
pub fn declare(spline: &mut Spline, kind: WaterKind) {
    let (width, depth, speed) = default_point_values(kind);
    let wanted: [(&str, SplineValue); 7] = [
        (ATTR_KIND, SplineValue::Name(kind.name().to_owned())),
        (ATTR_WIDTH, SplineValue::F32(width)),
        (ATTR_DEPTH, SplineValue::F32(depth)),
        (ATTR_SPEED, SplineValue::F32(speed)),
        (
            ATTR_BLEND,
            SplineValue::Name(default_blend(kind).name().to_owned()),
        ),
        (ATTR_FALLOFF, SplineValue::F32(DEFAULT_FALLOFF_M)),
        (ATTR_EDGE, SplineValue::F32(DEFAULT_EDGE_M)),
    ];
    for (name, value) in wanted {
        if spline.attr_index(name).is_none() {
            spline.attrs.push(SplineAttrDecl {
                name: name.to_owned(),
                ty: value.ty(),
            });
            for p in &mut spline.points {
                p.values.push(value.clone());
            }
        }
    }
    // Points added by other tools may hold a value list of the wrong length: fill with defaults.
    let attrs = spline.attrs.clone();
    for p in &mut spline.points {
        p.values.truncate(attrs.len());
        while p.values.len() < attrs.len() {
            p.values.push(SplineValue::default_of(attrs[p.values.len()].ty));
        }
    }
    set_name_all(spline, ATTR_KIND, kind.name());
}

fn set_name_all(spline: &mut Spline, attr: &str, name: &str) {
    if let Some(i) = spline.attr_index(attr) {
        for p in &mut spline.points {
            if let Some(v) = p.values.get_mut(i) {
                *v = SplineValue::Name(name.to_owned());
            }
        }
    }
}

fn set_f32(spline: &mut Spline, index: Option<usize>, attr: &str, value: f32) {
    let Some(i) = spline.attr_index(attr) else {
        return;
    };
    for (n, p) in spline.points.iter_mut().enumerate() {
        if index.is_none_or(|k| k == n)
            && let Some(v) = p.values.get_mut(i)
        {
            *v = SplineValue::F32(value);
        }
    }
}

/// A new water spline of `kind` with the Create defaults, in the entity's local space: a river of
/// three points over 20 m, a closed four-point lake of 10 m radius, or a two-point ocean edge
/// along X (water on +Z).
#[must_use]
pub fn new_water_spline(kind: WaterKind) -> Spline {
    let mut spline = match kind {
        WaterKind::River => {
            Spline::through([Vec3::new(-10.0, 0.0, 0.0), Vec3::ZERO, Vec3::new(10.0, 0.0, 0.0)])
        }
        WaterKind::Lake => Spline::through([
            Vec3::new(10.0, 0.0, 0.0),
            Vec3::new(0.0, 0.0, 10.0),
            Vec3::new(-10.0, 0.0, 0.0),
            Vec3::new(0.0, 0.0, -10.0),
        ])
        .closed(),
        WaterKind::OceanEdge => Spline::through([Vec3::new(-10.0, 0.0, 0.0), Vec3::new(10.0, 0.0, 0.0)]),
    };
    declare(&mut spline, kind);
    spline
}

/// The spline with its point order reversed, so a river flows the other way. Tangents swap ends
/// and turn around so the curve keeps its shape.
#[must_use]
pub fn reverse(spline: &Spline) -> Spline {
    let mut out = spline.clone();
    out.points.reverse();
    for p in &mut out.points {
        let (tin, tout) = (p.tangent_in, p.tangent_out);
        p.tangent_in = -tout;
        p.tangent_out = -tin;
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Shape
// ---------------------------------------------------------------------------------------------

/// One world-space sample of a water spline's curve.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShapeSample {
    /// World position on the curve; y is the water surface for a river.
    pub position: Vec3,
    /// Unit world tangent along the point order.
    pub tangent: Vec3,
    /// Clamped width, meters.
    pub width: f32,
    /// Clamped depth, meters.
    pub depth: f32,
    /// Clamped speed, meters per second.
    pub speed: f32,
}

/// The curve walked at an even arc-length step.
#[derive(Debug, Clone, PartialEq)]
pub struct Resampled {
    /// Samples from the first point on; a closed curve does not repeat the first sample.
    pub samples: Vec<ShapeSample>,
    /// The step used, meters.
    pub step_m: f32,
    /// The step had to grow past [`MAX_SEGMENT_M`] to stay within the sample limit.
    pub step_raised: bool,
}

fn f32_at(values: &[SplineValue], index: Option<usize>) -> Option<f32> {
    match values.get(index?)? {
        SplineValue::F32(v) => Some(*v),
        _ => None,
    }
}

/// Walks `curve` at an even step no longer than [`MAX_SEGMENT_M`] (and no shorter than
/// [`MIN_SEGMENT_M`] unless the curve is shorter), using at most `limit` samples; the step grows
/// past [`MAX_SEGMENT_M`] when the limit binds. The same curve always gives the same samples.
#[must_use]
pub fn resample(spline: &Spline, curve: &SplineCurve, limit: usize) -> Resampled {
    let length = curve.length_f64();
    let closed = curve.is_closed();
    let iw = spline.attr_index(ATTR_WIDTH);
    let id = spline.attr_index(ATTR_DEPTH);
    let is = spline.attr_index(ATTR_SPEED);
    if !(length.is_finite() && length > 0.0) {
        return Resampled {
            samples: Vec::new(),
            step_m: 0.0,
            step_raised: false,
        };
    }
    let wanted = (length / f64::from(MAX_SEGMENT_M)).ceil().max(1.0) as usize;
    let fewest_by_min = ((length / f64::from(MIN_SEGMENT_M)).floor() as usize).max(1);
    let mut steps = wanted.min(fewest_by_min);
    let cap = if closed { limit } else { limit.saturating_sub(1) }.max(1);
    let step_raised = steps > cap;
    steps = steps.min(cap);
    let count = if closed { steps } else { steps + 1 };
    let (width, depth, speed) = default_point_values(water_kind(spline).unwrap_or(WaterKind::River));
    let samples = (0..count)
        .map(|i| {
            let d = length * i as f64 / steps as f64;
            let s = curve.at_distance_f64(d);
            ShapeSample {
                position: s.position,
                tangent: s.tangent,
                width: clamp_value("width", f32_at(&s.values, iw).unwrap_or(width), WIDTH_RANGE).0,
                depth: clamp_value("depth", f32_at(&s.values, id).unwrap_or(depth), DEPTH_RANGE).0,
                speed: clamp_value("speed", f32_at(&s.values, is).unwrap_or(speed), SPEED_RANGE).0,
            }
        })
        .collect();
    Resampled {
        samples,
        step_m: (length / steps as f64) as f32,
        step_raised,
    }
}

/// A water spline's derived shape.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltShape {
    /// The settings it was built with.
    pub settings: WaterSettings,
    /// The derived water shape (world space).
    pub shape: WaterShape,
    /// The world-space samples it came from.
    pub resampled: Resampled,
    /// Non-fatal findings: `water_spline_uphill`, `water_spline_step_raised`.
    pub warnings: Vec<String>,
}

/// Builds the world-space water shape of a water spline under `affine`.
///
/// # Errors
///
/// [`WaterSplineError`] when the spline is not a water spline, has too few points, or its shape
/// fails the water body's validation (a crossing outline, no length, no area).
pub fn build_shape(spline: &Spline, affine: &Affine3A) -> Result<BuiltShape, WaterSplineError> {
    let Some(settings) = settings(spline) else {
        return Err(WaterSplineError::Invalid(
            "the spline has no water kind".to_owned(),
        ));
    };
    let kind = settings.kind;
    let need = if kind == WaterKind::Lake { 3 } else { 2 };
    if spline.points.len() < need {
        return Err(WaterSplineError::TooFewPoints {
            kind: kind.name(),
            got: spline.points.len(),
            need,
        });
    }
    if let Err(e) = spline.validate() {
        return Err(WaterSplineError::Invalid(e.to_string()));
    }
    let mut source = spline.clone();
    source.closed = kind == WaterKind::Lake;
    let curve = source.world_curve(affine);
    let limit = match kind {
        WaterKind::River => MAX_SHAPE_POINTS,
        WaterKind::Lake => MAX_SHAPE_POINTS.min(MAX_OUTLINE_POINTS),
        WaterKind::OceanEdge => MAX_SHAPE_POINTS.min(MAX_OUTLINE_POINTS) - 4,
    };
    let resampled = resample(&source, &curve, limit);
    if resampled.samples.len() < 2 {
        return Err(WaterSplineError::Degenerate("the curve has no length".to_owned()));
    }
    let mut warnings = Vec::new();
    if resampled.step_raised {
        warnings.push(format!(
            "water_spline_step_raised: the curve is long; samples are {:.3} m apart",
            resampled.step_m
        ));
    }
    let level = affine.transform_point3(spline.points[0].position).y;
    let shape = match kind {
        WaterKind::River => {
            let mut points: Vec<RibbonPoint> = Vec::with_capacity(resampled.samples.len());
            let mut uphill = None;
            for s in &resampled.samples {
                if let Some(last) = points.last() {
                    let dx = s.position.x - last.position[0];
                    let dz = s.position.z - last.position[2];
                    if dx * dx + dz * dz < 1.0e-6 {
                        continue;
                    }
                    if uphill.is_none() && s.position.y > last.position[1] + UPHILL_TOLERANCE_M {
                        uphill = Some(s.position);
                    }
                }
                points.push(RibbonPoint {
                    position: s.position.to_array(),
                    width: s.width,
                    depth: s.depth,
                    speed: Some(s.speed),
                });
            }
            if let Some(at) = uphill {
                warnings.push(format!(
                    "water_spline_uphill: the river climbs near ({:.2}, {:.2}, {:.2}); reverse it or lower the point",
                    at.x, at.y, at.z
                ));
            }
            WaterShape::Ribbon { points }
        }
        WaterKind::Lake => WaterShape::Outline {
            level,
            outline: resampled
                .samples
                .iter()
                .map(|s| [s.position.x, s.position.z])
                .collect(),
            holes: Vec::new(),
            flow: [0.0, 0.0],
        },
        WaterKind::OceanEdge => WaterShape::Outline {
            level,
            outline: ocean_outline(&resampled.samples)?,
            holes: Vec::new(),
            flow: [0.0, 0.0],
        },
    };
    let probe = WaterBody {
        shape: shape.clone(),
        ..WaterBody::default()
    };
    if let Err(e) = probe.validate() {
        return Err(WaterSplineError::from_body(&e));
    }
    Ok(BuiltShape {
        settings,
        shape,
        resampled,
        warnings,
    })
}

/// The outline of an ocean edge: the shore line extended [`OCEAN_REACH_M`] past both ends along
/// its chord, closed by a far side [`OCEAN_REACH_M`] out to the right of the point order.
fn ocean_outline(samples: &[ShapeSample]) -> Result<Vec<[f32; 2]>, WaterSplineError> {
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
        return Err(WaterSplineError::Degenerate("the shore has no length".to_owned()));
    };
    let a = Vec2::new(first.position.x, first.position.z);
    let b = Vec2::new(last.position.x, last.position.z);
    let chord = (b - a).try_normalize().ok_or_else(|| {
        WaterSplineError::Degenerate("the shore's ends meet; an ocean edge needs an open line".to_owned())
    })?;
    // Right of the direction of travel with +Y up.
    let right = Vec2::new(-chord.y, chord.x);
    let start = a - chord * OCEAN_REACH_M;
    let end = b + chord * OCEAN_REACH_M;
    let mut out = Vec::with_capacity(samples.len() + 4);
    out.push(start.to_array());
    let mut prev = start;
    for s in samples {
        let p = Vec2::new(s.position.x, s.position.z);
        if (p - prev).length_squared() > 1.0e-6 {
            out.push(p.to_array());
            prev = p;
        }
    }
    out.push(end.to_array());
    out.push((end + right * OCEAN_REACH_M).to_array());
    out.push((start + right * OCEAN_REACH_M).to_array());
    Ok(out)
}

/// The water body for `built`, keeping the look and extras of `existing` when there is one. A
/// swell or an ocean spectrum only rides a plane, so those are dropped.
#[must_use]
pub fn body_for(built: &BuiltShape, existing: Option<&WaterBody>) -> WaterBody {
    let mut body = existing.cloned().unwrap_or_else(|| WaterBody {
        look: match built.settings.kind {
            WaterKind::River => WaterLook::clear_stream(),
            WaterKind::Lake => WaterLook::lake(),
            WaterKind::OceanEdge => WaterLook::ocean(),
        },
        ..WaterBody::default()
    });
    body.shape = built.shape.clone();
    body.swell = None;
    body.ocean = None;
    body.parked_ocean = None;
    body
}

// ---------------------------------------------------------------------------------------------
// Carving
// ---------------------------------------------------------------------------------------------

/// The heights one carve wants to write.
#[derive(Debug, Clone, PartialEq)]
pub struct CarvePlan {
    /// The sample rectangle.
    pub rect: DirtyRect,
    /// Heights before, row-major over `rect`.
    pub base: Vec<f32>,
    /// Heights after.
    pub written: Vec<f32>,
    /// Which samples the carve changes.
    pub changed: Vec<bool>,
}

/// Why a carve was not applied. Each has a stable agent code ([`Self::code`]).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CarveError {
    /// The project's terrain-edit policy is off (`water_carve_not_allowed`).
    #[error("the project does not allow terrain edits ([procgen] terrain_edits = false)")]
    NotAllowed,
    /// The carve would cover more than [`MAX_CARVE_SIDE`] samples on a side (`water_carve_too_large`).
    #[error("the carve covers {cols} x {rows} samples, more than {MAX_CARVE_SIDE} on a side")]
    TooLarge {
        /// Columns.
        cols: u32,
        /// Rows.
        rows: u32,
    },
    /// Another water body owns some of the samples and this carve is not lower-only
    /// (`water_carve_overlap`).
    #[error("the carve overlaps entity {other}'s carve; only a lower-only carve may share samples")]
    Overlap {
        /// The other body's entity bits.
        other: u64,
    },
    /// No terrain lies under the body (`water_carve_no_terrain`).
    #[error("no terrain lies under the water body")]
    NoTerrain,
    /// The terrain refused the patch (`water_carve_failed`).
    #[error("the terrain refused the carve: {0}")]
    Failed(String),
}

impl CarveError {
    /// The agent `data.code` value.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotAllowed => "water_carve_not_allowed",
            Self::TooLarge { .. } => "water_carve_too_large",
            Self::Overlap { .. } => "water_carve_overlap",
            Self::NoTerrain => "water_carve_no_terrain",
            Self::Failed(_) => "water_carve_failed",
        }
    }
}

fn smoothstep(x: f32) -> f32 {
    let t = x.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The sample rectangle covering world XZ box `[min, max]`, clipped to the map.
fn grid_rect(map: &TerrainMap, min: Vec2, max: Vec2) -> Option<DirtyRect> {
    let a = map.world_to_grid(min.x, min.y);
    let b = map.world_to_grid(max.x, max.y);
    let span = |lo: f32, hi: f32, n: u32| -> Option<(u32, u32)> {
        let (lo, hi) = (lo.min(hi), lo.max(hi));
        if !(lo.is_finite() && hi.is_finite()) || n == 0 || hi < 0.0 || lo > (n - 1) as f32 {
            return None;
        }
        let start = lo.floor().max(0.0) as u32;
        let end = (hi.ceil().max(0.0) as u32).min(n - 1) + 1;
        Some((start, end))
    };
    let (col_start, col_end) = span(a[0], b[0], map.width())?;
    let (row_start, row_end) = span(a[1], b[1], map.height())?;
    Some(DirtyRect {
        col_start,
        col_end,
        row_start,
        row_end,
    })
}

fn clip(inner: DirtyRect, outer: DirtyRect) -> Option<DirtyRect> {
    let r = DirtyRect {
        col_start: inner.col_start.max(outer.col_start),
        col_end: inner.col_end.min(outer.col_end),
        row_start: inner.row_start.max(outer.row_start),
        row_end: inner.row_end.min(outer.row_end),
    };
    (!r.is_empty()).then_some(r)
}

/// Target height and weight per sample of the plan rectangle: `(target, weight)`, weight 0 where
/// the carve does not reach.
struct Field {
    rect: DirtyRect,
    target: Vec<f32>,
    weight: Vec<f32>,
}

impl Field {
    fn new(rect: DirtyRect) -> Self {
        let n = rect_len(rect);
        Self {
            rect,
            target: vec![0.0; n],
            weight: vec![0.0; n],
        }
    }

    fn index(&self, col: u32, row: u32) -> usize {
        let w = (self.rect.col_end - self.rect.col_start) as usize;
        (row - self.rect.row_start) as usize * w + (col - self.rect.col_start) as usize
    }
}

fn rect_len(rect: DirtyRect) -> usize {
    (rect.col_end - rect.col_start) as usize * (rect.row_end - rect.row_start) as usize
}

fn plan_rect(map: &TerrainMap, built: &BuiltShape, reach: f32) -> Result<Option<DirtyRect>, CarveError> {
    let mut min = Vec2::splat(f32::INFINITY);
    let mut max = Vec2::splat(f32::NEG_INFINITY);
    for s in &built.resampled.samples {
        let p = Vec2::new(s.position.x, s.position.z);
        let r = if built.settings.kind == WaterKind::River {
            0.5 * s.width + reach
        } else {
            reach
        };
        min = min.min(p - Vec2::splat(r));
        max = max.max(p + Vec2::splat(r));
    }
    let Some(rect) = grid_rect(map, min, max) else {
        return Ok(None);
    };
    let (cols, rows) = (rect.col_end - rect.col_start, rect.row_end - rect.row_start);
    if cols > MAX_CARVE_SIDE || rows > MAX_CARVE_SIDE {
        return Err(CarveError::TooLarge { cols, rows });
    }
    Ok(Some(rect))
}

/// The river field: each sample takes the nearest centerline segment; inside the banks a bowl
/// from `surface - edge` at the bank to `surface - depth` on the centerline, beyond them a
/// smoothstep fade over the falloff toward `surface - edge`.
fn river_field(map: &TerrainMap, built: &BuiltShape, rect: DirtyRect) -> Field {
    let mut field = Field::new(rect);
    let falloff = built.settings.falloff;
    let edge = built.settings.edge;
    let n = rect_len(rect);
    let mut best = vec![f32::INFINITY; n];
    let samples = &built.resampled.samples;
    for pair in samples.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let pa = Vec2::new(a.position.x, a.position.z);
        let pb = Vec2::new(b.position.x, b.position.z);
        let reach = 0.5 * a.width.max(b.width) + falloff;
        let Some(seg_rect) = grid_rect(
            map,
            pa.min(pb) - Vec2::splat(reach),
            pa.max(pb) + Vec2::splat(reach),
        )
        .and_then(|r| clip(r, rect)) else {
            continue;
        };
        let d = pb - pa;
        let len2 = d.length_squared();
        for row in seg_rect.row_start..seg_rect.row_end {
            for col in seg_rect.col_start..seg_rect.col_end {
                let [x, z] = map.sample_to_world(col, row);
                let p = Vec2::new(x, z);
                let t = if len2 > 0.0 {
                    ((p - pa).dot(d) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let dist = p.distance(pa + d * t);
                let i = field.index(col, row);
                if dist >= best[i] {
                    continue;
                }
                let half = 0.5 * (a.width + (b.width - a.width) * t);
                if dist > half + falloff {
                    continue;
                }
                best[i] = dist;
                let surface = a.position.y + (b.position.y - a.position.y) * t;
                let depth = a.depth + (b.depth - a.depth) * t;
                if dist <= half {
                    let u = dist / half.max(1.0e-4);
                    field.target[i] = surface - edge - (depth - edge).max(0.0) * (1.0 - u * u);
                    field.weight[i] = 1.0;
                } else {
                    field.target[i] = surface - edge;
                    field.weight[i] = if falloff > 0.0 {
                        1.0 - smoothstep((dist - half) / falloff)
                    } else {
                        0.0
                    };
                }
            }
        }
    }
    field
}

/// The lake field: inside the outline the bed falls from `level - edge` at the shore to
/// `level - depth` over a shelf as wide as the falloff; outside it fades over the falloff.
fn lake_field(map: &TerrainMap, built: &BuiltShape, rect: DirtyRect) -> Field {
    let mut field = Field::new(rect);
    let WaterShape::Outline { level, outline, .. } = &built.shape else {
        return field;
    };
    let falloff = built.settings.falloff;
    let edge = built.settings.edge;
    let depth = built.resampled.samples.first().map_or(0.0, |s| s.depth);
    let n = rect_len(rect);
    let mut dist = vec![f32::INFINITY; n];
    let ring: Vec<Vec2> = outline.iter().map(|p| Vec2::new(p[0], p[1])).collect();
    // Distance to the shore within the falloff band, edge by edge.
    for k in 0..ring.len() {
        let pa = ring[k];
        let pb = ring[(k + 1) % ring.len()];
        let Some(edge_rect) = grid_rect(
            map,
            pa.min(pb) - Vec2::splat(falloff),
            pa.max(pb) + Vec2::splat(falloff),
        )
        .and_then(|r| clip(r, rect)) else {
            continue;
        };
        let d = pb - pa;
        let len2 = d.length_squared();
        for row in edge_rect.row_start..edge_rect.row_end {
            for col in edge_rect.col_start..edge_rect.col_end {
                let [x, z] = map.sample_to_world(col, row);
                let p = Vec2::new(x, z);
                let t = if len2 > 0.0 {
                    ((p - pa).dot(d) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let i = field.index(col, row);
                dist[i] = dist[i].min(p.distance(pa + d * t));
            }
        }
    }
    // Inside test by row: even-odd crossings of the ring.
    for row in rect.row_start..rect.row_end {
        let z = map.sample_to_world(rect.col_start, row)[1];
        let mut crossings: Vec<f32> = Vec::new();
        for k in 0..ring.len() {
            let pa = ring[k];
            let pb = ring[(k + 1) % ring.len()];
            if (pa.y > z) != (pb.y > z) {
                crossings.push(pa.x + (z - pa.y) / (pb.y - pa.y) * (pb.x - pa.x));
            }
        }
        crossings.sort_by(f32::total_cmp);
        for col in rect.col_start..rect.col_end {
            let x = map.sample_to_world(col, row)[0];
            let inside = crossings.iter().filter(|c| **c < x).count() % 2 == 1;
            let i = field.index(col, row);
            let e = dist[i];
            if inside {
                let shelf = if falloff > 0.0 {
                    smoothstep(e / falloff)
                } else {
                    1.0
                };
                field.target[i] = level - edge - (depth - edge).max(0.0) * shelf;
                field.weight[i] = 1.0;
            } else if falloff > 0.0 && e < falloff {
                field.target[i] = level - edge;
                field.weight[i] = 1.0 - smoothstep(e / falloff);
            }
        }
    }
    field
}

/// Plans the carve of `built` on `map` from the current heights. `Ok(None)` when the body does not
/// carve (blend off, an ocean edge, or off the map).
///
/// # Errors
///
/// [`CarveError::TooLarge`] past [`MAX_CARVE_SIDE`] samples on a side.
pub fn plan_carve(map: &TerrainMap, built: &BuiltShape) -> Result<Option<CarvePlan>, CarveError> {
    let blend = built.settings.blend;
    if blend == CarveBlend::Off || built.settings.kind == WaterKind::OceanEdge {
        return Ok(None);
    }
    let Some(rect) = plan_rect(map, built, built.settings.falloff)? else {
        return Ok(None);
    };
    let field = match built.settings.kind {
        WaterKind::River => river_field(map, built, rect),
        WaterKind::Lake => lake_field(map, built, rect),
        WaterKind::OceanEdge => return Ok(None),
    };
    let n = rect_len(rect);
    let mut base = Vec::with_capacity(n);
    let mut written = Vec::with_capacity(n);
    let mut changed = Vec::with_capacity(n);
    for row in rect.row_start..rect.row_end {
        for col in rect.col_start..rect.col_end {
            let i = field.index(col, row);
            let live = map.height_at_sample(i64::from(col), i64::from(row));
            let next = if field.weight[i] > 0.0 {
                blend.apply(live, field.target[i], field.weight[i])
            } else {
                live
            };
            base.push(live);
            written.push(next);
            changed.push(next.to_bits() != live.to_bits());
        }
    }
    Ok(Some(CarvePlan {
        rect,
        base,
        written,
        changed,
    }))
}

// ---------------------------------------------------------------------------------------------
// Session state and sync
// ---------------------------------------------------------------------------------------------

/// What a water spline was last built or carved from.
#[derive(Debug, Clone, PartialEq)]
struct Source {
    spline: Spline,
    affine: Affine3A,
}

/// One applied carve: the samples it owns and what they held before.
#[derive(Debug, Clone, PartialEq)]
pub struct CarveRecord {
    /// The carved terrain (bits).
    pub terrain: u64,
    /// The heights written.
    pub plan: CarvePlan,
    source: Source,
}

/// Where a water spline's carve stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarveState {
    /// No carve (blend off, an ocean edge, or no terrain under the body).
    Off,
    /// The carve is on the terrain and matches the shape.
    Applied,
    /// The shape changed and the carve will follow once it holds still.
    Stale,
    /// A handle drag is in progress; the carve follows on release.
    Previewing,
    /// The carve was refused: the agent code and message.
    Refused(String, String),
}

impl CarveState {
    /// Stable wire name: `off`, `applied`, `stale`, `previewing`, `refused`.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Applied => "applied",
            Self::Stale => "stale",
            Self::Previewing => "previewing",
            Self::Refused(..) => "refused",
        }
    }
}

/// One water spline's build and carve status.
#[derive(Debug, Clone, PartialEq)]
pub struct WaterStatus {
    /// The build error, when the spline makes no water.
    pub error: Option<WaterSplineError>,
    /// Non-fatal findings.
    pub warnings: Vec<String>,
    /// The carve state.
    pub carve: CarveState,
    /// Shape sample step, meters.
    pub step_m: f32,
}

/// Session state of every water spline: what each was built from, its applied carve and status.
/// Carves are session state; the derived [`WaterBody`] is the saved result.
#[derive(Resource, Default)]
pub struct WaterSplines {
    seen: BTreeMap<u64, (Source, u32)>,
    carves: BTreeMap<u64, CarveRecord>,
    status: BTreeMap<u64, WaterStatus>,
}

impl WaterSplines {
    /// The status of the water spline `bits`.
    #[must_use]
    pub fn status(&self, bits: u64) -> Option<&WaterStatus> {
        self.status.get(&bits)
    }

    /// The applied carve of the water spline `bits`.
    #[must_use]
    pub fn carve(&self, bits: u64) -> Option<&CarveRecord> {
        self.carves.get(&bits)
    }
}

/// Puts back every sample of `record` that still holds the carved value; returns how many.
fn restore_carve(world: &mut World, record: &CarveRecord) -> usize {
    let Some(terrain) = resolve_entity(world, record.terrain) else {
        return 0;
    };
    let Some(map) = world.get::<Terrain>(terrain).map(|t| &t.map) else {
        return 0;
    };
    let plan = &record.plan;
    let mut values = Vec::with_capacity(plan.base.len());
    let mut restored = 0;
    let mut i = 0;
    for row in plan.rect.row_start..plan.rect.row_end {
        for col in plan.rect.col_start..plan.rect.col_end {
            let live = map.height_at_sample(i64::from(col), i64::from(row));
            if plan.changed[i] && live.to_bits() == plan.written[i].to_bits() {
                values.push(plan.base[i]);
                restored += 1;
            } else {
                values.push(live);
            }
            i += 1;
        }
    }
    if restored > 0 {
        let _ = write_heights(world, terrain, plan.rect, &values);
    }
    restored
}

fn write_heights(
    world: &mut World,
    terrain: Entity,
    rect: DirtyRect,
    values: &[f32],
) -> Result<(), CarveError> {
    if !world.entity(terrain).contains::<TerrainEdits>() {
        world.entity_mut(terrain).insert(TerrainEdits::default());
    }
    let mut query = world.query::<(&mut Terrain, &mut TerrainEdits)>();
    let (mut map, mut edits) = query.get_mut(world, terrain).map_err(|_| CarveError::NoTerrain)?;
    regia_terrain::apply_height_patch(&mut map, &mut edits, rect, values)
        .map(|_| ())
        .map_err(|e| CarveError::Failed(e.to_string()))
}

/// The terrain under `built`: the lowest-numbered terrain entity whose map holds the first shape
/// sample.
fn terrain_under(world: &mut World, built: &BuiltShape) -> Option<Entity> {
    let p = built.resampled.samples.first()?.position;
    let mut query = world.query::<(Entity, &Terrain)>();
    let mut found: Vec<Entity> = query
        .iter(world)
        .filter(|(_, t)| {
            let [c, r] = t.map.world_to_grid(p.x, p.z);
            c >= 0.0 && r >= 0.0 && c <= (t.map.width() - 1) as f32 && r <= (t.map.height() - 1) as f32
        })
        .map(|(e, _)| e)
        .collect();
    found.sort_by_key(|e| e.to_bits());
    found.first().copied()
}

/// Whether the project's terrain-edit policy allows carving: refused only when the procedural
/// settings are present with `terrain_edits` off.
#[must_use]
pub fn terrain_edits_allowed(world: &World) -> bool {
    world
        .get_resource::<regia_procgen::world::ProcGenSettings>()
        .is_none_or(|s| s.terrain_edits)
}

fn apply_carve(
    world: &mut World,
    bits: u64,
    built: &BuiltShape,
    source: &Source,
) -> Result<Option<CarveRecord>, CarveError> {
    if built.settings.blend == CarveBlend::Off || built.settings.kind == WaterKind::OceanEdge {
        return Ok(None);
    }
    if !terrain_edits_allowed(world) {
        return Err(CarveError::NotAllowed);
    }
    let Some(terrain) = terrain_under(world, built) else {
        return Err(CarveError::NoTerrain);
    };
    let Some(map) = world.get::<Terrain>(terrain).map(|t| &t.map) else {
        return Err(CarveError::NoTerrain);
    };
    let Some(plan) = plan_carve(map, built)? else {
        return Ok(None);
    };
    if built.settings.blend != CarveBlend::Lower
        && let Some(other) = world.get_resource::<WaterSplines>().and_then(|state| {
            state
                .carves
                .iter()
                .filter(|(b, r)| **b != bits && r.terrain == terrain.to_bits())
                .find(|(_, r)| overlaps(&plan, &r.plan))
                .map(|(b, _)| *b)
        })
    {
        return Err(CarveError::Overlap { other });
    }
    if plan.changed.iter().any(|c| *c) {
        write_heights(world, terrain, plan.rect, &plan.written)?;
    }
    Ok(Some(CarveRecord {
        terrain: terrain.to_bits(),
        plan,
        source: source.clone(),
    }))
}

fn overlaps(a: &CarvePlan, b: &CarvePlan) -> bool {
    let Some(r) = clip(a.rect, b.rect) else {
        return false;
    };
    let wa = (a.rect.col_end - a.rect.col_start) as usize;
    let wb = (b.rect.col_end - b.rect.col_start) as usize;
    for row in r.row_start..r.row_end {
        for col in r.col_start..r.col_end {
            let ia = (row - a.rect.row_start) as usize * wa + (col - a.rect.col_start) as usize;
            let ib = (row - b.rect.row_start) as usize * wb + (col - b.rect.col_start) as usize;
            if a.changed[ia] && b.changed[ib] {
                return true;
            }
        }
    }
    false
}

/// Brings the water body and carve of every water spline up to date with its spline and
/// transform, and puts back the carves of bodies that are gone. With `force` a changed shape
/// re-carves at once; without it the carve waits until the shape held still for one call.
fn sync(world: &mut World, force: bool) {
    let mut query = world.query::<(Entity, &Spline)>();
    let mut live: Vec<(Entity, Spline)> = query
        .iter(world)
        .filter(|(_, s)| water_kind(s).is_some())
        .map(|(e, s)| (e, s.clone()))
        .collect();
    live.sort_by_key(|(e, _)| e.to_bits());
    let live_bits: BTreeSet<u64> = live.iter().map(|(e, _)| e.to_bits()).collect();
    let mut state = world.remove_resource::<WaterSplines>().unwrap_or_default();
    // Bodies that are gone (or no longer water splines) give their samples back.
    let gone: Vec<u64> = state
        .seen
        .keys()
        .chain(state.carves.keys())
        .filter(|b| !live_bits.contains(b))
        .copied()
        .collect::<BTreeSet<u64>>()
        .into_iter()
        .collect();
    for bits in gone {
        state.seen.remove(&bits);
        state.status.remove(&bits);
        if let Some(record) = state.carves.remove(&bits) {
            restore_carve(world, &record);
        }
    }
    let dragging = world
        .get_resource::<WaterSplineDrag>()
        .and_then(|d| d.active.as_ref().map(|a| a.entity));
    world.insert_resource(state);
    for (entity, spline) in live {
        sync_one(world, entity, spline, force, dragging == Some(entity));
    }
}

fn sync_one(world: &mut World, entity: Entity, spline: Spline, force: bool, dragging: bool) {
    let bits = entity.to_bits();
    let source = Source {
        affine: world_affine(world, entity),
        spline,
    };
    let built = build_shape(&source.spline, &source.affine);
    let mut state = world.remove_resource::<WaterSplines>().unwrap_or_default();
    let changed = state.seen.get(&bits).is_none_or(|(s, _)| *s != source);
    if changed {
        state.seen.insert(bits, (source.clone(), 0));
        // The derived body: written only when it differs, so a loaded scene stays as saved.
        match &built {
            Ok(b) => {
                let next = body_for(b, world.get::<WaterBody>(entity));
                if world.get::<WaterBody>(entity) != Some(&next) {
                    world.entity_mut(entity).insert(next);
                }
            }
            Err(_) => {
                if world.get::<WaterBody>(entity).is_some() {
                    world.entity_mut(entity).remove::<WaterBody>();
                }
            }
        }
    } else if let Some((_, frames)) = state.seen.get_mut(&bits) {
        *frames = frames.saturating_add(1);
    }
    let stable = force || state.seen.get(&bits).is_some_and(|(_, f)| *f >= 1);
    let current = state.carves.get(&bits).cloned();
    let up_to_date = current.as_ref().is_some_and(|r| r.source == source)
        || (current.is_none()
            && state
                .status
                .get(&bits)
                .is_some_and(|s| !changed && !matches!(s.carve, CarveState::Stale | CarveState::Previewing)));
    let mut carve_state = state
        .status
        .get(&bits)
        .map_or(CarveState::Off, |s| s.carve.clone());
    world.insert_resource(state);
    if dragging {
        carve_state = CarveState::Previewing;
    } else if up_to_date && !changed {
        // Nothing to do; keep the state.
    } else if !stable {
        carve_state = CarveState::Stale;
    } else {
        if let Some(record) = &current {
            restore_carve(world, record);
            world.resource_mut::<WaterSplines>().carves.remove(&bits);
        }
        carve_state = match &built {
            Err(_) => CarveState::Off,
            Ok(b) => match apply_carve(world, bits, b, &source) {
                Ok(Some(record)) => {
                    world.resource_mut::<WaterSplines>().carves.insert(bits, record);
                    CarveState::Applied
                }
                Ok(None) => CarveState::Off,
                Err(e) => {
                    if !matches!(e, CarveError::NoTerrain) {
                        tracing::warn!(target: "regia_editor", "water spline {bits}: {}: {e}", e.code());
                    }
                    if matches!(e, CarveError::NoTerrain) {
                        CarveState::Off
                    } else {
                        CarveState::Refused(e.code().to_owned(), e.to_string())
                    }
                }
            },
        };
    }
    let status = WaterStatus {
        error: built.as_ref().err().cloned(),
        warnings: built.as_ref().map(|b| b.warnings.clone()).unwrap_or_default(),
        carve: carve_state,
        step_m: built.as_ref().map_or(0.0, |b| b.resampled.step_m),
    };
    world.resource_mut::<WaterSplines>().status.insert(bits, status);
}

/// Per-frame upkeep: rebuilds changed water bodies, re-carves shapes that held still for a frame,
/// and puts back the carves of removed bodies.
pub fn frame_effects(world: &mut World) {
    let _span = tracing::info_span!(target: "regia_editor", "water_spline.frame_effects").entered();
    sync(world, false);
}

/// Brings every water spline up to date at once, carving changed shapes without waiting a frame
/// (agent edits, undo and tests).
pub fn refresh(world: &mut World) {
    let _span = tracing::info_span!(target: "regia_editor", "water_spline.refresh").entered();
    sync(world, true);
}

// ---------------------------------------------------------------------------------------------
// Undo
// ---------------------------------------------------------------------------------------------

/// One water spline edit: the spline before and after. The derived water body and the carve
/// follow the spline, so undo restores all three in one step.
pub struct WaterSplineEdit {
    /// Target entity (bits).
    pub entity: u64,
    before: Spline,
    after: Spline,
    label: String,
}

impl WaterSplineEdit {
    fn write(world: &mut World, bits: u64, spline: &Spline) {
        let Some(entity) = resolve_entity(world, bits) else {
            tracing::warn!(target: "regia_editor", "water spline edit: entity {bits} is gone");
            return;
        };
        world.entity_mut(entity).insert(spline.clone());
        refresh(world);
    }
}

impl EditorCommand for WaterSplineEdit {
    fn apply(&mut self, world: &mut World) {
        Self::write(world, self.entity, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        Self::write(world, self.entity, &self.before);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.clone()
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (vec![self.entity], Vec::new())
    }
}

/// Writes `after` to `entity` as one undo step (when it differs) and re-syncs. Returns whether
/// anything changed.
fn commit(world: &mut World, entity: Entity, before: Spline, after: Spline, label: &str) -> bool {
    if before == after {
        refresh(world);
        return false;
    }
    world.entity_mut(entity).insert(after.clone());
    refresh(world);
    crate::undo_agent::push_discrete(
        world,
        Box::new(WaterSplineEdit {
            entity: entity.to_bits(),
            before,
            after,
            label: label.to_owned(),
        }),
    );
    true
}

// ---------------------------------------------------------------------------------------------
// Handles
// ---------------------------------------------------------------------------------------------

/// A water spline handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandleKind {
    /// The left bank of a river point (looking downstream).
    WidthLeft,
    /// The right bank of a river point.
    WidthRight,
    /// The bed under a point.
    Depth,
    /// The tip of a river point's flow arrow.
    Flow,
}

impl HandleKind {
    /// Every handle kind.
    pub const ALL: [Self; 4] = [Self::WidthLeft, Self::WidthRight, Self::Depth, Self::Flow];

    /// Stable wire name: `width_left`, `width_right`, `depth`, `flow`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::WidthLeft => "width_left",
            Self::WidthRight => "width_right",
            Self::Depth => "depth",
            Self::Flow => "flow",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == text)
    }
}

/// The world frame of control point `index`: position, unit tangent and unit right (horizontal).
fn point_frame(spline: &Spline, affine: &Affine3A, index: usize) -> Option<(Vec3, Vec3, Vec3)> {
    let point = spline.points.get(index)?;
    let position = affine.transform_point3(point.position);
    let mut source = spline.clone();
    source.closed = water_kind(spline) == Some(WaterKind::Lake);
    let curve = source.world_curve(affine);
    let at = curve
        .segment_starts()
        .get(index)
        .copied()
        .unwrap_or_else(|| curve.length());
    let tangent = curve.at_distance(at).tangent;
    let flat = Vec3::new(tangent.x, 0.0, tangent.z)
        .try_normalize()
        .unwrap_or(Vec3::X);
    let right = Vec3::new(-flat.z, 0.0, flat.x);
    Some((position, flat, right))
}

/// The world position of `kind`'s handle on point `index`.
#[must_use]
pub fn handle_position(spline: &Spline, affine: &Affine3A, index: usize, kind: HandleKind) -> Option<Vec3> {
    let (p, t, r) = point_frame(spline, affine, index)?;
    let width = point_value(spline, index, ATTR_WIDTH).unwrap_or(WIDTH_RANGE.0);
    let depth = point_value(spline, index, ATTR_DEPTH).unwrap_or(0.0);
    let speed = point_value(spline, index, ATTR_SPEED).unwrap_or(0.0);
    Some(match kind {
        HandleKind::WidthLeft => p - r * (0.5 * width),
        HandleKind::WidthRight => p + r * (0.5 * width),
        HandleKind::Depth => p - Vec3::Y * depth,
        HandleKind::Flow => p + t * (speed * FLOW_ARROW_SCALE).max(MIN_FLOW_ARROW_M),
    })
}

/// The handles a kind of water spline shows per point.
#[must_use]
pub fn handle_kinds(kind: WaterKind) -> &'static [HandleKind] {
    match kind {
        WaterKind::River => &HandleKind::ALL,
        WaterKind::Lake | WaterKind::OceanEdge => &[HandleKind::Depth],
    }
}

/// The spline after dragging `kind`'s handle on point `index` of `start` to world point `to`.
/// A bank drag moves only that bank (the far bank stays and the point shifts sideways by half the
/// change) unless `symmetric`, which keeps the point and moves both banks. Returns the spline and
/// the clamp hints.
#[must_use]
pub fn dragged(
    start: &Spline,
    affine: &Affine3A,
    index: usize,
    kind: HandleKind,
    to: Vec3,
    symmetric: bool,
) -> (Spline, Vec<String>) {
    let mut out = start.clone();
    let mut hints = Vec::new();
    let Some((p, t, r)) = point_frame(start, affine, index) else {
        return (out, hints);
    };
    if !to.is_finite() {
        return (out, hints);
    }
    let lake_wide = water_kind(start) != Some(WaterKind::River);
    match kind {
        HandleKind::WidthLeft | HandleKind::WidthRight => {
            let side = if kind == HandleKind::WidthRight { r } else { -r };
            let half = 0.5 * point_value(start, index, ATTR_WIDTH).unwrap_or(WIDTH_RANGE.0);
            let reach = (to - p).dot(side);
            let wanted = if symmetric { 2.0 * reach } else { reach + half };
            let (width, hint) = clamp_value("width", wanted, WIDTH_RANGE);
            hints.extend(hint);
            set_f32(&mut out, Some(index), ATTR_WIDTH, width);
            if !symmetric {
                let far = p - side * half;
                let center = far + side * (0.5 * width);
                let local = affine.inverse().transform_point3(center);
                if let Some(point) = out.points.get_mut(index) {
                    point.position = local;
                }
            }
        }
        HandleKind::Depth => {
            let (depth, hint) = clamp_value("depth", p.y - to.y, DEPTH_RANGE);
            hints.extend(hint);
            set_f32(&mut out, (!lake_wide).then_some(index), ATTR_DEPTH, depth);
        }
        HandleKind::Flow => {
            let along = (to - p).dot(t) / FLOW_ARROW_SCALE;
            let (speed, hint) = clamp_value("speed", along, SPEED_RANGE);
            hints.extend(hint);
            if along < 0.0 {
                hints.push("drag the flow arrow forward; use reverse to turn the flow around".to_owned());
            }
            set_f32(&mut out, Some(index), ATTR_SPEED, speed);
        }
    }
    (out, hints)
}

#[derive(Clone)]
struct ActiveDrag {
    entity: Entity,
    kind: HandleKind,
    index: usize,
    start: Spline,
    affine: Affine3A,
}

/// The water spline handle drag in progress.
#[derive(Resource, Default)]
pub struct WaterSplineDrag {
    active: Option<ActiveDrag>,
}

impl WaterSplineDrag {
    /// Whether a handle drag is in progress.
    #[must_use]
    pub fn dragging(&self) -> bool {
        self.active.is_some()
    }
}

/// Starts dragging `kind`'s handle on point `index` of `entity`. A repeated begin for the same
/// handle (egui's second layout pass) keeps the drag in progress. Returns `false` when `entity`
/// is not a water spline or has no such point.
pub fn begin_drag(world: &mut World, entity: Entity, kind: HandleKind, index: usize) -> bool {
    let Some(spline) = world.get::<Spline>(entity).cloned() else {
        return false;
    };
    if water_kind(&spline).is_none() || index >= spline.points.len() {
        return false;
    }
    let affine = world_affine(world, entity);
    let mut state = world.get_resource_or_insert_with(WaterSplineDrag::default);
    if state
        .active
        .as_ref()
        .is_some_and(|a| a.entity == entity && a.kind == kind && a.index == index)
    {
        return true;
    }
    state.active = Some(ActiveDrag {
        entity,
        kind,
        index,
        start: spline,
        affine,
    });
    true
}

/// Moves the active handle to `to`, previewing the water live (the carve waits for release).
/// Returns the clamp hints.
pub fn update_drag(world: &mut World, to: Vec3, symmetric: bool) -> Vec<String> {
    let Some(active) = world
        .get_resource::<WaterSplineDrag>()
        .and_then(|d| d.active.clone())
    else {
        return Vec::new();
    };
    let (next, hints) = dragged(
        &active.start,
        &active.affine,
        active.index,
        active.kind,
        to,
        symmetric,
    );
    if world.get::<Spline>(active.entity) != Some(&next) {
        world.entity_mut(active.entity).insert(next);
        sync(world, false);
    }
    hints
}

/// Ends the active drag: one undo step when the spline changed, and the carve follows. Returns
/// whether anything changed.
pub fn end_drag(world: &mut World) -> bool {
    let Some(active) = world
        .get_resource_mut::<WaterSplineDrag>()
        .and_then(|mut d| d.active.take())
    else {
        return false;
    };
    let Some(after) = world.get::<Spline>(active.entity).cloned() else {
        return false;
    };
    let label = format!("Water {}", active.kind.name().replace('_', " "));
    commit(world, active.entity, active.start, after, &label)
}

/// Whether the viewport shows water handles for `entity`.
#[must_use]
pub fn handles_show(world: &World, entity: Entity) -> bool {
    world
        .get::<Spline>(entity)
        .is_some_and(|s| water_kind(s).is_some())
        && world.get::<regia_scene::prelude::FeedOwned>(entity).is_none()
        && !crate::visibility::is_hidden(world, entity)
}

fn grips(spline: &Spline, affine: &Affine3A) -> Vec<(HandleKind, usize, Handle)> {
    let Some(kind) = water_kind(spline) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for index in 0..spline.points.len() {
        let Some((p, _, _)) = point_frame(spline, affine, index) else {
            continue;
        };
        for handle in handle_kinds(kind) {
            let Some(at) = handle_position(spline, affine, index, *handle) else {
                continue;
            };
            let shape = match handle {
                HandleKind::WidthLeft | HandleKind::WidthRight => Handle::Point { pos: at },
                HandleKind::Depth | HandleKind::Flow => Handle::Arrow {
                    origin: p,
                    dir: at - p,
                },
            };
            out.push((*handle, index, shape));
        }
    }
    out
}

/// Draws the selected water spline's width, depth and flow handles over `rect` and drives their
/// drags. Alt makes a bank drag symmetric. Returns whether the handles own the pointer.
pub fn viewport_input(
    ui: &mut egui::Ui,
    world: &mut World,
    view: &ViewCamera,
    rect: egui::Rect,
    pane: usize,
) -> bool {
    let _span = tracing::info_span!(target: "regia_editor", "water_spline.handles").entered();
    let primary = world.get_resource::<Selection>().and_then(Selection::primary);
    let dragged_entity = world
        .get_resource::<WaterSplineDrag>()
        .and_then(|d| d.active.as_ref().map(|a| a.entity));
    if dragged_entity.is_some_and(|e| Some(e) != primary || !handles_show(world, e)) {
        end_drag(world);
    }
    let Some(entity) = primary else {
        return false;
    };
    if !handles_show(world, entity) {
        return false;
    }
    // During a drag the grips stay on the spline the drag started from. Rebuilding them from the
    // live spline moves the handle, and the drag plane follows it, so a later sample of the same
    // stroke misses the pointer. The grip list is the per-frame allocation; the spline is borrowed.
    let list = {
        let frozen = world
            .get_resource::<WaterSplineDrag>()
            .and_then(|drag| drag.active.as_ref())
            .filter(|active| active.entity == entity)
            .map(|active| grips(&active.start, &active.affine));
        if let Some(list) = frozen {
            list
        } else {
            let Some(spline) = world.get::<Spline>(entity) else {
                return false;
            };
            grips(spline, &world_affine(world, entity))
        }
    };
    let shapes: Vec<Handle> = list.iter().map(|(_, _, h)| *h).collect();
    let id = ui.id().with(("water-spline-handles", entity.to_bits(), pane));
    let Some(event) = crate::handles::handles(ui, view, rect, id, &shapes, &SnapSet::empty()) else {
        return false;
    };
    let Some((kind, index, _)) = list.get(event.handle).copied() else {
        return false;
    };
    let symmetric = ui.input(|i| i.modifiers.alt);
    match event.phase {
        DragPhase::Hover => {}
        DragPhase::Begin => {
            begin_drag(world, entity, kind, index);
        }
        DragPhase::Drag => {
            update_drag(world, event.position, symmetric);
        }
        DragPhase::End => {
            update_drag(world, event.position, symmetric);
            end_drag(world);
        }
    }
    true
}

// ---------------------------------------------------------------------------------------------
// Agent protocol
// ---------------------------------------------------------------------------------------------

fn refused(reason: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, reason, message, hint)
}

fn water_entity(world: &World, params: &Value) -> Result<(Entity, Spline), RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    match world.get::<Spline>(entity) {
        Some(s) if water_kind(s).is_some() => Ok((entity, s.clone())),
        _ => Err(refused(
            "water_spline_missing",
            "the entity is not a water spline",
            "create one with editor.create_entity kind river, lake or ocean_edge",
        )),
    }
}

fn index_param(params: &Value, spline: &Spline, required: bool) -> Result<Option<usize>, RpcError> {
    match params.get("index").and_then(Value::as_u64) {
        Some(i) if (i as usize) < spline.points.len() => Ok(Some(i as usize)),
        Some(i) => Err(refused(
            "water_spline_bad_index",
            format!(
                "point {i} is out of range (the spline has {} points)",
                spline.points.len()
            ),
            "use an index from 0 to points - 1",
        )),
        None if required => Err(RpcError::invalid_params("`index` (point index) is required")),
        None => Ok(None),
    }
}

fn number(params: &Value, name: &str) -> Result<Option<f32>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .map(|n| Some(n as f32))
            .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a number"))),
    }
}

/// The agent view of one water spline.
#[must_use]
pub fn describe(world: &World, entity: Entity) -> Value {
    let Some(spline) = world.get::<Spline>(entity) else {
        return Value::Null;
    };
    let Some(settings) = settings(spline) else {
        return Value::Null;
    };
    let bits = entity.to_bits();
    let affine = world_affine(world, entity);
    let points: Vec<Value> = spline
        .points
        .iter()
        .enumerate()
        .map(|(i, p)| {
            json!({
                "index": i,
                "position": affine.transform_point3(p.position).to_array(),
                "width": point_value(spline, i, ATTR_WIDTH),
                "depth": point_value(spline, i, ATTR_DEPTH),
                "speed": point_value(spline, i, ATTR_SPEED),
            })
        })
        .collect();
    let handles: Vec<Value> = (0..spline.points.len())
        .flat_map(|i| {
            handle_kinds(settings.kind).iter().filter_map(move |k| {
                handle_position(spline, &affine, i, *k)
                    .map(|p| json!({ "name": k.name(), "index": i, "position": p.to_array() }))
            })
        })
        .collect();
    let state = world.get_resource::<WaterSplines>();
    let status = state.and_then(|s| s.status(bits));
    let record = state.and_then(|s| s.carve(bits));
    let body = world.get::<WaterBody>(entity);
    let flow_mid = body.and_then(|b| {
        let built = build_shape(spline, &affine).ok()?;
        let samples = &built.resampled.samples;
        let mid = samples.get(samples.len() / 2)?.position;
        b.probe(mid.x, mid.z).map(|w| w.flow)
    });
    let (refused_code, refused_message) = match status.map(|s| &s.carve) {
        Some(CarveState::Refused(code, message)) => (Some(code.clone()), Some(message.clone())),
        _ => (None, None),
    };
    json!({
        "entity": bits,
        "kind": settings.kind.name(),
        "closed": settings.kind == WaterKind::Lake,
        "points": points,
        "valid": body.is_some() && status.is_none_or(|s| s.error.is_none()),
        "error": status.and_then(|s| s.error.as_ref()).map(|e| json!({ "code": e.code(), "message": e.to_string() })),
        "warnings": status.map(|s| s.warnings.clone()).unwrap_or_default(),
        "step_m": status.map_or(0.0, |s| s.step_m),
        "flow_mid": flow_mid,
        "handles": handles,
        "carve": {
            "state": status.map_or("off", |s| s.carve.name()),
            "blend": settings.blend.name(),
            "falloff": settings.falloff,
            "edge": settings.edge,
            "terrain": record.map(|r| r.terrain),
            "rect": record.map(|r| [r.plan.rect.col_start, r.plan.rect.row_start, r.plan.rect.col_end, r.plan.rect.row_end]),
            "changed": record.map_or(0, |r| r.plan.changed.iter().filter(|c| **c).count()),
            "code": refused_code,
            "message": refused_message,
        },
    })
}

/// `editor.water_spline`.
fn water_spline_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = params
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`op` is required"))?;
    let (entity, before) = water_entity(world, params)?;
    if op != "get" && world.get::<regia_scene::prelude::FeedOwned>(entity).is_some() {
        return Err(refused(
            "water_spline_feed_owned",
            "the DCC feed owns this entity",
            "edit it in the DCC tool",
        ));
    }
    let mut hints: Vec<String> = Vec::new();
    let changed = match op {
        "get" => {
            refresh(world);
            false
        }
        "set_point" => {
            let index = index_param(params, &before, false)?;
            let mut after = before.clone();
            let lake_wide = water_kind(&before) != Some(WaterKind::River);
            for (name, attr, range, wide) in [
                ("width", ATTR_WIDTH, WIDTH_RANGE, false),
                ("depth", ATTR_DEPTH, DEPTH_RANGE, lake_wide),
                ("speed", ATTR_SPEED, SPEED_RANGE, false),
            ] {
                if let Some(v) = number(params, name)? {
                    if name == "speed" && v < 0.0 {
                        hints.push(
                            "speed is never negative; use op reverse to turn the flow around".to_owned(),
                        );
                    }
                    let (v, hint) = clamp_value(name, v, range);
                    hints.extend(hint);
                    set_f32(&mut after, if wide { None } else { index }, attr, v);
                }
            }
            commit(world, entity, before, after, "Water point")
        }
        "move_point" => {
            let index = index_param(params, &before, true)?.unwrap_or(0);
            let to = crate::handles::vec3_param(params, "position")?;
            if !to.is_finite() {
                return Err(RpcError::invalid_params("`position` must be finite"));
            }
            let mut after = before.clone();
            let local = world_affine(world, entity).inverse().transform_point3(to);
            if let Some(p) = after.points.get_mut(index) {
                p.position = local;
            }
            commit(world, entity, before, after, "Water point move")
        }
        "reverse" => {
            let after = reverse(&before);
            commit(world, entity, before, after, "Reverse water flow")
        }
        "carve" => {
            let mut after = before.clone();
            if let Some(name) = params.get("blend").and_then(Value::as_str) {
                let blend = CarveBlend::parse(name).ok_or_else(|| {
                    refused(
                        "water_carve_blend_unknown",
                        format!("unknown carve blend {name:?}"),
                        "use one of: off, lower, set, raise",
                    )
                })?;
                set_name_all(&mut after, ATTR_BLEND, blend.name());
            }
            for (name, attr, range) in [
                ("falloff", ATTR_FALLOFF, FALLOFF_RANGE),
                ("edge", ATTR_EDGE, EDGE_RANGE),
            ] {
                if let Some(v) = number(params, name)? {
                    let (v, hint) = clamp_value(name, v, range);
                    hints.extend(hint);
                    set_f32(&mut after, None, attr, v);
                }
            }
            commit(world, entity, before, after, "Water carve")
        }
        "drag" => {
            let index = index_param(params, &before, true)?.unwrap_or(0);
            let name = params
                .get("handle")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::invalid_params("`handle` is required"))?;
            let kind = HandleKind::parse(name)
                .filter(|k| water_kind(&before).is_some_and(|w| handle_kinds(w).contains(k)))
                .ok_or_else(|| {
                    refused(
                        "water_spline_handle_unknown",
                        format!("no water handle named {name:?} on this kind"),
                        "rivers: width_left, width_right, depth, flow; lakes and ocean edges: depth",
                    )
                })?;
            let to = crate::handles::vec3_param(params, "to")?;
            if !to.is_finite() {
                return Err(RpcError::invalid_params("`to` must be finite"));
            }
            let symmetric = params.get("symmetric").and_then(Value::as_bool).unwrap_or(false);
            let affine = world_affine(world, entity);
            let from = handle_position(&before, &affine, index, kind).unwrap_or(to);
            begin_drag(world, entity, kind, index);
            for step in 1..=4u8 {
                hints = update_drag(world, from.lerp(to, f32::from(step) / 4.0), symmetric);
            }
            end_drag(world)
        }
        "remove" => {
            let mut group = CommandGroup::new("Remove water");
            group.push(Box::new(DespawnEntities {
                entities: vec![entity.to_bits()],
                snapshot: None,
            }));
            let mut group: Box<dyn EditorCommand> = Box::new(group);
            group.apply(world);
            refresh(world);
            crate::undo_agent::push_discrete(world, group);
            return Ok(json!({ "entity": entity.to_bits(), "removed": true, "changed": true }));
        }
        other => {
            return Err(refused(
                "water_spline_op_unknown",
                format!("unknown op {other:?}"),
                "use one of: get, set_point, move_point, reverse, carve, drag, remove",
            ));
        }
    };
    let mut out = describe(world, entity);
    if let Some(map) = out.as_object_mut() {
        map.insert("changed".to_owned(), json!(changed));
        map.insert("hints".to_owned(), json!(hints));
    }
    Ok(out)
}

/// The water spline agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.water_spline",
            tool: "water_spline",
            description: "Reads and edits a water spline (river, lake or ocean edge): per-point width, depth and speed, point moves, flow reversal, terrain carving (off, lower, set, raise) and handle drags; each edit is one undo step and the water body and carve follow. Refusals: water_spline_missing, water_spline_bad_index, water_spline_handle_unknown, water_spline_op_unknown, water_carve_blend_unknown, water_spline_feed_owned.",
            params: &[
                ParamSchema {
                    name: "op",
                    kind: "string",
                    required: true,
                    description: "get, set_point, move_point, reverse, carve, drag or remove.",
                },
                ParamSchema {
                    name: "entity",
                    kind: "number",
                    required: true,
                    description: "The water spline entity.",
                },
                ParamSchema {
                    name: "index",
                    kind: "number",
                    required: false,
                    description: "Point index (set_point: omitted = every point; move_point and drag: required).",
                },
                ParamSchema {
                    name: "width",
                    kind: "number",
                    required: false,
                    description: "set_point: width bank to bank, meters (0.1 to 500, clamped with a hint).",
                },
                ParamSchema {
                    name: "depth",
                    kind: "number",
                    required: false,
                    description: "set_point: depth, meters (0 to 200; a lake's depth is spline-wide).",
                },
                ParamSchema {
                    name: "speed",
                    kind: "number",
                    required: false,
                    description: "set_point: surface speed along the point order, m/s (0 to 6).",
                },
                ParamSchema {
                    name: "position",
                    kind: "array",
                    required: false,
                    description: "move_point: [x, y, z] world position.",
                },
                ParamSchema {
                    name: "blend",
                    kind: "string",
                    required: false,
                    description: "carve: off, lower, set or raise.",
                },
                ParamSchema {
                    name: "falloff",
                    kind: "number",
                    required: false,
                    description: "carve: fade band beyond the water's edge, meters (0 to 100).",
                },
                ParamSchema {
                    name: "edge",
                    kind: "number",
                    required: false,
                    description: "carve: ground depth below the surface at the water's edge, meters (0 to 10).",
                },
                ParamSchema {
                    name: "handle",
                    kind: "string",
                    required: false,
                    description: "drag: width_left, width_right, depth or flow.",
                },
                ParamSchema {
                    name: "to",
                    kind: "array",
                    required: false,
                    description: "drag: [x, y, z] world point the handle ends on.",
                },
                ParamSchema {
                    name: "symmetric",
                    kind: "boolean",
                    required: false,
                    description: "drag: move both banks about the point (default false keeps the far bank).",
                },
            ],
            result: "{ entity, kind, closed, points: [{ index, position, width, depth, speed }], valid, error?: { code, message }, warnings, step_m, flow_mid?, handles: [{ name, index, position }], carve: { state, blend, falloff, edge, terrain?, rect?, changed, code?, message? }, changed, hints } (remove: { entity, removed, changed })",
            mutating: true,
            permission: Permission::EditScene,
        },
        water_spline_method as Handler,
    )]
}

// ---------------------------------------------------------------------------------------------
// Panel
// ---------------------------------------------------------------------------------------------

/// Panel edit state for the selected water spline.
#[derive(Resource, Clone, Default)]
struct WaterSplinePanel {
    shown: Option<u64>,
    index: u32,
    width: f32,
    depth: f32,
    speed: f32,
    blend: Option<CarveBlend>,
    falloff: f32,
    edge: f32,
    message: String,
    action_frame: Option<u64>,
}

fn number_field(ui: &mut egui::Ui, value: &mut f32, range: (f32, f32), name: &str, suffix: &str) {
    let response = ui.add(
        egui::DragValue::new(value)
            .range(range.0..=range.1)
            .speed(0.05)
            .prefix(format!("{name} "))
            .suffix(suffix),
    );
    crate::a11y_audit::named_drag_value(response, name, f64::from(*value));
}

/// The Terrain panel's water section: the selected water spline's point values, carve settings
/// and flow reversal.
pub fn panel(ui: &mut egui::Ui, world: &mut World) {
    use crate::agent_parity::{self as parity, action_button};
    let _span = tracing::info_span!(target: "regia_editor", "water_spline.panel").entered();
    let primary = world.get_resource::<Selection>().and_then(Selection::primary);
    let Some((entity, spline)) = primary.and_then(|e| world.get::<Spline>(e).map(|s| (e, s.clone()))) else {
        return;
    };
    let Some(settings) = settings(&spline) else {
        return;
    };
    let bits = entity.to_bits();
    ui.separator();
    ui.heading(tr!("ed-water-spline-heading", "Water spline"));
    let mut state = world
        .get_resource_or_insert_with(WaterSplinePanel::default)
        .clone();
    let last = u32::try_from(spline.points.len().saturating_sub(1)).unwrap_or(u32::MAX);
    if state.shown != Some(bits) {
        state = WaterSplinePanel {
            shown: Some(bits),
            message: state.message,
            action_frame: state.action_frame,
            ..WaterSplinePanel::default()
        };
    }
    state.index = state.index.min(last);
    let i = state.index as usize;
    if state.blend.is_none() {
        state.width = point_value(&spline, i, ATTR_WIDTH).unwrap_or(WIDTH_RANGE.0);
        state.depth = point_value(&spline, i, ATTR_DEPTH).unwrap_or(0.0);
        state.speed = point_value(&spline, i, ATTR_SPEED).unwrap_or(0.0);
        state.blend = Some(settings.blend);
        state.falloff = settings.falloff;
        state.edge = settings.edge;
    }
    let status = world
        .get_resource::<WaterSplines>()
        .and_then(|s| s.status(bits))
        .cloned();
    let kind_label = match settings.kind {
        WaterKind::River => tr!("ed-water-spline-kind-river", "River"),
        WaterKind::Lake => tr!("ed-water-spline-kind-lake", "Lake"),
        WaterKind::OceanEdge => tr!("ed-water-spline-kind-ocean-edge", "Ocean edge"),
    };
    ui.label(tr!(
        "ed-water-spline-summary",
        "{ $kind }, { $points } points",
        kind = kind_label.to_string(),
        points = spline.points.len()
    ));
    if let Some(error) = status.as_ref().and_then(|s| s.error.as_ref()) {
        ui.colored_label(
            crate::theme::tokens(world).accents.error_text,
            tr!(
                "ed-water-spline-error",
                "No water: { $reason }",
                reason = error.to_string()
            ),
        );
    }
    let before_index = state.index;
    let mut index = state.index;
    ui.horizontal_wrapped(|ui| {
        let response = ui.add(
            egui::DragValue::new(&mut index)
                .range(0..=last)
                .prefix(format!("{} ", tr!("ed-water-spline-point", "Point"))),
        );
        crate::a11y_audit::named_drag_value(
            response,
            &tr!("ed-water-spline-point", "Point"),
            f64::from(index),
        );
    });
    if index != before_index {
        state.index = index;
        state.blend = None;
    }
    ui.horizontal_wrapped(|ui| {
        if settings.kind == WaterKind::River {
            number_field(
                ui,
                &mut state.width,
                WIDTH_RANGE,
                &tr!("ed-water-spline-width", "Width"),
                " m",
            );
        }
        number_field(
            ui,
            &mut state.depth,
            DEPTH_RANGE,
            &tr!("ed-water-spline-depth", "Depth"),
            " m",
        );
        if settings.kind == WaterKind::River {
            number_field(
                ui,
                &mut state.speed,
                SPEED_RANGE,
                &tr!("ed-water-spline-speed", "Speed"),
                " m/s",
            );
        }
    });
    let mut op: Option<&'static str> = None;
    ui.horizontal_wrapped(|ui| {
        if action_button(ui, &parity::WATER_SPLINE_SET_POINT).clicked() {
            op = Some("set_point");
        }
        if settings.kind == WaterKind::River && action_button(ui, &parity::WATER_SPLINE_REVERSE).clicked() {
            op = Some("reverse");
        }
    });
    if settings.kind != WaterKind::OceanEdge {
        ui.horizontal_wrapped(|ui| {
            let current = state.blend.unwrap_or(settings.blend);
            let mut chosen = current;
            egui::ComboBox::from_id_salt(("water-carve-blend", bits))
                .selected_text(blend_label(current))
                .show_ui(ui, |ui| {
                    for blend in CarveBlend::ALL {
                        ui.selectable_value(&mut chosen, blend, blend_label(blend));
                    }
                });
            state.blend = Some(chosen);
            number_field(
                ui,
                &mut state.falloff,
                FALLOFF_RANGE,
                &tr!("ed-water-spline-falloff", "Falloff"),
                " m",
            );
            number_field(
                ui,
                &mut state.edge,
                EDGE_RANGE,
                &tr!("ed-water-spline-edge", "Edge"),
                " m",
            );
            if action_button(ui, &parity::WATER_SPLINE_CARVE).clicked() {
                op = Some("carve");
            }
        });
        if let Some(s) = &status {
            ui.label(match &s.carve {
                CarveState::Off => tr!("ed-water-spline-carve-off", "Carve: off"),
                CarveState::Applied => tr!("ed-water-spline-carve-applied", "Carve: applied"),
                CarveState::Stale => tr!(
                    "ed-water-spline-carve-stale",
                    "Carve: waiting for the shape to settle"
                ),
                CarveState::Previewing => {
                    tr!("ed-water-spline-carve-previewing", "Carve: follows on release")
                }
                CarveState::Refused(_, message) => {
                    tr!(
                        "ed-water-spline-carve-refused",
                        "Carve refused: { $reason }",
                        reason = message.clone()
                    )
                }
            });
        }
    }
    // egui can lay the panel out twice in one frame; an edit runs once per frame.
    let frame = ui.ctx().cumulative_frame_nr();
    let run = op.filter(|_| state.action_frame != Some(frame));
    if run.is_some() {
        state.action_frame = Some(frame);
    }
    if !state.message.is_empty() {
        ui.label(&state.message);
    }
    let params = run.map(|op| {
        json!({
            "op": op,
            "entity": bits,
            "index": state.index,
            "width": state.width,
            "depth": state.depth,
            "speed": state.speed,
            "blend": state.blend.unwrap_or(settings.blend).name(),
            "falloff": state.falloff,
            "edge": state.edge,
        })
    });
    world.insert_resource(state);
    if let Some(params) = params {
        let result = water_spline_method(world, &params);
        let mut state = world.resource_mut::<WaterSplinePanel>();
        state.message = match result {
            Ok(v) => v
                .get("hints")
                .and_then(Value::as_array)
                .map(|h| h.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "))
                .unwrap_or_default(),
            Err(e) => e.message,
        };
        state.blend = None;
    }
}

fn blend_label(blend: CarveBlend) -> String {
    match blend {
        CarveBlend::Off => tr!("ed-water-spline-blend-off", "No carve"),
        CarveBlend::Lower => tr!("ed-water-spline-blend-lower", "Lower only"),
        CarveBlend::Set => tr!("ed-water-spline-blend-set", "Set"),
        CarveBlend::Raise => tr!("ed-water-spline-blend-raise", "Raise only"),
    }
    .to_string()
}
