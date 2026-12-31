// SPDX-License-Identifier: MPL-2.0
//! Terrain splines: a spline whose control points carry a road width and a falloff, and that
//! flattens the terrain under it.
//!
//! A terrain spline is an entity with a [`Spline`] that declares the per-point `f32` attributes
//! [`WIDTH_ATTR`] and [`FALLOFF_ATTR`]. The saved scene format is unchanged: the spline and its
//! attributes are the existing component, and the deformed heights are ordinary terrain samples.
//!
//! The heights under a spline are a pure function of the heights it covered (its base) and the
//! spline: within half the width a sample takes the height of the nearest curve point, across the
//! falloff it blends back to the base with a smoothstep. [`TerrainSplines`] keeps the base of each
//! spline attached in this session, so re-deforming after a point moves restores the samples the
//! road leaves and flattens the ones it reaches. An edit made to the covered samples by another
//! tool is carried into the base (`base += live - written`), so a re-deform keeps it.
//!
//! Edits through [`methods`] are one undo entry each, holding the spline, the base and the exact
//! height samples before and after. A spline moved by another path (a gizmo drag of the entity, a
//! generic spline edit, the undo of one) is re-deformed by [`frame_effects`] without an undo
//! entry of its own: the heights follow the spline, and undoing that edit moves them back.
//!
//! The same road weight can paint one terrain layer ([`PAINT_LAYER_ATTR`]): the layer's weights
//! under the spline keep a base and blend toward the strength exactly like the heights, inside the
//! same undo entry. A spline that names a prefab ([`MESH_ATTR`]) gets instances of it placed along
//! the curve at a fixed spacing; they are derived output ([`Generated`]), re-placed whenever the
//! spline or the terrain under it changes and never saved. Split and join turn one road into two
//! and two into one; each is one undo entry with the entity spawn or delete it takes.

use std::collections::BTreeMap;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_core::math::{Affine3A, Quat, Vec2, Vec3};
use regia_scene::components::{EntityGuid, Generated};
use regia_scene::spline::{Spline, SplineAttrDecl, SplineAttrType, SplinePoint, SplineSample, SplineValue};
use regia_scene::{GlobalTransform, Transform};
use regia_terrain::{DirtyRect, HeightPatchUndo, Terrain, TerrainEdits, TerrainMap, TerrainPaint};
use serde_json::{Value, json};

use crate::command::{CommandGroup, EditorCommand, UndoStack, resolve_entity};

/// Per-point attribute holding the full road width, meters.
pub const WIDTH_ATTR: &str = "terrain_width";
/// Per-point attribute holding the falloff beyond each road edge, meters.
pub const FALLOFF_ATTR: &str = "terrain_falloff";
/// Width given to points that do not set one, meters.
pub const DEFAULT_WIDTH_M: f32 = 6.0;
/// Falloff given to points that do not set one, meters.
pub const DEFAULT_FALLOFF_M: f32 = 4.0;
/// Upper limit of a point's width and of its falloff, meters.
pub const MAX_EXTENT_M: f32 = 1000.0;
/// Most terrain samples one spline may cover (bounds each re-deform and its undo memory).
pub const MAX_FOOTPRINT_SAMPLES: u64 = 1 << 22;
/// Most vertices of the evaluated road profile.
pub const MAX_PROFILE_VERTICES: usize = 8192;
/// Most height samples one coalesced undo entry keeps before a new entry starts.
pub const MAX_COALESCED_SAMPLES: usize = 1 << 23;

/// Spline-wide attribute (`f32`, the same on every point) holding the painted layer index; a
/// negative value paints nothing.
pub const PAINT_LAYER_ATTR: &str = "terrain_paint_layer";
/// Spline-wide attribute (`f32`, 0 to 1) holding the weight the painted layer blends toward.
pub const PAINT_STRENGTH_ATTR: &str = "terrain_paint_strength";
/// Spline-wide attribute (name) holding the prefab placed along the spline, as its 32-digit
/// hexadecimal asset id (an optional `guid:` prefix is accepted); empty places nothing.
pub const MESH_ATTR: &str = "terrain_mesh";
/// Spline-wide attribute (`f32`) holding the distance between placed meshes along the curve, meters.
pub const MESH_SPACING_ATTR: &str = "terrain_mesh_spacing";
/// Spline-wide attribute (`f32`) holding the sideways offset of placed meshes, meters; positive is
/// toward the curve frame's right vector.
pub const MESH_OFFSET_ATTR: &str = "terrain_mesh_offset";
/// Smallest spacing of placed meshes, meters.
pub const MIN_MESH_SPACING_M: f32 = 0.5;
/// Spacing of placed meshes when the spline does not set one, meters.
pub const DEFAULT_MESH_SPACING_M: f32 = 10.0;
/// Most meshes one spline places; a longer curve stops placing at this count.
pub const MAX_MESH_INSTANCES: usize = 1024;
/// Most control points of one terrain spline (a join refuses to pass it).
pub const MAX_POINTS: usize = 4096;
/// Joined end points closer than this are merged into one, meters.
pub const JOIN_WELD_M: f32 = 0.01;

/// Every attribute a terrain spline may declare; detach removes them all.
const OWNED_ATTRS: [&str; 7] = [
    WIDTH_ATTR,
    FALLOFF_ATTR,
    PAINT_LAYER_ATTR,
    PAINT_STRENGTH_ATTR,
    MESH_ATTR,
    MESH_SPACING_ATTR,
    MESH_OFFSET_ATTR,
];

/// Agent error code of every refused `editor.terrain_spline` call.
pub const ERROR_CODE: &str = "terrain_spline_invalid";

/// One vertex of the evaluated road profile, in terrain world space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProfileVertex {
    /// World XZ, meters.
    pub xz: Vec2,
    /// Road surface height, meters.
    pub y: f32,
    /// Half the road width, meters.
    pub half_width: f32,
    /// Blend distance beyond the road edge, meters.
    pub falloff: f32,
}

impl ProfileVertex {
    fn reach(&self) -> f32 {
        self.half_width + self.falloff
    }
}

/// Whether `spline` declares both terrain attributes as `f32`.
#[must_use]
pub fn is_terrain_spline(spline: &Spline) -> bool {
    [WIDTH_ATTR, FALLOFF_ATTR].iter().all(|name| {
        spline
            .attrs
            .iter()
            .any(|a| a.name == *name && a.ty == SplineAttrType::F32)
    })
}

fn f32_value(values: &[SplineValue], index: Option<usize>, default: f32) -> f32 {
    match index.and_then(|i| values.get(i)) {
        Some(SplineValue::F32(v)) if v.is_finite() => v.clamp(0.0, MAX_EXTENT_M),
        _ => default,
    }
}

/// `(half width, falloff)` of one set of point values, meters.
fn extent(values: &[SplineValue], width: Option<usize>, falloff: Option<usize>) -> (f32, f32) {
    (
        0.5 * f32_value(values, width, DEFAULT_WIDTH_M),
        f32_value(values, falloff, DEFAULT_FALLOFF_M),
    )
}

/// Width and falloff of control point `index`, meters (defaults for a missing value).
#[must_use]
pub fn point_extent(spline: &Spline, index: usize) -> Option<(f32, f32)> {
    let point = spline.points.get(index)?;
    let (half, falloff) = extent(
        &point.values,
        spline.attr_index(WIDTH_ATTR),
        spline.attr_index(FALLOFF_ATTR),
    );
    Some((half * 2.0, falloff))
}

/// The road profile of `spline` placed by `transform`: vertices evenly spaced along the curve, at
/// most half the terrain sample spacing `spacing_m` apart or a quarter of the widest reach
/// (half width plus falloff), whichever is larger, and never more than [`MAX_PROFILE_VERTICES`].
#[must_use]
pub fn profile(spline: &Spline, transform: &Affine3A, spacing_m: f32) -> Vec<ProfileVertex> {
    if spline.points.is_empty() {
        return Vec::new();
    }
    let width = spline.attr_index(WIDTH_ATTR);
    let falloff = spline.attr_index(FALLOFF_ATTR);
    let vertex = |s: &SplineSample| {
        let (half_width, falloff) = extent(&s.values, width, falloff);
        ProfileVertex {
            xz: Vec2::new(s.position.x, s.position.z),
            y: s.position.y,
            half_width,
            falloff,
        }
    };
    let curve = spline.world_curve(transform);
    let length = curve.length();
    if !(length.is_finite() && length > 0.0) {
        return vec![vertex(&curve.at_distance(0.0))];
    }
    let reach = spline
        .points
        .iter()
        .map(|p| {
            let (h, f) = extent(&p.values, width, falloff);
            h + f
        })
        .fold(0.0_f32, f32::max);
    let step = (0.5 * spacing_m).max(0.25 * reach).max(1e-3);
    let count = ((f64::from(length) / f64::from(step)).ceil() as usize).clamp(1, MAX_PROFILE_VERTICES - 1);
    (0..=count)
        .map(|i| vertex(&curve.at_distance_f64(curve.length_f64() * i as f64 / count as f64)))
        .collect()
}

/// Road weight of a sample `distance` meters from the curve: 1 within `half_width`, a smoothstep
/// down to 0 across `falloff`, 0 beyond.
#[must_use]
pub fn profile_weight(distance: f32, half_width: f32, falloff: f32) -> f32 {
    if distance <= half_width {
        return 1.0;
    }
    if falloff <= 0.0 || distance >= half_width + falloff {
        return 0.0;
    }
    let t = 1.0 - (distance - half_width) / falloff;
    t * t * (3.0 - 2.0 * t)
}

/// The sample rectangle holding every sample within reach of `rect` grown around world XZ box
/// `[min, max]`, clipped to the map; `None` when it misses the map.
fn grid_rect(map: &TerrainMap, min: Vec2, max: Vec2) -> Option<DirtyRect> {
    let a = map.world_to_grid(min.x, min.y);
    let b = map.world_to_grid(max.x, max.y);
    let span = |lo: f32, hi: f32, n: u32| -> Option<(u32, u32)> {
        let (lo, hi) = (lo.min(hi), lo.max(hi));
        if !(lo.is_finite() && hi.is_finite()) || hi < 0.0 || lo > (n - 1) as f32 {
            return None;
        }
        let start = lo.floor().max(0.0) as u32;
        let end = (hi.ceil() as u32).min(n - 1) + 1;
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

fn union(a: Option<DirtyRect>, b: Option<DirtyRect>) -> Option<DirtyRect> {
    match (a, b) {
        (Some(a), Some(b)) => Some(DirtyRect {
            col_start: a.col_start.min(b.col_start),
            col_end: a.col_end.max(b.col_end),
            row_start: a.row_start.min(b.row_start),
            row_end: a.row_end.max(b.row_end),
        }),
        (a, b) => a.or(b),
    }
}

fn intersect(a: DirtyRect, b: DirtyRect) -> Option<DirtyRect> {
    let r = DirtyRect {
        col_start: a.col_start.max(b.col_start),
        col_end: a.col_end.min(b.col_end),
        row_start: a.row_start.max(b.row_start),
        row_end: a.row_end.min(b.row_end),
    };
    (!r.is_empty()).then_some(r)
}

fn area(rect: DirtyRect) -> u64 {
    u64::from(rect.col_end - rect.col_start) * u64::from(rect.row_end - rect.row_start)
}

fn contains(rect: DirtyRect, col: u32, row: u32) -> bool {
    (rect.col_start..rect.col_end).contains(&col) && (rect.row_start..rect.row_end).contains(&row)
}

/// Index of `(col, row)` in a row-major buffer over `rect`.
fn index_in(rect: DirtyRect, col: u32, row: u32) -> usize {
    (row - rect.row_start) as usize * (rect.col_end - rect.col_start) as usize
        + (col - rect.col_start) as usize
}

/// The samples the profile can change: every sample within its reach, clipped to the map.
#[must_use]
pub fn footprint(map: &TerrainMap, profile: &[ProfileVertex]) -> Option<DirtyRect> {
    profile.iter().fold(None, |rect, v| {
        let reach = Vec2::splat(v.reach());
        union(rect, grid_rect(map, v.xz - reach, v.xz + reach))
    })
}

/// New heights over `rect` (row-major) given the base heights over the same rectangle.
///
/// Each profile segment visits only the samples within its reach. A sample takes the largest
/// weight of any segment, ties going to the nearer one, and `base + (y - base) * weight`; a sample
/// of weight 0 keeps its base bit for bit.
#[must_use]
pub fn deform(map: &TerrainMap, profile: &[ProfileVertex], rect: DirtyRect, base: &[f32]) -> Vec<f32> {
    let _span = tracing::info_span!("terrain_spline.deform").entered();
    let (weight, target) = road_weights(map, profile, rect);
    blend_heights(base, &weight, &target)
}

/// `base + (target - base) * weight` per sample; weight 0 keeps the base bit for bit and weight 1
/// gives the target bit for bit.
fn blend_heights(base: &[f32], weight: &[f32], target: &[f32]) -> Vec<f32> {
    base.iter()
        .zip(weight.iter().zip(target))
        .map(|(&base, (&w, &y))| {
            if w <= 0.0 {
                base
            } else if w >= 1.0 {
                y
            } else {
                base + (y - base) * w
            }
        })
        .collect()
}

/// Accumulates one road profile's weights and target values into `weight`, `target` and `nearest`
/// over `rect`. When `fixed_target` is `Some(v)`, every segment targets `v` (layer paint strength);
/// when `None`, each segment interpolates its vertices' surface heights.
fn accumulate_profile(
    map: &TerrainMap,
    profile: &[ProfileVertex],
    rect: DirtyRect,
    fixed_target: Option<f32>,
    weight: &mut [f32],
    target: &mut [f32],
    nearest: &mut [f32],
) {
    if profile.is_empty() {
        return;
    }
    let pairs: Vec<(ProfileVertex, ProfileVertex)> = if profile.len() == 1 {
        vec![(profile[0], profile[0])]
    } else {
        profile.windows(2).map(|w| (w[0], w[1])).collect()
    };
    for (a, b) in pairs {
        let reach = Vec2::splat(a.reach().max(b.reach()));
        let Some(cells) =
            grid_rect(map, a.xz.min(b.xz) - reach, a.xz.max(b.xz) + reach).and_then(|r| intersect(r, rect))
        else {
            continue;
        };
        let ab = b.xz - a.xz;
        let len2 = ab.length_squared();
        for row in cells.row_start..cells.row_end {
            for col in cells.col_start..cells.col_end {
                let p = Vec2::from(map.sample_to_world(col, row));
                let t = if len2 <= 1e-12 {
                    0.0
                } else {
                    ((p - a.xz).dot(ab) / len2).clamp(0.0, 1.0)
                };
                let d = p.distance(a.xz + ab * t);
                let half = a.half_width + (b.half_width - a.half_width) * t;
                let fall = a.falloff + (b.falloff - a.falloff) * t;
                let w = profile_weight(d, half, fall);
                let i = index_in(rect, col, row);
                if w > weight[i] || (w > 0.0 && w == weight[i] && d < nearest[i]) {
                    weight[i] = w;
                    target[i] = fixed_target.unwrap_or(a.y + (b.y - a.y) * t);
                    nearest[i] = d;
                }
            }
        }
    }
}

/// Road weight and road surface height of every sample of `rect` (row-major): the largest weight of
/// any profile segment within reach, ties going to the nearer segment.
#[must_use]
pub fn road_weights(map: &TerrainMap, profile: &[ProfileVertex], rect: DirtyRect) -> (Vec<f32>, Vec<f32>) {
    let _span = tracing::info_span!("terrain_spline.road_weights").entered();
    let n = area(rect) as usize;
    let mut weight = vec![0.0_f32; n];
    let mut target = vec![0.0_f32; n];
    let mut nearest = vec![f32::INFINITY; n];
    accumulate_profile(map, profile, rect, None, &mut weight, &mut target, &mut nearest);
    (weight, target)
}

/// Layer weight after painting `base` toward `strength` (0 to 1) by road weight `w`; a sample of
/// weight 0 keeps its base.
#[must_use]
pub fn paint_weight(base: u8, strength: f32, w: f32) -> u8 {
    if w <= 0.0 {
        return base;
    }
    let goal = 255.0 * strength.clamp(0.0, 1.0);
    let b = f32::from(base);
    (b + (goal - b) * w.min(1.0)).round().clamp(0.0, 255.0) as u8
}

/// The layer painted under one attached spline: the layer weights before the spline and the
/// weights it wrote, row-major over the spline's covered rectangle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedPaint {
    /// The painted layer index.
    pub layer: u32,
    /// Layer weights before the spline.
    pub base: Vec<u8>,
    /// Layer weights the spline wrote.
    pub written: Vec<u8>,
}

/// Exact layer weights of one rectangle before and after a terrain spline edit.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PaintPatch {
    layer: u32,
    rect: DirtyRect,
    before: Vec<u8>,
    after: Vec<u8>,
}

impl PaintPatch {
    fn write(&self, paint: &mut TerrainPaint, edits: &mut TerrainEdits, after: bool) {
        let values = if after { &self.after } else { &self.before };
        let map = &mut paint.0;
        if self.layer >= map.layers() || self.rect.col_end > map.width() || self.rect.row_end > map.height() {
            return;
        }
        for row in self.rect.row_start..self.rect.row_end {
            for col in self.rect.col_start..self.rect.col_end {
                if let Some(&v) = values.get(index_in(self.rect, col, row)) {
                    map.set(self.layer, col, row, v);
                }
            }
        }
        edits.note_paint(self.rect);
    }
}

/// The first point's value of a spline-wide attribute.
fn first_value<'a>(spline: &'a Spline, name: &str) -> Option<&'a SplineValue> {
    let i = spline.attr_index(name)?;
    spline.points.first()?.values.get(i)
}

/// `(layer, strength)` painted under `spline`; `None` when it paints nothing.
#[must_use]
pub fn paint_settings(spline: &Spline) -> Option<(u32, f32)> {
    let layer = match first_value(spline, PAINT_LAYER_ATTR)? {
        SplineValue::F32(v) if v.is_finite() && *v >= 0.0 && *v < 65536.0 => *v as u32,
        _ => return None,
    };
    let strength = match first_value(spline, PAINT_STRENGTH_ATTR) {
        Some(SplineValue::F32(v)) if v.is_finite() => v.clamp(0.0, 1.0),
        _ => 1.0,
    };
    Some((layer, strength))
}

/// The meshes one terrain spline places.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeshSettings {
    /// Prefab asset id.
    pub prefab: u128,
    /// Distance between instances along the curve, meters.
    pub spacing: f32,
    /// Sideways offset from the curve along its flattened right vector, meters.
    pub offset: f32,
}

/// Parses a prefab asset id: 32 hexadecimal digits, dashes allowed, an optional `guid:` prefix.
fn parse_prefab(text: &str) -> Option<u128> {
    let text = text.trim();
    let text = text.strip_prefix("guid:").unwrap_or(text);
    text.parse::<Guid>()
        .ok()
        .filter(|g| !g.is_nil())
        .map(Guid::as_u128)
}

/// The meshes `spline` places; `None` when it names no prefab.
#[must_use]
pub fn mesh_settings(spline: &Spline) -> Option<MeshSettings> {
    let prefab = match first_value(spline, MESH_ATTR)? {
        SplineValue::Name(name) => parse_prefab(name)?,
        _ => return None,
    };
    let spacing = match first_value(spline, MESH_SPACING_ATTR) {
        Some(SplineValue::F32(v)) if v.is_finite() => v.clamp(MIN_MESH_SPACING_M, MAX_EXTENT_M),
        _ => DEFAULT_MESH_SPACING_M,
    };
    let offset = match first_value(spline, MESH_OFFSET_ATTR) {
        Some(SplineValue::F32(v)) if v.is_finite() => v.clamp(-MAX_EXTENT_M, MAX_EXTENT_M),
        _ => 0.0,
    };
    Some(MeshSettings {
        prefab,
        spacing,
        offset,
    })
}

/// World transforms of the meshes `settings` places along `spline` placed by `transform`: one every
/// `spacing` meters from the start (at most [`MAX_MESH_INSTANCES`]), moved `offset` meters along the
/// flattened right vector, standing on `map` where it covers the point, turned so local +Z follows
/// the curve's horizontal direction.
#[must_use]
pub fn mesh_placements(
    spline: &Spline,
    transform: &Affine3A,
    settings: &MeshSettings,
    map: Option<&TerrainMap>,
) -> Vec<Transform> {
    if spline.points.is_empty() {
        return Vec::new();
    }
    let curve = spline.world_curve(transform);
    let length = curve.length_f64();
    let spacing = f64::from(settings.spacing.max(MIN_MESH_SPACING_M));
    let count = if length.is_finite() && length > 0.0 {
        ((length / spacing).floor() as usize).saturating_add(1)
    } else {
        1
    }
    .min(MAX_MESH_INSTANCES);
    (0..count)
        .map(|i| {
            let s = curve.at_distance_f64((spacing * i as f64).min(length.max(0.0)));
            let forward = Vec3::new(s.tangent.x, 0.0, s.tangent.z).normalize_or_zero();
            let mut right = Vec3::new(s.right.x, 0.0, s.right.z).normalize_or_zero();
            if right == Vec3::ZERO {
                right = Vec3::new(-forward.z, 0.0, forward.x);
            }
            let mut position = s.position + right * settings.offset;
            if let Some(map) = map {
                let (lo, hi) = (map.world_min(), map.world_max());
                if (lo[0]..=hi[0]).contains(&position.x) && (lo[1]..=hi[1]).contains(&position.z) {
                    position.y = map.sample_bilinear(position.x, position.z);
                }
            }
            let rotation = if forward == Vec3::ZERO {
                Quat::IDENTITY
            } else {
                Quat::from_rotation_y(forward.x.atan2(forward.z))
            };
            Transform {
                translation: position,
                rotation,
                ..Transform::IDENTITY
            }
        })
        .collect()
}

/// What one attached spline covers: its base heights and the heights it wrote.
#[derive(Clone, Debug, PartialEq)]
pub struct AppliedSpline {
    /// Entity bits of the deformed terrain.
    pub terrain: u64,
    /// Covered samples; `None` when the spline misses the map.
    pub rect: Option<DirtyRect>,
    /// Heights before the spline, row-major over `rect`.
    pub base: Vec<f32>,
    /// Heights the spline wrote, row-major over `rect`.
    pub written: Vec<f32>,
    /// The spline the heights were computed from.
    pub spline: Spline,
    /// The spline entity's world transform the heights were computed with.
    pub transform: Affine3A,
    /// The layer painted under the spline over `rect`; `None` when it paints nothing.
    pub paint: Option<AppliedPaint>,
}

/// The terrain splines attached in this session, by spline entity bits. Session memory, not
/// saved: after a reload a spline is attached again to deform from the loaded heights.
#[derive(Resource, Clone, Debug, Default)]
pub struct TerrainSplines {
    applied: BTreeMap<u64, AppliedSpline>,
}

impl TerrainSplines {
    /// The attached state of the spline entity `bits`.
    #[must_use]
    pub fn get(&self, bits: u64) -> Option<&AppliedSpline> {
        self.applied.get(&bits)
    }

    /// Number of attached splines.
    #[must_use]
    pub fn len(&self) -> usize {
        self.applied.len()
    }

    /// Whether no spline is attached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.applied.is_empty()
    }

    /// Entity bits of every attached spline, in ascending order.
    pub fn entities(&self) -> impl Iterator<Item = u64> + '_ {
        self.applied.keys().copied()
    }
}

fn set_applied(world: &mut World, bits: u64, applied: Option<AppliedSpline>) {
    let mut state = world.get_resource_or_insert_with(TerrainSplines::default);
    match applied {
        Some(a) => {
            state.applied.insert(bits, a);
        }
        None => {
            state.applied.remove(&bits);
        }
    }
}

fn world_transform(world: &World, entity: Entity) -> Affine3A {
    world
        .get::<GlobalTransform>(entity)
        .map_or(Affine3A::IDENTITY, |g| g.0)
}

/// Before and after painted layer samples of one neighbor spline over an overlap rectangle.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NeighborPaintPatch {
    layer: u32,
    base_before: Vec<u8>,
    base_after: Vec<u8>,
    written_before: Vec<u8>,
    written_after: Vec<u8>,
}

/// Before and after stored samples of one neighbor spline whose footprint overlapped an edit.
/// Keeps every overlapping spline's bare ground and last-written state in step across edits and undo.
#[derive(Clone, Debug)]
struct NeighborPatch {
    spline: u64,
    rect: DirtyRect,
    base_before: Vec<f32>,
    base_after: Vec<f32>,
    written_before: Vec<f32>,
    written_after: Vec<f32>,
    paint: Option<NeighborPaintPatch>,
}

impl NeighborPatch {
    fn samples(&self) -> usize {
        self.base_before.len() + self.paint.as_ref().map_or(0, |p| p.base_before.len())
    }

    fn write(&self, world: &mut World, after: bool) {
        let key = resolve_entity(world, self.spline).map_or(self.spline, Entity::to_bits);
        let Some(mut splines) = world.get_resource_mut::<TerrainSplines>() else {
            return;
        };
        let Some(applied) = splines.applied.get_mut(&key) else {
            return;
        };
        let Some(app_rect) = applied.rect else {
            return;
        };
        if self.rect.col_start < app_rect.col_start
            || self.rect.col_end > app_rect.col_end
            || self.rect.row_start < app_rect.row_start
            || self.rect.row_end > app_rect.row_end
        {
            return;
        }
        let base_vals = if after {
            &self.base_after
        } else {
            &self.base_before
        };
        let written_vals = if after {
            &self.written_after
        } else {
            &self.written_before
        };
        for row in self.rect.row_start..self.rect.row_end {
            for col in self.rect.col_start..self.rect.col_end {
                let dst = index_in(app_rect, col, row);
                let src = index_in(self.rect, col, row);
                if let (Some(b), Some(&v)) = (applied.base.get_mut(dst), base_vals.get(src)) {
                    *b = v;
                }
                if let (Some(w), Some(&v)) = (applied.written.get_mut(dst), written_vals.get(src)) {
                    *w = v;
                }
            }
        }
        if let (Some(np), Some(ap)) = (&self.paint, &mut applied.paint)
            && ap.layer == np.layer
        {
            let base_vals = if after { &np.base_after } else { &np.base_before };
            let written_vals = if after {
                &np.written_after
            } else {
                &np.written_before
            };
            for row in self.rect.row_start..self.rect.row_end {
                for col in self.rect.col_start..self.rect.col_end {
                    let dst = index_in(app_rect, col, row);
                    let src = index_in(self.rect, col, row);
                    if let (Some(b), Some(&v)) = (ap.base.get_mut(dst), base_vals.get(src)) {
                        *b = v;
                    }
                    if let (Some(w), Some(&v)) = (ap.written.get_mut(dst), written_vals.get(src)) {
                        *w = v;
                    }
                }
            }
        }
    }
}

/// Another attached spline on the same terrain whose footprint intersects the edit rectangle.
struct Neighbor<'a> {
    bits: u64,
    applied: &'a AppliedSpline,
    rect: DirtyRect,
    overlap: DirtyRect,
    profile: Vec<ProfileVertex>,
    paint: Option<(u32, f32)>,
}

/// The result of one re-deform: the height and layer patches written in order, the neighbor state
/// updates over overlapping footprints, the new attached state and the number of height and layer
/// samples changed.
struct Redeform {
    patches: Vec<HeightPatchUndo>,
    paint: Vec<PaintPatch>,
    neighbors: Vec<NeighborPatch>,
    applied: Option<AppliedSpline>,
    changed: usize,
    painted: usize,
}

/// Checks that `rect` stays within [`MAX_FOOTPRINT_SAMPLES`].
fn check_footprint(rect: Option<DirtyRect>) -> Result<(), String> {
    if let Some(rect) = rect
        && area(rect) > MAX_FOOTPRINT_SAMPLES
    {
        return Err(format!(
            "the spline covers {} samples; the limit is {MAX_FOOTPRINT_SAMPLES}",
            area(rect)
        ));
    }
    Ok(())
}

/// Checks that `spline` at `transform` can be deformed onto `terrain_entity` (valid curve, valid
/// paint layer on `terrain_entity`, and footprint within [`MAX_FOOTPRINT_SAMPLES`]).
fn check_redeform(
    world: &World,
    terrain_entity: Entity,
    spline: &Spline,
    transform: &Affine3A,
) -> Result<(), String> {
    spline.validate().map_err(|e| e.to_string())?;
    check_paint(world, terrain_entity, spline)?;
    let map = &world
        .get::<Terrain>(terrain_entity)
        .ok_or_else(|| format!("entity {} has no terrain", terrain_entity.to_bits()))?
        .map;
    let spacing = regia_terrain::brush::map_scale(map).min_element();
    let prof = profile(spline, transform, spacing);
    check_footprint(footprint(map, &prof))
}

fn floats_differ(a: &[f32], b: &[f32]) -> bool {
    a.len() != b.len() || a.iter().zip(b).any(|(x, y)| x.to_bits() != y.to_bits())
}

/// Checks that `terrain` has the layer `spline` paints, in a layer map the size of its heights.
fn check_paint(world: &World, terrain: Entity, spline: &Spline) -> Result<(), String> {
    let Some((layer, _)) = paint_settings(spline) else {
        return Ok(());
    };
    let bits = terrain.to_bits();
    let map = &world
        .get::<Terrain>(terrain)
        .ok_or_else(|| format!("entity {bits} has no terrain"))?
        .map;
    let paint = world
        .get::<TerrainPaint>(terrain)
        .ok_or_else(|| format!("terrain {bits} has no layer paint to paint layer {layer} into"))?;
    if paint.0.width() != map.width() || paint.0.height() != map.height() {
        return Err(format!(
            "terrain {bits} has {}x{} layer weights for {}x{} heights",
            paint.0.width(),
            paint.0.height(),
            map.width(),
            map.height()
        ));
    }
    if layer >= paint.0.layers() {
        return Err(format!(
            "layer {layer} is past the terrain's {} layers",
            paint.0.layers()
        ));
    }
    Ok(())
}

/// The values of `rect` taken from `values`, a row-major buffer over the larger `all`.
fn crop<T: Copy>(all: DirtyRect, rect: Option<DirtyRect>, values: &[T]) -> Vec<T> {
    rect.map_or_else(Vec::new, |r| {
        (r.row_start..r.row_end)
            .flat_map(|row| (r.col_start..r.col_end).map(move |col| (col, row)))
            .filter_map(|(col, row)| values.get(index_in(all, col, row)).copied())
            .collect()
    })
}

/// Inputs for [`paint_patches`].
struct PaintInput<'a> {
    terrain: Entity,
    map: &'a TerrainMap,
    all: DirtyRect,
    self_bits: Option<u64>,
    old: Option<&'a AppliedSpline>,
    new_paint: Option<(u32, f32)>,
    new_rect: Option<DirtyRect>,
    own_profile: &'a [ProfileVertex],
    /// Precomputed road weights for `own_profile` when no neighbor intersects `all`.
    own_weight: Option<&'a [f32]>,
    neighbors: &'a [Neighbor<'a>],
}

/// Layer patches over `all` moving the old spline's painted layer back to its base and painting the
/// active splines' layers, plus the new spline's painted state and neighbor paint updates over
/// overlapping rectangles. Like the heights, a weight another edit changed under an attached spline
/// keeps that change.
fn paint_patches(
    world: &World,
    input: &PaintInput<'_>,
) -> (
    Vec<PaintPatch>,
    Option<AppliedPaint>,
    BTreeMap<u64, NeighborPaintPatch>,
) {
    let old_paint = input.old.and_then(|o| o.paint.as_ref().map(|p| (p, o.rect)));
    let Some(layers) = world.get::<TerrainPaint>(input.terrain).map(|p| &p.0) else {
        return (Vec::new(), None, BTreeMap::new());
    };
    let fits = world
        .get::<Terrain>(input.terrain)
        .is_some_and(|t| t.map.width() == layers.width() && t.map.height() == layers.height());
    if !fits {
        return (Vec::new(), None, BTreeMap::new());
    }
    let mut todo: Vec<u32> = old_paint
        .map(|(p, _)| p.layer)
        .into_iter()
        .chain(input.new_paint.map(|(l, _)| l))
        .collect();
    todo.dedup();
    let all = input.all;
    let n_samples = area(all) as usize;
    let mut patches = Vec::new();
    let mut applied = None;
    let mut neighbor_paint = BTreeMap::new();
    for layer in todo {
        if layer >= layers.layers() {
            continue;
        }
        let mut live = Vec::with_capacity(n_samples);
        let mut base = Vec::with_capacity(n_samples);
        for row in all.row_start..all.row_end {
            for col in all.col_start..all.col_end {
                let now = layers.get(layer, col, row);
                live.push(now);
                let recovered = if let Some((p, Some(r))) = old_paint
                    && p.layer == layer
                    && contains(r, col, row)
                {
                    let i = index_in(r, col, row);
                    match (p.base.get(i), p.written.get(i)) {
                        (Some(&b), Some(&w)) => {
                            (i32::from(b) + i32::from(now) - i32::from(w)).clamp(0, 255) as u8
                        }
                        _ => now,
                    }
                } else if let Some(n) = input.neighbors.iter().find(|n| {
                    n.applied.paint.as_ref().is_some_and(|p| p.layer == layer)
                        && contains(n.overlap, col, row)
                }) {
                    let i = index_in(n.rect, col, row);
                    match n
                        .applied
                        .paint
                        .as_ref()
                        .and_then(|p| p.base.get(i).zip(p.written.get(i)))
                    {
                        Some((&b, &w)) => (i32::from(b) + i32::from(now) - i32::from(w)).clamp(0, 255) as u8,
                        None => now,
                    }
                } else {
                    now
                };
                base.push(recovered);
            }
        }
        let own_paints = input.new_paint.filter(|(l, _)| *l == layer).map(|(_, s)| s);
        let any_neighbor_paints = input
            .neighbors
            .iter()
            .any(|n| n.paint.is_some_and(|(l, _)| l == layer));
        let out: Vec<u8> = if own_paints.is_none() && !any_neighbor_paints {
            base.clone()
        } else if let (Some(strength), Some(weight)) = (own_paints, input.own_weight)
            && !any_neighbor_paints
        {
            base.iter()
                .zip(weight)
                .map(|(&b, &w)| paint_weight(b, strength, w))
                .collect()
        } else {
            let mut weight = vec![0.0_f32; n_samples];
            let mut goal = vec![0.0_f32; n_samples];
            let mut nearest = vec![f32::INFINITY; n_samples];
            let own_key = input.self_bits.unwrap_or(u64::MAX);
            let mut own_done = own_paints.is_none();
            for neighbor in input.neighbors {
                if !own_done && own_key < neighbor.bits {
                    if let Some(strength) = own_paints {
                        accumulate_profile(
                            input.map,
                            input.own_profile,
                            all,
                            Some(strength),
                            &mut weight,
                            &mut goal,
                            &mut nearest,
                        );
                    }
                    own_done = true;
                }
                if let Some((l, strength)) = neighbor.paint
                    && l == layer
                {
                    accumulate_profile(
                        input.map,
                        &neighbor.profile,
                        all,
                        Some(strength),
                        &mut weight,
                        &mut goal,
                        &mut nearest,
                    );
                }
            }
            if !own_done && let Some(strength) = own_paints {
                accumulate_profile(
                    input.map,
                    input.own_profile,
                    all,
                    Some(strength),
                    &mut weight,
                    &mut goal,
                    &mut nearest,
                );
            }
            base.iter()
                .zip(weight.iter().zip(&goal))
                .map(|(&b, (&w, &s))| paint_weight(b, s, w))
                .collect()
        };
        if own_paints.is_some() {
            applied = Some(AppliedPaint {
                layer,
                base: crop(all, input.new_rect, &base),
                written: crop(all, input.new_rect, &out),
            });
        }
        for n in input.neighbors {
            let Some(np) = n.applied.paint.as_ref().filter(|p| p.layer == layer) else {
                continue;
            };
            let base_before = crop(n.rect, Some(n.overlap), &np.base);
            let base_after = crop(all, Some(n.overlap), &base);
            let written_before = crop(n.rect, Some(n.overlap), &np.written);
            let written_after = crop(all, Some(n.overlap), &out);
            if base_before != base_after || written_before != written_after {
                neighbor_paint.insert(
                    n.bits,
                    NeighborPaintPatch {
                        layer,
                        base_before,
                        base_after,
                        written_before,
                        written_after,
                    },
                );
            }
        }
        if out != live {
            patches.push(PaintPatch {
                layer,
                rect: all,
                before: live,
                after: out,
            });
        }
    }
    (patches, applied, neighbor_paint)
}

/// Number of layer samples the patches change.
fn painted_count(patches: &[PaintPatch]) -> usize {
    patches
        .iter()
        .map(|p| p.before.iter().zip(&p.after).filter(|(a, b)| a != b).count())
        .sum()
}

/// Writes height and layer patches to `terrain`, adding its edit tracker when it has none.
fn write_patches(
    world: &mut World,
    terrain: Entity,
    heights: Option<(DirtyRect, &[f32])>,
    paint: &[PaintPatch],
) -> Result<Option<HeightPatchUndo>, String> {
    if heights.is_none() && paint.is_empty() {
        return Ok(None);
    }
    if !world.entity(terrain).contains::<TerrainEdits>() {
        world.entity_mut(terrain).insert(TerrainEdits::default());
    }
    let mut undo = None;
    if let Some((rect, values)) = heights {
        let mut query = world.query::<(&mut Terrain, &mut TerrainEdits)>();
        let (mut map, mut edits) = query
            .get_mut(world, terrain)
            .map_err(|_| format!("entity {} has no terrain", terrain.to_bits()))?;
        undo = Some(
            regia_terrain::apply_height_patch(&mut map, &mut edits, rect, values)
                .map_err(|e| e.to_string())?,
        );
    }
    if !paint.is_empty() {
        let mut query = world.query::<(&mut TerrainPaint, &mut TerrainEdits)>();
        if let Ok((mut layers, mut edits)) = query.get_mut(world, terrain) {
            for patch in paint {
                patch.write(&mut layers, &mut edits, true);
            }
        }
    }
    Ok(undo)
}

/// Re-deforms `terrain` from the attached state `old` to `next` (`None` restores the base and
/// detaches), composing with any other attached splines whose footprints intersect the written
/// rectangle so every overlapping spline keeps the bare ground as its base and re-applies cleanly
/// when a neighbor moves or detaches. When the bounding box of the old and new footprints is much
/// larger than both (a far move), the old footprint is restored and the new one deformed as two
/// patches instead.
fn redeform(
    world: &mut World,
    terrain_entity: Entity,
    self_bits: Option<u64>,
    old: Option<&AppliedSpline>,
    next: Option<(&Spline, Affine3A)>,
) -> Result<Redeform, String> {
    let _span = tracing::info_span!("terrain_spline.redeform").entered();
    if let Some((spline, _)) = next {
        spline.validate().map_err(|e| e.to_string())?;
        check_paint(world, terrain_entity, spline)?;
    }
    let terrain = world
        .get::<Terrain>(terrain_entity)
        .ok_or_else(|| format!("entity {} has no terrain", terrain_entity.to_bits()))?;
    let map = &terrain.map;
    let spacing = regia_terrain::brush::map_scale(map).min_element();
    let own_profile = next.map_or_else(Vec::new, |(s, t)| profile(s, &t, spacing));
    let new_rect = footprint(map, &own_profile);
    check_footprint(new_rect)?;
    let new_paint = next.and_then(|(s, _)| paint_settings(s));
    let old_rect = old.and_then(|o| o.rect);
    let Some(all) = union(old_rect, new_rect) else {
        return Ok(Redeform {
            patches: Vec::new(),
            paint: Vec::new(),
            neighbors: Vec::new(),
            applied: next.map(|(s, t)| AppliedSpline {
                terrain: terrain_entity.to_bits(),
                rect: None,
                base: Vec::new(),
                written: Vec::new(),
                spline: s.clone(),
                transform: t,
                paint: new_paint.map(|(layer, _)| AppliedPaint {
                    layer,
                    base: Vec::new(),
                    written: Vec::new(),
                }),
            }),
            changed: 0,
            painted: 0,
        });
    };
    if old_rect.is_some() && new_rect.is_some() && area(all) > 2 * MAX_FOOTPRINT_SAMPLES {
        let restored = redeform(world, terrain_entity, self_bits, old, None)?;
        let mut deformed = redeform(world, terrain_entity, self_bits, None, next)?;
        let mut patches = restored.patches;
        patches.append(&mut deformed.patches);
        let mut paint = restored.paint;
        paint.append(&mut deformed.paint);
        let mut neighbors = restored.neighbors;
        neighbors.append(&mut deformed.neighbors);
        return Ok(Redeform {
            patches,
            paint,
            neighbors,
            applied: deformed.applied,
            changed: restored.changed + deformed.changed,
            painted: restored.painted + deformed.painted,
        });
    }
    let terrain_bits = terrain_entity.to_bits();
    let neighbors: Vec<Neighbor<'_>> =
        world
            .get_resource::<TerrainSplines>()
            .map_or_else(Vec::new, |splines| {
                splines
                    .applied
                    .iter()
                    .filter_map(|(&bits, applied)| {
                        if Some(bits) == self_bits || applied.terrain != terrain_bits {
                            return None;
                        }
                        let rect = applied.rect?;
                        let overlap = intersect(rect, all)?;
                        Some(Neighbor {
                            bits,
                            applied,
                            rect,
                            overlap,
                            profile: profile(&applied.spline, &applied.transform, spacing),
                            paint: paint_settings(&applied.spline),
                        })
                    })
                    .collect()
            });
    let n_samples = area(all) as usize;
    let mut live = Vec::with_capacity(n_samples);
    let mut base = Vec::with_capacity(n_samples);
    for row in all.row_start..all.row_end {
        for col in all.col_start..all.col_end {
            let now = map.height_at_sample(col.into(), row.into());
            live.push(now);
            let recovered = if let (Some(o), Some(r)) = (old, old_rect)
                && contains(r, col, row)
            {
                let i = index_in(r, col, row);
                match (o.base.get(i), o.written.get(i)) {
                    (Some(&b), Some(&w)) => b + (now - w),
                    _ => now,
                }
            } else if let Some(n) = neighbors.iter().find(|n| contains(n.overlap, col, row)) {
                let i = index_in(n.rect, col, row);
                match (n.applied.base.get(i), n.applied.written.get(i)) {
                    (Some(&b), Some(&w)) => b + (now - w),
                    _ => now,
                }
            } else {
                now
            };
            base.push(recovered);
        }
    }
    let mut weight = vec![0.0_f32; n_samples];
    let mut target = vec![0.0_f32; n_samples];
    let mut nearest = vec![f32::INFINITY; n_samples];
    let own_key = self_bits.unwrap_or(u64::MAX);
    let mut own_done = next.is_none();
    for neighbor in &neighbors {
        if !own_done && own_key < neighbor.bits {
            accumulate_profile(
                map,
                &own_profile,
                all,
                None,
                &mut weight,
                &mut target,
                &mut nearest,
            );
            own_done = true;
        }
        accumulate_profile(
            map,
            &neighbor.profile,
            all,
            None,
            &mut weight,
            &mut target,
            &mut nearest,
        );
    }
    if !own_done {
        accumulate_profile(
            map,
            &own_profile,
            all,
            None,
            &mut weight,
            &mut target,
            &mut nearest,
        );
    }
    let heights = blend_heights(&base, &weight, &target);
    let changed = heights
        .iter()
        .zip(&live)
        .filter(|(a, b)| a.to_bits() != b.to_bits())
        .count();
    let (paint, applied_paint, mut neighbor_paint) = paint_patches(
        world,
        &PaintInput {
            terrain: terrain_entity,
            map,
            all,
            self_bits,
            old,
            new_paint,
            new_rect,
            own_profile: &own_profile,
            own_weight: neighbors.is_empty().then_some(weight.as_slice()),
            neighbors: &neighbors,
        },
    );
    let painted = painted_count(&paint);
    let mut neighbor_patches = Vec::new();
    for n in &neighbors {
        let base_before = crop(n.rect, Some(n.overlap), &n.applied.base);
        let base_after = crop(all, Some(n.overlap), &base);
        let written_before = crop(n.rect, Some(n.overlap), &n.applied.written);
        let written_after = crop(all, Some(n.overlap), &heights);
        let paint_patch = neighbor_paint.remove(&n.bits);
        if floats_differ(&base_before, &base_after)
            || floats_differ(&written_before, &written_after)
            || paint_patch.is_some()
        {
            neighbor_patches.push(NeighborPatch {
                spline: n.bits,
                rect: n.overlap,
                base_before,
                base_after,
                written_before,
                written_after,
                paint: paint_patch,
            });
        }
    }
    let applied = next.map(|(s, t)| AppliedSpline {
        terrain: terrain_bits,
        rect: new_rect,
        base: crop(all, new_rect, &base),
        written: crop(all, new_rect, &heights),
        spline: s.clone(),
        transform: t,
        paint: applied_paint,
    });
    let patches = write_patches(
        world,
        terrain_entity,
        (changed > 0).then_some((all, heights.as_slice())),
        &paint,
    )?
    .into_iter()
    .collect();
    for patch in &neighbor_patches {
        patch.write(world, true);
    }
    Ok(Redeform {
        patches,
        paint,
        neighbors: neighbor_patches,
        applied,
        changed,
        painted,
    })
}

/// Re-deforms the attached spline `bits` when its spline or transform changed since it was last
/// applied. Returns whether heights were rewritten. A spline that no longer exists, or no longer
/// declares the terrain attributes, is detached and its heights are left as they are.
fn sync_one(world: &mut World, bits: u64) -> bool {
    let Some(terrain_bits) = world
        .get_resource::<TerrainSplines>()
        .and_then(|s| s.applied.get(&bits))
        .map(|a| a.terrain)
    else {
        return false;
    };
    let live = resolve_entity(world, bits)
        .filter(|e| world.get::<Spline>(*e).is_some_and(is_terrain_spline))
        .map(|e| (e, world_transform(world, e)));
    let terrain = resolve_entity(world, terrain_bits).filter(|e| world.get::<Terrain>(*e).is_some());
    let (Some((entity, transform)), Some(terrain)) = (live, terrain) else {
        set_applied(world, bits, None);
        return false;
    };
    // Compare in place first: the applied state holds the footprint's base and written heights,
    // which are too large to copy every frame for an unchanged spline.
    let state = world
        .get_resource::<TerrainSplines>()
        .and_then(|s| s.applied.get(&bits));
    let unchanged = state.is_some_and(|a| {
        a.transform == transform && world.get::<Spline>(entity).is_some_and(|s| *s == a.spline)
    });
    if unchanged {
        return false;
    }
    let (Some(applied), Some(spline)) = (state.cloned(), world.get::<Spline>(entity).cloned()) else {
        return false;
    };
    match redeform(
        world,
        terrain,
        Some(bits),
        Some(&applied),
        Some((&spline, transform)),
    ) {
        Ok(done) => {
            set_applied(world, bits, done.applied);
            !done.patches.is_empty()
        }
        Err(_) => {
            // An invalid or oversized spline keeps the last heights; remembering it as seen stops a
            // retry every frame, and the next valid edit re-deforms from the kept base.
            let mut seen = applied;
            seen.spline = spline;
            seen.transform = transform;
            set_applied(world, bits, Some(seen));
            false
        }
    }
}

/// Per-frame upkeep: re-deforms every attached spline whose spline or transform changed, then
/// re-places the meshes of every spline whose spline, transform or terrain changed. Work is bounded
/// by the changed splines' footprints ([`MAX_FOOTPRINT_SAMPLES`] each) and instance counts
/// ([`MAX_MESH_INSTANCES`] each).
pub fn frame_effects(world: &mut World) {
    let attached = world
        .get_resource::<TerrainSplines>()
        .is_some_and(|s| !s.applied.is_empty());
    let placed = world
        .get_resource::<TerrainSplineMeshes>()
        .is_some_and(|m| !m.placed.is_empty());
    if !attached && !placed {
        return;
    }
    let _span = tracing::info_span!("terrain_spline.frame_effects").entered();
    let keys: Vec<u64> = world
        .get_resource::<TerrainSplines>()
        .map_or_else(Vec::new, |s| s.applied.keys().copied().collect());
    for bits in keys {
        sync_one(world, bits);
    }
    place_meshes(world);
}

/// The meshes placed along one spline and what they were placed from.
#[derive(Clone, Debug)]
struct PlacedMeshes {
    spline: Spline,
    transform: Affine3A,
    generation: u64,
    prefab: u128,
    instances: Vec<Entity>,
}

/// Mesh instances placed along terrain splines, by spline entity bits. Derived output: the
/// instances are [`Generated`] (never saved) and follow the spline without undo entries of their
/// own.
#[derive(Resource, Debug, Default)]
pub struct TerrainSplineMeshes {
    placed: BTreeMap<u64, PlacedMeshes>,
}

impl TerrainSplineMeshes {
    /// The instances placed along the spline entity `bits`.
    #[must_use]
    pub fn instances(&self, bits: u64) -> &[Entity] {
        self.placed.get(&bits).map_or(&[], |p| p.instances.as_slice())
    }
}

fn despawn_all(world: &mut World, instances: &[Entity]) {
    for e in instances {
        if world.get_entity(*e).is_ok() {
            world.despawn(*e);
        }
    }
}

/// Keeps each attached spline's mesh instances in step with its spline, transform and terrain.
fn place_meshes(world: &mut World) {
    let _span = tracing::info_span!("terrain_spline.place_meshes").entered();
    // Which splines need work, compared in place so an unchanged spline costs no copy.
    let mut stale: Vec<u64> = Vec::new();
    let mut todo: Vec<u64> = Vec::new();
    {
        let applied = world.get_resource::<TerrainSplines>().map(|s| &s.applied);
        let placed = world.get_resource::<TerrainSplineMeshes>().map(|m| &m.placed);
        if let Some(placed) = placed {
            for (bits, p) in placed {
                let keep = applied
                    .and_then(|a| a.get(bits))
                    .is_some_and(|a| mesh_settings(&a.spline).is_some_and(|m| m.prefab == p.prefab));
                if !keep {
                    stale.push(*bits);
                }
            }
        }
        if let Some(applied) = applied {
            for (bits, a) in applied {
                if mesh_settings(&a.spline).is_none() {
                    continue;
                }
                let generation = resolve_entity(world, a.terrain)
                    .and_then(|t| world.get::<TerrainEdits>(t))
                    .map_or(0, TerrainEdits::generation);
                let current = placed.and_then(|p| p.get(bits)).is_some_and(|p| {
                    p.generation == generation
                        && p.transform == a.transform
                        && p.spline == a.spline
                        && p.instances.iter().all(|e| world.get_entity(*e).is_ok())
                });
                if !current {
                    todo.push(*bits);
                }
            }
        }
    }
    for bits in stale {
        let gone = world
            .get_resource_mut::<TerrainSplineMeshes>()
            .and_then(|mut m| m.placed.remove(&bits));
        if let Some(gone) = gone {
            despawn_all(world, &gone.instances);
        }
    }
    for bits in todo {
        let Some(a) = world
            .get_resource::<TerrainSplines>()
            .and_then(|s| s.applied.get(&bits))
            .cloned()
        else {
            continue;
        };
        let Some(settings) = mesh_settings(&a.spline) else {
            continue;
        };
        let terrain = resolve_entity(world, a.terrain);
        let generation = terrain
            .and_then(|t| world.get::<TerrainEdits>(t))
            .map_or(0, TerrainEdits::generation);
        let transforms = mesh_placements(
            &a.spline,
            &a.transform,
            &settings,
            terrain.and_then(|t| world.get::<Terrain>(t)).map(|t| &t.map),
        );
        let generator = resolve_entity(world, bits)
            .and_then(|e| world.get::<EntityGuid>(e))
            .map_or(Guid::NIL, |g| g.0);
        let mut instances: Vec<Entity> = world
            .get_resource_mut::<TerrainSplineMeshes>()
            .and_then(|mut m| m.placed.remove(&bits))
            .map_or_else(Vec::new, |p| p.instances)
            .into_iter()
            .filter(|e| world.get_entity(*e).is_ok())
            .collect();
        if instances.len() > transforms.len() {
            let surplus = instances.split_off(transforms.len());
            despawn_all(world, &surplus);
        }
        for (i, tf) in transforms.iter().enumerate() {
            let global = GlobalTransform(tf.compute_affine());
            if let Some(&e) = instances.get(i) {
                let mut entity = world.entity_mut(e);
                entity.insert((*tf, global));
                if let Some(mut pending) = entity.get_mut::<regia_scene::prefab::PendingPrefab>() {
                    pending.root_transform = Some(*tf);
                }
            } else {
                let e = world
                    .spawn((
                        *tf,
                        global,
                        Generated { generator, run_id: 1 },
                        regia_scene::components::Name::new("Terrain spline mesh"),
                        EntityGuid::new_random(),
                        regia_scene::prefab::PendingPrefab {
                            prefab: settings.prefab,
                            root_transform: Some(*tf),
                            ..Default::default()
                        },
                    ))
                    .id();
                instances.push(e);
            }
        }
        world
            .get_resource_or_insert_with(TerrainSplineMeshes::default)
            .placed
            .insert(
                bits,
                PlacedMeshes {
                    spline: a.spline,
                    transform: a.transform,
                    generation,
                    prefab: settings.prefab,
                    instances,
                },
            );
    }
}

/// One undo entry of a terrain spline edit: the spline, the attached state and the exact height
/// samples before and after. Coalesced point moves keep each step's patch in order.
pub struct TerrainSplineCommand {
    spline: u64,
    terrain: u64,
    spline_before: Option<Spline>,
    spline_after: Option<Spline>,
    applied_before: Option<AppliedSpline>,
    applied_after: Option<AppliedSpline>,
    patches: Vec<HeightPatchUndo>,
    paint: Vec<PaintPatch>,
    neighbors: Vec<NeighborPatch>,
    label: &'static str,
    /// The moved point of a move that later moves of the same point may join.
    coalesce_point: Option<usize>,
}

impl TerrainSplineCommand {
    fn samples(&self) -> usize {
        self.patches.iter().map(|p| p.before.len()).sum::<usize>()
            + self.paint.iter().map(|p| p.before.len()).sum::<usize>()
            + self.neighbors.iter().map(NeighborPatch::samples).sum::<usize>()
    }

    fn restore(&self, world: &mut World, after: bool) {
        if let Some(entity) = resolve_entity(world, self.spline) {
            let spline = if after {
                &self.spline_after
            } else {
                &self.spline_before
            };
            match spline {
                Some(s) => {
                    world.entity_mut(entity).insert(s.clone());
                }
                None => {
                    world.entity_mut(entity).remove::<Spline>();
                }
            }
        }
        if let Some(terrain) =
            resolve_entity(world, self.terrain).filter(|e| world.get::<Terrain>(*e).is_some())
        {
            if !world.entity(terrain).contains::<TerrainEdits>() {
                world.entity_mut(terrain).insert(TerrainEdits::default());
            }
            let mut query = world.query::<(&mut Terrain, &mut TerrainEdits)>();
            if let Ok((mut map, mut edits)) = query.get_mut(world, terrain) {
                if after {
                    for patch in &self.patches {
                        patch.restore(&mut map, &mut edits, false);
                    }
                } else {
                    for patch in self.patches.iter().rev() {
                        patch.restore(&mut map, &mut edits, true);
                    }
                }
            }
            let mut query = world.query::<(&mut TerrainPaint, &mut TerrainEdits)>();
            if let Ok((mut layers, mut edits)) = query.get_mut(world, terrain) {
                if after {
                    for patch in &self.paint {
                        patch.write(&mut layers, &mut edits, true);
                    }
                } else {
                    for patch in self.paint.iter().rev() {
                        patch.write(&mut layers, &mut edits, false);
                    }
                }
            }
        }
        let applied = if after {
            &self.applied_after
        } else {
            &self.applied_before
        };
        // An entity re-spawned by an undo has new bits; the attached state follows it there.
        let key = resolve_entity(world, self.spline).map_or(self.spline, Entity::to_bits);
        if key != self.spline {
            set_applied(world, self.spline, None);
        }
        let mut applied = applied.clone();
        if let (Some(a), Some(terrain)) = (applied.as_mut(), resolve_entity(world, self.terrain)) {
            a.terrain = terrain.to_bits();
        }
        set_applied(world, key, applied);
        if after {
            for patch in &self.neighbors {
                patch.write(world, true);
            }
        } else {
            for patch in self.neighbors.iter().rev() {
                patch.write(world, false);
            }
        }
    }
}

impl EditorCommand for TerrainSplineCommand {
    fn apply(&mut self, world: &mut World) {
        self.restore(world, true);
    }

    fn revert(&mut self, world: &mut World) {
        self.restore(world, false);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<Self>() else {
            return false;
        };
        let joins = self.coalesce_point.is_some()
            && next.coalesce_point == self.coalesce_point
            && next.spline == self.spline
            && next.terrain == self.terrain
            && self.samples() + next.samples() <= MAX_COALESCED_SAMPLES;
        if !joins {
            return false;
        }
        self.spline_after.clone_from(&next.spline_after);
        self.applied_after.clone_from(&next.applied_after);
        self.patches.extend(next.patches.iter().cloned());
        self.paint.extend(next.paint.iter().cloned());
        self.neighbors.extend(next.neighbors.iter().cloned());
        true
    }

    fn description(&self) -> String {
        self.label.to_owned()
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (vec![self.spline, self.terrain], Vec::new())
    }
}

fn read_f32(params: &Value, key: &str) -> Result<Option<f32>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let v = n.as_f64().unwrap_or(f64::NAN) as f32;
            if v.is_finite() && (0.0..=MAX_EXTENT_M).contains(&v) {
                Ok(Some(v))
            } else {
                Err(format!("{key} must be a number from 0 to {MAX_EXTENT_M} meters"))
            }
        }
        Some(_) => Err(format!("{key} must be a number")),
    }
}

fn read_number(params: &Value, key: &str, lo: f32, hi: f32) -> Result<Option<f32>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let v = n.as_f64().unwrap_or(f64::NAN) as f32;
            if v.is_finite() && (lo..=hi).contains(&v) {
                Ok(Some(v))
            } else {
                Err(format!("{key} must be a number from {lo} to {hi}"))
            }
        }
        Some(_) => Err(format!("{key} must be a number")),
    }
}

fn read_layer(params: &Value) -> Result<Option<i64>, String> {
    match params.get("layer") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .filter(|l| (-1..65536).contains(l))
            .map(Some)
            .ok_or_else(|| "layer must be an integer from -1 (none) to 65535".to_owned()),
    }
}

fn read_index(params: &Value, key: &str) -> Result<Option<usize>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| format!("{key} must be a nonnegative integer")),
    }
}

fn read_bool(params: &Value, key: &str) -> Result<bool, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{key} must be true or false")),
    }
}

fn read_vec3(value: &Value, key: &str) -> Result<Vec3, String> {
    let parts = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| format!("{key} needs [x,y,z]"))?;
    let mut out = [0.0_f32; 3];
    for (out, v) in out.iter_mut().zip(parts) {
        *out = v
            .as_f64()
            .map(|v| v as f32)
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("{key} needs finite numbers"))?;
    }
    Ok(Vec3::from_array(out))
}

fn read_entity(world: &World, params: &Value, key: &str) -> Result<Option<Entity>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|bits| resolve_entity(world, bits))
            .map(Some)
            .ok_or_else(|| format!("{key} must be a live entity id")),
    }
}

/// Adds the terrain attributes the spline lacks, giving every point the defaults.
fn declare_attrs(spline: &mut Spline) -> Result<(), String> {
    for (name, default) in [(WIDTH_ATTR, DEFAULT_WIDTH_M), (FALLOFF_ATTR, DEFAULT_FALLOFF_M)] {
        match spline.attr_index(name) {
            Some(i) if spline.attrs[i].ty == SplineAttrType::F32 => {}
            Some(_) => return Err(format!("the spline already declares {name} with another type")),
            None => {
                spline.attrs.push(SplineAttrDecl {
                    name: name.to_owned(),
                    ty: SplineAttrType::F32,
                });
                for point in &mut spline.points {
                    point.values.push(SplineValue::F32(default));
                }
            }
        }
    }
    Ok(())
}

/// Writes the spline-wide attribute `name` to every point, declaring it first when the spline
/// lacks it.
fn set_attr(spline: &mut Spline, name: &str, value: &SplineValue) -> Result<(), String> {
    let i = match spline.attr_index(name) {
        Some(i) if spline.attrs[i].ty == value.ty() => i,
        Some(_) => return Err(format!("the spline already declares {name} with another type")),
        None => {
            spline.attrs.push(SplineAttrDecl {
                name: name.to_owned(),
                ty: value.ty(),
            });
            spline.attrs.len() - 1
        }
    };
    let attrs = &spline.attrs;
    for point in &mut spline.points {
        while point.values.len() < attrs.len() {
            point
                .values
                .push(SplineValue::default_of(attrs[point.values.len()].ty));
        }
        point.values[i] = value.clone();
    }
    Ok(())
}

/// Removes the terrain attributes and their per-point values.
fn remove_attrs(spline: &mut Spline) {
    remove_named(spline, &OWNED_ATTRS);
}

/// Removes the named attributes and their per-point values.
fn remove_named(spline: &mut Spline, names: &[&str]) {
    for name in names {
        if let Some(i) = spline.attr_index(name) {
            spline.attrs.remove(i);
            for point in &mut spline.points {
                if i < point.values.len() {
                    point.values.remove(i);
                }
            }
        }
    }
}

/// Writes width and/or falloff to point `index`, or to every point when `None`.
fn set_extent(
    spline: &mut Spline,
    index: Option<usize>,
    width: Option<f32>,
    falloff: Option<f32>,
) -> Result<(), String> {
    let wi = spline.attr_index(WIDTH_ATTR).ok_or("not a terrain spline")?;
    let fi = spline.attr_index(FALLOFF_ATTR).ok_or("not a terrain spline")?;
    let count = spline.points.len();
    let range = match index {
        Some(i) if i < count => i..i + 1,
        Some(i) => return Err(format!("index {i} is outside the {count} points")),
        None => 0..count,
    };
    for point in &mut spline.points[range] {
        if let (Some(w), Some(slot)) = (width, point.values.get_mut(wi)) {
            *slot = SplineValue::F32(w);
        }
        if let (Some(f), Some(slot)) = (falloff, point.values.get_mut(fi)) {
            *slot = SplineValue::F32(f);
        }
    }
    Ok(())
}

fn rect_json(rect: Option<DirtyRect>) -> Value {
    rect.map_or(Value::Null, |r| {
        json!([
            r.col_start,
            r.row_start,
            r.col_end - r.col_start,
            r.row_end - r.row_start
        ])
    })
}

fn describe(world: &World, entity: Entity) -> Value {
    let bits = entity.to_bits();
    let applied = world.get_resource::<TerrainSplines>().and_then(|s| s.get(bits));
    let points: Vec<Value> = world.get::<Spline>(entity).map_or_else(Vec::new, |s| {
        (0..s.points.len())
            .filter_map(|i| {
                let (width, falloff) = point_extent(s, i)?;
                let p = s.points[i].position;
                Some(json!({"position": [p.x, p.y, p.z], "width": width, "falloff": falloff}))
            })
            .collect()
    });
    let spline = world.get::<Spline>(entity);
    let paint = spline.and_then(paint_settings).map_or(
        Value::Null,
        |(layer, strength)| json!({"layer": layer, "strength": strength}),
    );
    let instances = world
        .get_resource::<TerrainSplineMeshes>()
        .map_or(0, |m| m.instances(bits).len());
    let mesh = spline.and_then(mesh_settings).map_or(Value::Null, |m| {
        json!({
            "prefab": Guid::from_u128(m.prefab).to_string(),
            "spacing": m.spacing,
            "offset": m.offset,
            "instances": instances,
        })
    });
    json!({
        "entity": bits,
        "attached": applied.is_some(),
        "terrain": applied.map(|a| a.terrain),
        "rect": rect_json(applied.and_then(|a| a.rect)),
        "points": points,
        "paint": paint,
        "mesh": mesh,
    })
}

/// Runs one `editor.terrain_spline` operation; both the agent and the editor UI call this.
///
/// # Errors
///
/// A message naming the refused parameter or state; nothing changes then.
pub fn operate(world: &mut World, params: &Value) -> Result<Value, String> {
    let _span = tracing::info_span!("terrain_spline.operate").entered();
    if world
        .get_resource::<crate::terrain_tool::TerrainTool>()
        .is_some_and(crate::terrain_tool::TerrainTool::stroking)
    {
        return Err("finish the active terrain stroke first".into());
    }
    crate::terrain_tool::drain_stroke_log(world);
    let op = params
        .get("op")
        .and_then(Value::as_str)
        .ok_or("op must be attach, set, move_point, insert_point, remove_point, paint, mesh, split, join, detach or get")?;
    let entity = read_entity(world, params, "entity")?.ok_or("entity (the spline entity) is required")?;
    let bits = entity.to_bits();
    if op == "get" {
        return Ok(describe(world, entity));
    }
    // Heights first catch up with a spline another path moved, so this edit starts from them.
    sync_one(world, bits);
    match op {
        "split" => return split(world, entity, params),
        "join" => return join(world, entity, params),
        _ => {}
    }
    let old = world
        .get_resource::<TerrainSplines>()
        .and_then(|s| s.applied.get(&bits))
        .cloned();
    let before = world.get::<Spline>(entity).cloned();
    let width = read_f32(params, "width")?;
    let falloff = read_f32(params, "falloff")?;
    let index = read_index(params, "index")?;
    let mut coalesce_point = None;
    let (label, terrain, after): (&'static str, Entity, Option<Spline>) = match op {
        "attach" => {
            if old.is_some() {
                return Err("the spline is already attached; use set, move_point or detach".into());
            }
            let terrain = match read_entity(world, params, "terrain")? {
                Some(t) => t,
                None => crate::terrain_tool::target_terrain(world).ok_or("no terrain")?,
            };
            if world.get::<Terrain>(terrain).is_none() {
                return Err(format!("entity {} has no terrain", terrain.to_bits()));
            }
            let mut spline = before.clone().unwrap_or_default();
            if let Some(points) = params.get("points") {
                let points = points.as_array().ok_or("points needs [[x,y,z], ...]")?;
                let mut positions = Vec::with_capacity(points.len());
                for p in points {
                    positions.push(read_vec3(p, "points")?);
                }
                spline.points = positions
                    .into_iter()
                    .map(|position| SplinePoint {
                        position,
                        values: spline
                            .attrs
                            .iter()
                            .map(|a| SplineValue::default_of(a.ty))
                            .collect(),
                        ..SplinePoint::default()
                    })
                    .collect();
            }
            if spline.points.len() < 2 {
                return Err("a terrain spline needs at least 2 points (give points)".into());
            }
            declare_attrs(&mut spline)?;
            set_extent(&mut spline, None, width, falloff)?;
            ("Attach terrain spline", terrain, Some(spline))
        }
        "set" | "move_point" | "insert_point" | "remove_point" | "paint" | "mesh" | "detach" => {
            let old = old
                .as_ref()
                .ok_or("the spline is not attached; attach it first")?;
            let terrain =
                resolve_entity(world, old.terrain).ok_or("the spline's terrain no longer exists")?;
            let mut spline = before.clone().ok_or("the entity has no Spline")?;
            let label = match op {
                "set" => {
                    if width.is_none() && falloff.is_none() {
                        return Err("set needs width and/or falloff".into());
                    }
                    set_extent(&mut spline, index, width, falloff)?;
                    "Set terrain spline width"
                }
                "move_point" => {
                    let i = index.ok_or("move_point needs index")?;
                    let position = read_vec3(
                        params.get("position").ok_or("move_point needs position")?,
                        "position",
                    )?;
                    let count = spline.points.len();
                    let point = spline
                        .points
                        .get_mut(i)
                        .ok_or_else(|| format!("index {i} is outside the {count} points"))?;
                    point.position = position;
                    if read_bool(params, "coalesce")? {
                        coalesce_point = Some(i);
                    }
                    "Move terrain spline point"
                }
                "insert_point" => {
                    let i = index.ok_or("insert_point needs index")?;
                    let position = read_vec3(
                        params.get("position").ok_or("insert_point needs position")?,
                        "position",
                    )?;
                    if i > spline.points.len() {
                        return Err(format!("index {i} is past the {} points", spline.points.len()));
                    }
                    let template = spline.points.get(i.saturating_sub(1)).or(spline.points.first());
                    let values = template.map_or_else(Vec::new, |p| p.values.clone());
                    spline.points.insert(
                        i,
                        SplinePoint {
                            position,
                            values,
                            ..SplinePoint::default()
                        },
                    );
                    set_extent(&mut spline, Some(i), width, falloff)?;
                    "Insert terrain spline point"
                }
                "remove_point" => {
                    let i = index.ok_or("remove_point needs index")?;
                    if i >= spline.points.len() {
                        return Err(format!("index {i} is outside the {} points", spline.points.len()));
                    }
                    if spline.points.len() <= 2 {
                        return Err("a terrain spline keeps at least 2 points; detach it instead".into());
                    }
                    spline.points.remove(i);
                    "Remove terrain spline point"
                }
                "paint" => {
                    let layer = read_layer(params)?.ok_or("paint needs layer (-1 paints nothing)")?;
                    let strength = read_number(params, "strength", 0.0, 1.0)?.unwrap_or(1.0);
                    if layer < 0 {
                        remove_named(&mut spline, &[PAINT_LAYER_ATTR, PAINT_STRENGTH_ATTR]);
                    } else {
                        set_attr(&mut spline, PAINT_LAYER_ATTR, &SplineValue::F32(layer as f32))?;
                        set_attr(&mut spline, PAINT_STRENGTH_ATTR, &SplineValue::F32(strength))?;
                    }
                    "Paint terrain spline layer"
                }
                "mesh" => {
                    let prefab = params
                        .get("prefab")
                        .and_then(Value::as_str)
                        .ok_or("mesh needs prefab (a prefab asset id, or \"\" to place nothing)")?;
                    if prefab.trim().is_empty() {
                        remove_named(&mut spline, &[MESH_ATTR, MESH_SPACING_ATTR, MESH_OFFSET_ATTR]);
                    } else {
                        let id = parse_prefab(prefab).ok_or_else(|| {
                            format!("prefab {prefab:?} is not a prefab asset id (32 hex digits)")
                        })?;
                        let spacing = read_number(params, "spacing", MIN_MESH_SPACING_M, MAX_EXTENT_M)?
                            .unwrap_or(DEFAULT_MESH_SPACING_M);
                        let offset =
                            read_number(params, "offset", -MAX_EXTENT_M, MAX_EXTENT_M)?.unwrap_or(0.0);
                        set_attr(
                            &mut spline,
                            MESH_ATTR,
                            &SplineValue::Name(Guid::from_u128(id).to_string()),
                        )?;
                        set_attr(&mut spline, MESH_SPACING_ATTR, &SplineValue::F32(spacing))?;
                        set_attr(&mut spline, MESH_OFFSET_ATTR, &SplineValue::F32(offset))?;
                    }
                    "Place meshes along terrain spline"
                }
                _ => {
                    remove_attrs(&mut spline);
                    "Detach terrain spline"
                }
            };
            (label, terrain, Some(spline))
        }
        other => {
            return Err(format!(
                "unknown op {other}; use attach, set, move_point, insert_point, remove_point, paint, mesh, split, join, detach or get"
            ));
        }
    };
    let (mut command, changed, painted) = edit_command(world, entity, terrain, old, before, after, label)?;
    command.coalesce_point = coalesce_point;
    let rect = command.applied_after.as_ref().and_then(|a| a.rect);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
    Ok(json!({
        "entity": bits,
        "terrain": terrain.to_bits(),
        "changed": changed,
        "painted": painted,
        "rect": rect_json(rect),
        "undoable": true,
    }))
}

/// One re-deform as an undo command: writes the new spline to the entity and the new attached state.
fn edit_command(
    world: &mut World,
    entity: Entity,
    terrain: Entity,
    old: Option<AppliedSpline>,
    before: Option<Spline>,
    after: Option<Spline>,
    label: &'static str,
) -> Result<(TerrainSplineCommand, usize, usize), String> {
    let bits = entity.to_bits();
    let transform = world_transform(world, entity);
    let next = after
        .as_ref()
        .filter(|s| is_terrain_spline(s))
        .map(|s| (s, transform));
    let done = redeform(world, terrain, Some(bits), old.as_ref(), next)?;
    match &after {
        Some(s) => {
            world.entity_mut(entity).insert(s.clone());
        }
        None => {
            world.entity_mut(entity).remove::<Spline>();
        }
    }
    set_applied(world, bits, done.applied.clone());
    Ok((
        TerrainSplineCommand {
            spline: bits,
            terrain: terrain.to_bits(),
            spline_before: before,
            spline_after: after,
            applied_before: old,
            applied_after: done.applied,
            patches: done.patches,
            paint: done.paint,
            neighbors: done.neighbors,
            label,
            coalesce_point: None,
        },
        done.changed,
        done.painted,
    ))
}

/// The attached state, spline and terrain of an attached, open terrain spline.
fn attached(world: &World, entity: Entity) -> Result<(AppliedSpline, Spline, Entity), String> {
    let bits = entity.to_bits();
    let old = world
        .get_resource::<TerrainSplines>()
        .and_then(|s| s.applied.get(&bits))
        .cloned()
        .ok_or_else(|| format!("spline {bits} is not attached; attach it first"))?;
    let terrain = resolve_entity(world, old.terrain).ok_or("the spline's terrain no longer exists")?;
    let spline = world
        .get::<Spline>(entity)
        .cloned()
        .ok_or_else(|| format!("entity {bits} has no Spline"))?;
    if spline.closed {
        return Err("a closed spline has no ends to split or join".into());
    }
    Ok((old, spline, terrain))
}

/// Splits the attached spline at point `index` into two attached splines that share that point:
/// the entity keeps points `0..=index` and a new sibling entity takes the rest. One undo step.
fn split(world: &mut World, entity: Entity, params: &Value) -> Result<Value, String> {
    let (old, spline, terrain) = attached(world, entity)?;
    let n = spline.points.len();
    let i = read_index(params, "index")?.ok_or("split needs index")?;
    if i == 0 || i + 1 >= n {
        return Err(format!(
            "split index must be an inner point, 1 to {}",
            n.saturating_sub(2)
        ));
    }
    let mut head = spline.clone();
    head.points.truncate(i + 1);
    let mut tail = spline.clone();
    tail.points.drain(..i);
    let transform = world_transform(world, entity);
    check_redeform(world, terrain, &head, &transform)?;
    check_redeform(world, terrain, &tail, &transform)?;
    let (first, changed_a, painted_a) = edit_command(
        world,
        entity,
        terrain,
        Some(old),
        Some(spline),
        Some(head),
        "Split terrain spline",
    )?;
    // The new half sits beside the original: same parent, level and placement.
    let local = world.get::<Transform>(entity).copied();
    let global = world.get::<GlobalTransform>(entity).copied();
    let parent = world.get::<ChildOf>(entity).map(ChildOf::parent);
    let level = world.get::<regia_scene::level::LevelMember>(entity).copied();
    let persistent = world.get::<regia_scene::level::Persistent>(entity).is_some();
    let mut e = world.spawn((
        tail.clone(),
        EntityGuid::new_random(),
        regia_scene::components::Name::new("Terrain spline"),
    ));
    let new = e.id();
    if let Some(t) = local {
        e.insert(t);
    }
    if let Some(g) = global {
        e.insert(g);
    }
    if let Some(p) = parent {
        e.insert(ChildOf(p));
    }
    if let Some(l) = level {
        e.insert(l);
    }
    if persistent {
        e.insert(regia_scene::level::Persistent);
    }
    let mut spawned = crate::command::SpawnedRoots {
        entities: vec![new.to_bits()],
        snapshot: None,
    };
    spawned.apply_or_unwind(world);
    let (second, changed_b, painted_b) = edit_command(
        world,
        new,
        terrain,
        None,
        Some(tail.clone()),
        Some(tail),
        "Split terrain spline",
    )?;
    let mut group = CommandGroup::new("Split terrain spline");
    group.push(Box::new(first));
    group.push(Box::new(spawned));
    group.push(Box::new(second));
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(group));
    Ok(json!({
        "entity": entity.to_bits(),
        "new_entity": new.to_bits(),
        "terrain": terrain.to_bits(),
        "changed": changed_a + changed_b,
        "painted": painted_a + painted_b,
        "undoable": true,
    }))
}

/// `p` reversed in direction: the tangents swap and turn around.
fn reversed(mut p: SplinePoint) -> SplinePoint {
    let (tin, tout) = (p.tangent_in, p.tangent_out);
    p.tangent_in = -tout;
    p.tangent_out = -tin;
    p
}

/// Joins the attached spline `other` onto the attached spline `entity` at their closest pair of
/// end points (reversing `other` when that is what meets): `entity` takes every point, `other` is
/// deleted. End points closer than [`JOIN_WELD_M`] become one. One undo step.
fn join(world: &mut World, entity: Entity, params: &Value) -> Result<Value, String> {
    let other = read_entity(world, params, "other")?.ok_or("join needs other (the spline entity to join)")?;
    if other == entity {
        return Err("a spline cannot join itself".into());
    }
    sync_one(world, other.to_bits());
    let (old_a, a, terrain) = attached(world, entity)?;
    let (old_b, b, terrain_b) = attached(world, other)?;
    if terrain != terrain_b {
        return Err("both splines must be attached to the same terrain".into());
    }
    let ta = world_transform(world, entity);
    let tb = world_transform(world, other);
    let to_a = ta.inverse() * tb;
    // Other's points in this entity's space, values remapped by attribute name.
    let map: Vec<Option<usize>> = a.attrs.iter().map(|d| b.attr_index(&d.name)).collect();
    let moved: Vec<SplinePoint> = b
        .points
        .iter()
        .map(|p| {
            let values = a
                .attrs
                .iter()
                .zip(&map)
                .map(|(d, from)| {
                    from.and_then(|j| p.values.get(j))
                        .filter(|v| v.ty() == d.ty)
                        .cloned()
                        .unwrap_or_else(|| SplineValue::default_of(d.ty))
                })
                .collect();
            SplinePoint {
                position: to_a.transform_point3(p.position),
                tangent_in: to_a.transform_vector3(p.tangent_in),
                tangent_out: to_a.transform_vector3(p.tangent_out),
                values,
                ..p.clone()
            }
        })
        .collect();
    let (Some(a0), Some(a1), Some(b0), Some(b1)) = (
        a.points.first(),
        a.points.last(),
        b.points.first(),
        b.points.last(),
    ) else {
        return Err("both splines need points".into());
    };
    let (wa0, wa1) = (ta.transform_point3(a0.position), ta.transform_point3(a1.position));
    let (wb0, wb1) = (tb.transform_point3(b0.position), tb.transform_point3(b1.position));
    let ends = [
        (wa1.distance(wb0), false, false),
        (wa1.distance(wb1), false, true),
        (wa0.distance(wb1), true, false),
        (wa0.distance(wb0), true, true),
    ];
    let (gap, other_first, reverse) = ends
        .iter()
        .copied()
        .min_by(|x, y| x.0.total_cmp(&y.0))
        .unwrap_or(ends[0]);
    let mut b_points = moved;
    if reverse {
        b_points.reverse();
        b_points = b_points.into_iter().map(reversed).collect();
    }
    let mut points = if other_first {
        let mut v = b_points;
        if gap <= JOIN_WELD_M {
            v.pop();
        }
        v.extend(a.points.iter().cloned());
        v
    } else {
        let mut v = a.points.clone();
        let skip = usize::from(gap <= JOIN_WELD_M);
        v.extend(b_points.into_iter().skip(skip));
        v
    };
    if points.len() > MAX_POINTS {
        return Err(format!(
            "the joined spline would have {} points; the limit is {MAX_POINTS}",
            points.len()
        ));
    }
    // Spline-wide settings (every owned attribute after the per-point width and falloff) come
    // from this spline.
    for name in &OWNED_ATTRS[2..] {
        let Some(i) = a.attr_index(name) else { continue };
        let Some(v) = a0.values.get(i) else { continue };
        for p in &mut points {
            if let Some(slot) = p.values.get_mut(i) {
                *slot = v.clone();
            }
        }
    }
    let mut joined = a.clone();
    joined.points = points;
    check_redeform(world, terrain, &joined, &ta)?;
    let mut despawn =
        crate::command::DespawnEntities::prepared(world, vec![other.to_bits()]).map_err(|err| err.reason)?;
    // The other spline gives its ground back, then its entity goes.
    let restored = redeform(world, terrain, Some(other.to_bits()), Some(&old_b), None)?;
    set_applied(world, other.to_bits(), None);
    let remove = TerrainSplineCommand {
        spline: other.to_bits(),
        terrain: terrain.to_bits(),
        spline_before: Some(b.clone()),
        spline_after: Some(b),
        applied_before: Some(old_b),
        applied_after: None,
        patches: restored.patches,
        paint: restored.paint,
        neighbors: restored.neighbors,
        label: "Join terrain splines",
        coalesce_point: None,
    };
    despawn.apply_or_unwind(world);
    // Re-read the survivor's attached state after removing `other`, since overlapping samples were
    // updated when `other` gave its ground back.
    let old_a = world
        .get_resource::<TerrainSplines>()
        .and_then(|s| s.applied.get(&entity.to_bits()))
        .cloned()
        .unwrap_or(old_a);
    let (keep, changed_a, painted_a) = edit_command(
        world,
        entity,
        terrain,
        Some(old_a),
        Some(a),
        Some(joined),
        "Join terrain splines",
    )?;
    let mut group = CommandGroup::new("Join terrain splines");
    group.push(Box::new(remove));
    group.push(Box::new(despawn));
    group.push(Box::new(keep));
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(group));
    Ok(json!({
        "entity": entity.to_bits(),
        "removed": other.to_bits(),
        "terrain": terrain.to_bits(),
        "changed": changed_a + restored.changed,
        "painted": painted_a + restored.painted,
        "undoable": true,
    }))
}

fn handler(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    operate(world, params).map_err(|message| RpcError {
        code: regia_agent::protocol::INVALID_PARAMS,
        message,
        data: Some(
            json!({"code": ERROR_CODE, "reason": ERROR_CODE, "hint": "see book/agents/terrain-splines.md"}),
        ),
    })
}

/// Schema and dispatch handler of `editor.terrain_spline`.
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.terrain_spline",
            tool: "terrain_spline",
            description: "Attach a spline to a terrain as a road that flattens the ground under it, edit its points, width and falloff, paint a layer under it, place a prefab along it, split or join it, or detach it; each edit re-deforms the terrain and is one undo step.",
            params: &[
                ParamSchema {
                    name: "op",
                    kind: "string",
                    required: true,
                    description: "attach | set | move_point | insert_point | remove_point | paint | mesh | split | join | detach | get.",
                },
                ParamSchema {
                    name: "entity",
                    kind: "integer",
                    required: true,
                    description: "The spline entity id.",
                },
                ParamSchema {
                    name: "terrain",
                    kind: "integer",
                    required: false,
                    description: "attach: terrain id; default selected terrain.",
                },
                ParamSchema {
                    name: "points",
                    kind: "array",
                    required: false,
                    description: "attach: [[x,y,z], ...] control points in the entity's space, at least 2; default the existing spline.",
                },
                ParamSchema {
                    name: "width",
                    kind: "number",
                    required: false,
                    description: "Full road width in meters, 0 to 1000; attach default 6.",
                },
                ParamSchema {
                    name: "falloff",
                    kind: "number",
                    required: false,
                    description: "Blend distance beyond each road edge in meters, 0 to 1000; attach default 4.",
                },
                ParamSchema {
                    name: "index",
                    kind: "integer",
                    required: false,
                    description: "Point index: set (default every point), move_point, insert_point (insert before), remove_point, split (an inner point, shared by both halves).",
                },
                ParamSchema {
                    name: "position",
                    kind: "array",
                    required: false,
                    description: "move_point and insert_point: [x,y,z] in the entity's space.",
                },
                ParamSchema {
                    name: "coalesce",
                    kind: "boolean",
                    required: false,
                    description: "move_point: join the previous coalescing move of the same point into one undo step (a drag).",
                },
                ParamSchema {
                    name: "layer",
                    kind: "integer",
                    required: false,
                    description: "paint: terrain layer index painted under the road, -1 paints nothing.",
                },
                ParamSchema {
                    name: "strength",
                    kind: "number",
                    required: false,
                    description: "paint: layer weight under the road, 0 to 1; default 1.",
                },
                ParamSchema {
                    name: "prefab",
                    kind: "string",
                    required: false,
                    description: "mesh: prefab asset id (32 hex digits, optional guid: prefix) placed along the spline; \"\" places nothing.",
                },
                ParamSchema {
                    name: "spacing",
                    kind: "number",
                    required: false,
                    description: "mesh: meters between placed meshes along the curve, 0.5 to 1000; default 10.",
                },
                ParamSchema {
                    name: "offset",
                    kind: "number",
                    required: false,
                    description: "mesh: sideways offset of placed meshes in meters, -1000 to 1000, positive to the curve's right; default 0.",
                },
                ParamSchema {
                    name: "other",
                    kind: "integer",
                    required: false,
                    description: "join: the attached spline entity joined onto entity at their nearest ends and then deleted.",
                },
            ],
            result: "{entity,terrain,changed,painted,rect,undoable} | split: {entity,new_entity,terrain,changed,painted,undoable} | join: {entity,removed,terrain,changed,painted,undoable} | get: {entity,attached,terrain,rect,points:[{position,width,falloff}],paint:{layer,strength}|null,mesh:{prefab,spacing,offset,instances}|null}",
            mutating: true,
            permission: Permission::EditScene,
        },
        handler,
    )]
}

/// Session view state of the terrain spline panel: the values its next edit sends. View state,
/// never on the undo stack; the edits themselves go through [`operate`].
#[derive(Resource, Clone, Debug)]
pub struct TerrainSplinePanel {
    /// The chosen point: set (with `whole` off), insert after, remove and split use it.
    pub index: u32,
    /// Apply width and falloff to every point rather than the chosen one.
    pub whole: bool,
    /// Full road width in meters.
    pub width: f32,
    /// Falloff beyond each edge in meters.
    pub falloff: f32,
    /// Painted layer index, -1 for none.
    pub layer: i32,
    /// Painted weight, 0 to 1.
    pub strength: f32,
    /// Prefab asset id placed along the road, empty for none.
    pub prefab: String,
    /// Meters between placed meshes.
    pub spacing: f32,
    /// Sideways offset of placed meshes in meters.
    pub offset: f32,
    /// Last operation result or validation error.
    pub message: String,
    shown: Option<u64>,
    action_frame: Option<u64>,
}

impl Default for TerrainSplinePanel {
    fn default() -> Self {
        Self {
            index: 0,
            whole: true,
            width: DEFAULT_WIDTH_M,
            falloff: DEFAULT_FALLOFF_M,
            layer: -1,
            strength: 1.0,
            prefab: String::new(),
            spacing: DEFAULT_MESH_SPACING_M,
            offset: 0.0,
            message: String::new(),
            shown: None,
            action_frame: None,
        }
    }
}

impl TerrainSplinePanel {
    /// Takes the fields from `spline` (the chosen point's extent and the spline-wide settings).
    fn load(&mut self, spline: &Spline) {
        let last = spline.points.len().saturating_sub(1);
        self.index = self.index.min(u32::try_from(last).unwrap_or(u32::MAX));
        if let Some((width, falloff)) = point_extent(spline, self.index as usize) {
            self.width = width;
            self.falloff = falloff;
        }
        (self.layer, self.strength) = paint_settings(spline).map_or((-1, 1.0), |(layer, strength)| {
            (i32::try_from(layer).unwrap_or(-1), strength)
        });
        match mesh_settings(spline) {
            Some(m) => {
                self.prefab = Guid::from_u128(m.prefab).to_string();
                self.spacing = m.spacing;
                self.offset = m.offset;
            }
            None => self.prefab.clear(),
        }
    }

    /// The `editor.terrain_spline` call one panel button makes.
    fn params(&self, op: &str, entity: u64, other: Option<u64>, spline: &Spline) -> Value {
        let index = self.index as usize;
        match op {
            "attach" => json!({"op": op, "entity": entity, "width": self.width, "falloff": self.falloff}),
            "set" if self.whole => {
                json!({"op": op, "entity": entity, "width": self.width, "falloff": self.falloff})
            }
            "set" => {
                json!({"op": op, "entity": entity, "index": index, "width": self.width, "falloff": self.falloff})
            }
            "insert_point" => {
                // Halfway to the next point; past the last one, one more step along the last segment.
                let n = spline.points.len();
                let at = index.min(n.saturating_sub(1));
                let here = spline.points.get(at).map_or(Vec3::ZERO, |p| p.position);
                let position = match (
                    spline.points.get(at + 1),
                    at.checked_sub(1).and_then(|i| spline.points.get(i)),
                ) {
                    (Some(next), _) => (here + next.position) * 0.5,
                    (None, Some(prev)) => here + (here - prev.position),
                    (None, None) => here + Vec3::X,
                };
                json!({"op": op, "entity": entity, "index": at + 1,
                       "position": [position.x, position.y, position.z]})
            }
            "remove_point" | "split" => json!({"op": op, "entity": entity, "index": index}),
            "paint" => json!({"op": op, "entity": entity, "layer": self.layer, "strength": self.strength}),
            "mesh" if self.prefab.trim().is_empty() => json!({"op": op, "entity": entity, "prefab": ""}),
            "mesh" => json!({"op": op, "entity": entity, "prefab": self.prefab.trim(),
                             "spacing": self.spacing, "offset": self.offset}),
            "join" => json!({"op": op, "entity": entity, "other": other}),
            _ => json!({"op": op, "entity": entity}),
        }
    }
}

/// One labelled number field with its accessible name.
fn number_field<T: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    value: &mut T,
    range: std::ops::RangeInclusive<T>,
    name: &str,
    suffix: &str,
) {
    let response = ui.add(
        egui::DragValue::new(value)
            .range(range)
            .prefix(format!("{name} "))
            .suffix(suffix),
    );
    crate::a11y_audit::named_drag_value(response, name, value.to_f64());
}

/// The Terrain panel's spline section: the selected spline's road settings and its edits.
pub fn panel(ui: &mut egui::Ui, world: &mut World) {
    use crate::agent_parity::{self as parity, action_button};
    let _span = tracing::info_span!("terrain_spline.panel").entered();
    ui.separator();
    ui.heading(tr!("ed-terrain-spline-heading", "Terrain splines"));
    let (primary, selected) = world
        .get_resource::<crate::selection::Selection>()
        .map_or((None, Vec::new()), |s| (s.primary(), s.entities().to_vec()));
    let Some((entity, spline)) = primary.and_then(|e| world.get::<Spline>(e).map(|s| (e, s.clone()))) else {
        ui.label(tr!(
            "ed-terrain-spline-select-a-spline",
            "Select a spline entity to use it as a road on the terrain."
        ));
        return;
    };
    let bits = entity.to_bits();
    let other = selected
        .iter()
        .copied()
        .find(|e| *e != entity && world.get::<Spline>(*e).is_some())
        .map(Entity::to_bits);
    let attached = world
        .get_resource::<TerrainSplines>()
        .is_some_and(|s| s.get(bits).is_some());
    let mut state = world
        .get_resource_or_insert_with(TerrainSplinePanel::default)
        .clone();
    if state.shown != Some(bits) {
        state.load(&spline);
        state.shown = Some(bits);
    }
    let points = spline.points.len();
    ui.label(if attached {
        tr!(
            "ed-terrain-spline-attached",
            "Road on the terrain, { $points } points",
            points = points
        )
    } else {
        tr!(
            "ed-terrain-spline-not-attached",
            "Not a road yet, { $points } points",
            points = points
        )
    });
    let last = u32::try_from(points.saturating_sub(1)).unwrap_or(u32::MAX);
    number_field(
        ui,
        &mut state.index,
        0..=last,
        &tr!("ed-terrain-spline-point", "Point"),
        "",
    );
    ui.horizontal_wrapped(|ui| {
        number_field(
            ui,
            &mut state.width,
            0.0..=MAX_EXTENT_M,
            &tr!("ed-terrain-spline-width", "Width"),
            " m",
        );
        number_field(
            ui,
            &mut state.falloff,
            0.0..=MAX_EXTENT_M,
            &tr!("ed-terrain-spline-falloff", "Falloff"),
            " m",
        );
        ui.checkbox(
            &mut state.whole,
            tr!("ed-terrain-spline-every-point", "Every point"),
        );
    });
    ui.horizontal_wrapped(|ui| {
        number_field(
            ui,
            &mut state.layer,
            -1..=65535,
            &tr!("ed-terrain-spline-paint-layer", "Paint layer"),
            "",
        );
        ui.add(
            egui::Slider::new(&mut state.strength, 0.0..=1.0)
                .text(tr!("ed-terrain-spline-paint-strength", "Paint strength")),
        );
    });
    let prefab_label = ui.label(tr!("ed-terrain-spline-mesh-prefab", "Mesh prefab id"));
    ui.add(crate::controls::floor_text_line(ui, &mut state.prefab))
        .labelled_by(prefab_label.id);
    ui.horizontal_wrapped(|ui| {
        number_field(
            ui,
            &mut state.spacing,
            MIN_MESH_SPACING_M..=MAX_EXTENT_M,
            &tr!("ed-terrain-spline-mesh-spacing", "Spacing"),
            " m",
        );
        number_field(
            ui,
            &mut state.offset,
            -MAX_EXTENT_M..=MAX_EXTENT_M,
            &tr!("ed-terrain-spline-mesh-offset", "Offset"),
            " m",
        );
    });
    let mut op = None;
    ui.horizontal_wrapped(|ui| {
        if !attached && action_button(ui, &parity::TERRAIN_SPLINE_ATTACH).clicked() {
            op = Some("attach");
        }
        ui.add_enabled_ui(attached, |ui| {
            for (action, name) in [
                (&parity::TERRAIN_SPLINE_SET, "set"),
                (&parity::TERRAIN_SPLINE_INSERT, "insert_point"),
                (&parity::TERRAIN_SPLINE_REMOVE, "remove_point"),
                (&parity::TERRAIN_SPLINE_PAINT, "paint"),
                (&parity::TERRAIN_SPLINE_MESH, "mesh"),
                (&parity::TERRAIN_SPLINE_SPLIT, "split"),
            ] {
                if action_button(ui, action).clicked() {
                    op = Some(name);
                }
            }
            ui.add_enabled_ui(other.is_some(), |ui| {
                if action_button(ui, &parity::TERRAIN_SPLINE_JOIN).clicked() {
                    op = Some("join");
                }
            });
            if action_button(ui, &parity::TERRAIN_SPLINE_DETACH).clicked() {
                op = Some("detach");
            }
        });
    });
    // egui can lay the panel out twice in one frame; an edit runs once per frame.
    let frame = ui.ctx().cumulative_frame_nr();
    let run = op.filter(|_| state.action_frame != Some(frame));
    if run.is_some() {
        state.action_frame = Some(frame);
    }
    ui.label(&state.message);
    let params = run.map(|op| state.params(op, bits, other, &spline));
    world.insert_resource(state);
    if let Some(params) = params {
        let result = operate(world, &params);
        let mut state = world.resource_mut::<TerrainSplinePanel>();
        state.message = result.map_or_else(|e| e, |v| v.to_string());
        state.shown = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_terrain(side: u32, world_width: f32, height: u16) -> Terrain {
        let hf = regia_asset::Heightfield {
            width: side,
            height: side,
            samples: vec![height; (side * side) as usize],
        };
        Terrain::new(
            &hf,
            world_width,
            100.0,
            0.0,
            regia_terrain::CdlodConfig::default(),
            2,
            regia_terrain::TerrainLayers::default(),
        )
        .expect("terrain")
    }

    fn road(points: &[[f32; 3]], width: f32, falloff: f32) -> Spline {
        let mut s = Spline::through(points.iter().map(|p| Vec3::from_array(*p)));
        declare_attrs(&mut s).expect("attrs");
        set_extent(&mut s, None, Some(width), Some(falloff)).expect("extent");
        s
    }

    fn heights(world: &World, terrain: Entity) -> Vec<f32> {
        world
            .get::<Terrain>(terrain)
            .expect("terrain")
            .map
            .heights()
            .to_vec()
    }

    fn at(world: &World, terrain: Entity, x: f32, z: f32) -> f32 {
        let map = &world.get::<Terrain>(terrain).expect("terrain").map;
        let [c, r] = map.world_to_grid(x, z);
        map.height_at_sample(c.round() as i64, r.round() as i64)
    }

    #[test]
    fn profile_weight_is_one_inside_and_smooth_to_zero_across_falloff() {
        assert_eq!(profile_weight(0.0, 3.0, 4.0), 1.0);
        assert_eq!(profile_weight(3.0, 3.0, 4.0), 1.0);
        assert_eq!(profile_weight(5.0, 3.0, 4.0), 0.5);
        assert_eq!(profile_weight(7.0, 3.0, 4.0), 0.0);
        assert_eq!(profile_weight(3.5, 3.0, 0.0), 0.0);
        let a = profile_weight(4.0, 3.0, 4.0);
        let b = profile_weight(6.0, 3.0, 4.0);
        assert!(a > 0.5 && a < 1.0 && b > 0.0 && b < 0.5, "{a} {b}");
    }

    #[test]
    fn road_flattens_inside_width_and_blends_across_falloff() {
        // 65 x 65 samples over 64 m: one sample per meter, centered on the origin; base 50 m.
        let t = flat_terrain(65, 64.0, 32768);
        let map = &t.map;
        let base_h = map.height_at_sample(0, 0);
        let s = road(&[[-30.0, 40.0, 0.0], [30.0, 40.0, 0.0]], 6.0, 4.0);
        let prof = profile(&s, &Affine3A::IDENTITY, 1.0);
        let rect = footprint(map, &prof).expect("on the map");
        let base: Vec<f32> = (rect.row_start..rect.row_end)
            .flat_map(|r| (rect.col_start..rect.col_end).map(move |c| (c, r)))
            .map(|(c, r)| map.height_at_sample(c.into(), r.into()))
            .collect();
        let out = deform(map, &prof, rect, &base);
        let get = |x: f32, z: f32| {
            let [c, r] = map.world_to_grid(x, z);
            out[index_in(rect, c.round() as u32, r.round() as u32)]
        };
        assert_eq!(get(0.0, 0.0), 40.0);
        assert_eq!(get(0.0, 3.0), 40.0);
        assert_eq!(get(0.0, -3.0), 40.0);
        let mid = get(0.0, 5.0);
        assert!(
            (mid - (base_h + (40.0 - base_h) * 0.5)).abs() < 1e-3,
            "{mid} {base_h}"
        );
        assert_eq!(get(0.0, 7.0).to_bits(), base_h.to_bits());
        let [_, far_row] = map.world_to_grid(0.0, 12.0);
        let far_row = far_row.round() as u32;
        assert!(
            far_row < rect.row_start || far_row >= rect.row_end,
            "a sample past width/2 + falloff is outside the footprint: {far_row} {rect:?}"
        );
    }

    fn world_with_road() -> (World, Entity, Entity, Vec<f32>) {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        let terrain = world.spawn(flat_terrain(65, 64.0, 32768)).id();
        let original = heights(&world, terrain);
        let spline = world.spawn_empty().id();
        operate(
            &mut world,
            &json!({"op": "attach", "entity": spline.to_bits(), "terrain": terrain.to_bits(),
                    "points": [[-30.0, 40.0, 0.0], [0.0, 40.0, 0.0], [30.0, 40.0, 0.0]],
                    "width": 6.0, "falloff": 4.0}),
        )
        .expect("attach");
        (world, terrain, spline, original)
    }

    #[test]
    fn moving_a_point_restores_the_area_left_and_flattens_the_new_one() {
        let (mut world, terrain, spline, original) = world_with_road();
        assert_eq!(at(&world, terrain, 0.0, 0.0), 40.0);
        let result = operate(
            &mut world,
            &json!({"op": "move_point", "entity": spline.to_bits(), "index": 1, "position": [0.0, 40.0, 20.0]}),
        )
        .expect("move");
        assert!(result["changed"].as_u64().is_some_and(|c| c > 0), "{result}");
        // The old road center between the end points is far from the bent road now.
        let base_h = original[0];
        assert_eq!(at(&world, terrain, 0.0, 0.0).to_bits(), base_h.to_bits());
        assert_eq!(at(&world, terrain, 0.0, 20.0), 40.0);
        // Moving it back gives the first road's heights bit for bit.
        let first_road = {
            let (w, t, _, _) = world_with_road();
            heights(&w, t)
        };
        operate(
            &mut world,
            &json!({"op": "move_point", "entity": spline.to_bits(), "index": 1, "position": [0.0, 40.0, 0.0]}),
        )
        .expect("move back");
        assert_eq!(heights(&world, terrain), first_road);
    }

    #[test]
    fn undo_and_redo_restore_heights_bit_for_bit() {
        let (mut world, terrain, spline, original) = world_with_road();
        let attached = heights(&world, terrain);
        operate(
            &mut world,
            &json!({"op": "move_point", "entity": spline.to_bits(), "index": 1, "position": [0.0, 30.0, 20.0]}),
        )
        .expect("move");
        let moved = heights(&world, terrain);
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert_eq!(stack.undo_depth(), 2);
        assert!(stack.undo(&mut world));
        assert_eq!(heights(&world, terrain), attached);
        assert!(stack.undo(&mut world));
        assert_eq!(heights(&world, terrain), original);
        assert!(world.get::<Spline>(spline).is_none());
        assert!(world.resource::<TerrainSplines>().is_empty());
        assert!(stack.redo(&mut world));
        assert!(stack.redo(&mut world));
        assert_eq!(heights(&world, terrain), moved);
        world.insert_resource(stack);
    }

    #[test]
    fn coalesced_moves_are_one_undo_step() {
        let (mut world, terrain, spline, _) = world_with_road();
        let attached = heights(&world, terrain);
        for z in [5.0, 10.0, 15.0] {
            operate(
                &mut world,
                &json!({"op": "move_point", "entity": spline.to_bits(), "index": 1,
                        "position": [0.0, 40.0, z], "coalesce": true}),
            )
            .expect("drag");
        }
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert_eq!(stack.undo_depth(), 2);
        assert!(stack.undo(&mut world));
        assert_eq!(heights(&world, terrain), attached);
        world.insert_resource(stack);
    }

    #[test]
    fn foreign_edits_under_the_road_are_kept_by_a_redeform() {
        let (mut world, terrain, spline, original) = world_with_road();
        // A sculpt raises one falloff sample by 1 m; a move re-deforms over it, a detach restores.
        let [c, r] = world
            .get::<Terrain>(terrain)
            .expect("t")
            .map
            .world_to_grid(10.0, 5.0);
        let (c, r) = (c.round() as u32, r.round() as u32);
        let cell = DirtyRect {
            col_start: c,
            col_end: c + 1,
            row_start: r,
            row_end: r + 1,
        };
        {
            let mut t = world.get_mut::<Terrain>(terrain).expect("t");
            let now = t.map.height_at_sample(c.into(), r.into());
            assert!(now != original[0], "the sample is under the falloff");
            regia_terrain::edit::write_height_samples(&mut t.map, cell, &[now + 1.0]);
        }
        operate(
            &mut world,
            &json!({"op": "move_point", "entity": spline.to_bits(), "index": 1, "position": [0.0, 40.0, 2.0]}),
        )
        .expect("move");
        operate(&mut world, &json!({"op": "detach", "entity": spline.to_bits()})).expect("detach");
        let map = &world.get::<Terrain>(terrain).expect("t").map;
        let bumped = map.height_at_sample(c.into(), r.into());
        assert!((bumped - (original[0] + 1.0)).abs() < 1e-3, "{bumped}");
        let others = heights(&world, terrain)
            .iter()
            .enumerate()
            .filter(|(i, h)| h.to_bits() != original[*i].to_bits())
            .count();
        assert_eq!(others, 1, "detach restores every sample except the sculpted one");
    }

    #[test]
    fn frame_effects_redeform_a_spline_moved_by_another_path() {
        let (mut world, terrain, spline, original) = world_with_road();
        let mut s = world.get::<Spline>(spline).expect("spline").clone();
        s.points[1].position = Vec3::new(0.0, 40.0, 20.0);
        world.entity_mut(spline).insert(s);
        let depth = world.resource::<UndoStack>().undo_depth();
        frame_effects(&mut world);
        assert_eq!(at(&world, terrain, 0.0, 20.0), 40.0);
        assert_eq!(at(&world, terrain, 0.0, 0.0).to_bits(), original[0].to_bits());
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
        // A second pass with nothing changed writes nothing.
        let generation = world.get::<TerrainEdits>(terrain).expect("edits").generation();
        frame_effects(&mut world);
        assert_eq!(
            world.get::<TerrainEdits>(terrain).expect("edits").generation(),
            generation
        );
    }

    #[test]
    fn frame_effects_follow_the_spline_entity_transform() {
        let (mut world, terrain, spline, original) = world_with_road();
        world
            .entity_mut(spline)
            .insert(GlobalTransform(Affine3A::from_translation(Vec3::new(
                0.0, 0.0, 15.0,
            ))));
        frame_effects(&mut world);
        assert_eq!(at(&world, terrain, 0.0, 15.0), 40.0);
        assert_eq!(at(&world, terrain, 0.0, 0.0).to_bits(), original[0].to_bits());
    }

    #[test]
    fn refused_edits_change_nothing() {
        let (mut world, terrain, spline, _) = world_with_road();
        let before = heights(&world, terrain);
        let depth = world.resource::<UndoStack>().undo_depth();
        for params in [
            json!({"op": "move_point", "entity": spline.to_bits(), "index": 9, "position": [0.0, 0.0, 0.0]}),
            json!({"op": "set", "entity": spline.to_bits(), "width": -1.0}),
            json!({"op": "set", "entity": spline.to_bits(), "width": "wide"}),
            json!({"op": "move_point", "entity": spline.to_bits(), "index": 0, "position": [0.0, 0.0, 0.0], "coalesce": 1}),
            json!({"op": "attach", "entity": spline.to_bits()}),
            json!({"op": "fly", "entity": spline.to_bits()}),
            json!({"op": "set", "entity": 1_u64 << 40, "width": 2.0}),
        ] {
            assert!(operate(&mut world, &params).is_err(), "{params}");
        }
        operate(
            &mut world,
            &json!({"op": "remove_point", "entity": spline.to_bits(), "index": 0}),
        )
        .expect("3 to 2");
        assert!(
            operate(
                &mut world,
                &json!({"op": "remove_point", "entity": spline.to_bits(), "index": 0})
            )
            .is_err(),
            "keeps 2 points"
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        assert_eq!(heights(&world, terrain), before);
        world.insert_resource(stack);
    }

    fn layer_at(world: &World, terrain: Entity, layer: u32, x: f32, z: f32) -> u8 {
        let map = &world.get::<Terrain>(terrain).expect("terrain").map;
        let [c, r] = map.world_to_grid(x, z);
        world
            .get::<TerrainPaint>(terrain)
            .expect("paint")
            .0
            .get(layer, c.round() as u32, r.round() as u32)
    }

    fn layer_sum(world: &World, terrain: Entity, layer: u32) -> u64 {
        let paint = &world.get::<TerrainPaint>(terrain).expect("paint").0;
        (0..paint.height())
            .flat_map(|r| (0..paint.width()).map(move |c| (c, r)))
            .map(|(c, r)| u64::from(paint.get(layer, c, r)))
            .sum()
    }

    /// The road of [`world_with_road`] over a terrain with two layer planes, painting layer 1.
    fn world_with_painted_road() -> (World, Entity, Entity) {
        let (mut world, terrain, spline, _) = world_with_road();
        world.init_resource::<AppTypeRegistry>();
        let layers = regia_terrain::LayerWeightMap::new(65, 65, 2).expect("layers");
        world.entity_mut(terrain).insert(TerrainPaint(layers));
        let result = operate(
            &mut world,
            &json!({"op": "paint", "entity": spline.to_bits(), "layer": 1, "strength": 1.0}),
        )
        .expect("paint");
        assert!(result["painted"].as_u64().is_some_and(|n| n > 0), "{result}");
        (world, terrain, spline)
    }

    #[test]
    fn road_paints_its_layer_and_undo_restores_it() {
        let (mut world, terrain, _) = world_with_painted_road();
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 0.0), 255);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 3.0), 255);
        assert!(
            (127..=128).contains(&layer_at(&world, terrain, 1, 0.0, 5.0)),
            "half way across the falloff"
        );
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 7.0), 0);
        assert_eq!(
            layer_sum(&world, terrain, 0),
            0,
            "only the named layer is painted"
        );
        let painted = layer_sum(&world, terrain, 1);
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        assert_eq!(layer_sum(&world, terrain, 1), 0);
        assert!(stack.redo(&mut world));
        assert_eq!(layer_sum(&world, terrain, 1), painted);
        world.insert_resource(stack);
    }

    #[test]
    fn painted_layer_follows_a_moved_point_and_detach_restores_it() {
        let (mut world, terrain, spline) = world_with_painted_road();
        operate(
            &mut world,
            &json!({"op": "move_point", "entity": spline.to_bits(), "index": 1, "position": [0.0, 40.0, 20.0]}),
        )
        .expect("move");
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 0.0), 0);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 20.0), 255);
        // A spline moved by another path repaints too.
        let mut s = world.get::<Spline>(spline).expect("spline").clone();
        s.points[1].position = Vec3::new(0.0, 40.0, -20.0);
        world.entity_mut(spline).insert(s);
        frame_effects(&mut world);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 20.0), 0);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, -20.0), 255);
        operate(
            &mut world,
            &json!({"op": "paint", "entity": spline.to_bits(), "layer": 0, "strength": 0.5}),
        )
        .expect("other layer");
        assert_eq!(layer_sum(&world, terrain, 1), 0, "the old layer is given back");
        assert!(
            (127..=128).contains(&layer_at(&world, terrain, 0, 0.0, -20.0)),
            "strength 0.5"
        );
        operate(&mut world, &json!({"op": "detach", "entity": spline.to_bits()})).expect("detach");
        assert_eq!(layer_sum(&world, terrain, 0), 0);
        assert_eq!(layer_sum(&world, terrain, 1), 0);
    }

    #[test]
    fn paint_refuses_a_missing_layer_or_layer_map() {
        let (mut world, terrain, spline, _) = world_with_road();
        let before = heights(&world, terrain);
        let depth = world.resource::<UndoStack>().undo_depth();
        let paint = json!({"op": "paint", "entity": spline.to_bits(), "layer": 1});
        assert!(operate(&mut world, &paint).is_err(), "no layer map");
        let layers = regia_terrain::LayerWeightMap::new(65, 65, 1).expect("layers");
        world.entity_mut(terrain).insert(TerrainPaint(layers));
        assert!(operate(&mut world, &paint).is_err(), "layer 1 of 1");
        for bad in [
            json!({"op": "paint", "entity": spline.to_bits(), "layer": -2}),
            json!({"op": "paint", "entity": spline.to_bits(), "layer": 0, "strength": 2.0}),
            json!({"op": "mesh", "entity": spline.to_bits(), "prefab": "not-an-id"}),
            json!({"op": "mesh", "entity": spline.to_bits(), "prefab": "0123456789abcdef0123456789abcdef", "spacing": 0.1}),
        ] {
            assert!(operate(&mut world, &bad).is_err(), "{bad}");
        }
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
        assert_eq!(heights(&world, terrain), before);
    }

    const PREFAB: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn mesh_placements_follow_spacing_offset_and_ground() {
        let t = flat_terrain(65, 64.0, 32768);
        let s = road(&[[-30.0, 40.0, 0.0], [30.0, 40.0, 0.0]], 6.0, 4.0);
        let settings = MeshSettings {
            prefab: 7,
            spacing: 10.0,
            offset: 2.0,
        };
        let placed = mesh_placements(&s, &Affine3A::IDENTITY, &settings, Some(&t.map));
        assert_eq!(placed.len(), 7);
        let ground = t.map.sample_bilinear(0.0, 2.0);
        for (i, tf) in placed.iter().enumerate() {
            let x = -30.0 + 10.0 * i as f32;
            assert!((tf.translation.x - x).abs() < 1e-2, "{i} {:?}", tf.translation);
            assert!(
                (tf.translation.z - 2.0).abs() < 1e-3,
                "offset toward +Z (right of +X)"
            );
            assert!((tf.translation.y - ground).abs() < 1e-3, "stands on the ground");
            let ahead = tf.rotation * Vec3::Z;
            assert!(
                ahead.distance(Vec3::X) < 1e-4,
                "local +Z follows the curve: {ahead}"
            );
        }
        let far = mesh_placements(&s, &Affine3A::IDENTITY, &settings, None);
        assert!(
            (far[0].translation.y - 40.0).abs() < 1e-4,
            "without a map it stays on the curve"
        );
        let dense = MeshSettings {
            spacing: MIN_MESH_SPACING_M,
            ..settings
        };
        let long = road(
            &[[-30.0, 40.0, 0.0], [30.0, 40.0, 0.0], [30.0, 40.0, 900.0]],
            6.0,
            4.0,
        );
        assert_eq!(
            mesh_placements(&long, &Affine3A::IDENTITY, &dense, None).len(),
            MAX_MESH_INSTANCES
        );
    }

    fn instances(world: &World, spline: Entity) -> Vec<Entity> {
        world
            .get_resource::<TerrainSplineMeshes>()
            .map_or_else(Vec::new, |m| m.instances(spline.to_bits()).to_vec())
    }

    #[test]
    fn frame_effects_place_follow_and_remove_meshes() {
        let (mut world, _terrain, spline, _) = world_with_road();
        operate(
            &mut world,
            &json!({"op": "mesh", "entity": spline.to_bits(), "prefab": format!("guid:{PREFAB}"), "spacing": 10.0}),
        )
        .expect("mesh");
        frame_effects(&mut world);
        let placed = instances(&world, spline);
        assert_eq!(placed.len(), 7);
        let prefab = PREFAB.parse::<Guid>().expect("guid").as_u128();
        for e in &placed {
            let pending = world
                .get::<regia_scene::prefab::PendingPrefab>(*e)
                .expect("pending prefab");
            assert_eq!(pending.prefab, prefab);
            assert!(
                world.get::<Generated>(*e).is_some(),
                "derived output is never saved"
            );
        }
        let last = world.get::<Transform>(placed[6]).expect("tf").translation;
        // Moving the end point re-places the meshes on the same entities.
        operate(
            &mut world,
            &json!({"op": "move_point", "entity": spline.to_bits(), "index": 2, "position": [30.0, 40.0, 20.0]}),
        )
        .expect("move");
        frame_effects(&mut world);
        let moved = instances(&world, spline);
        assert_eq!(moved, placed, "the same entities move");
        assert!(world.get::<Transform>(moved[6]).expect("tf").translation != last);
        // Clearing the mesh removes them; undoing that brings them back.
        operate(
            &mut world,
            &json!({"op": "mesh", "entity": spline.to_bits(), "prefab": ""}),
        )
        .expect("clear");
        frame_effects(&mut world);
        assert!(instances(&world, spline).is_empty());
        assert!(moved.iter().all(|e| world.get_entity(*e).is_err()));
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        world.insert_resource(stack);
        frame_effects(&mut world);
        assert!(!instances(&world, spline).is_empty());
        // Detaching removes them too.
        operate(&mut world, &json!({"op": "detach", "entity": spline.to_bits()})).expect("detach");
        frame_effects(&mut world);
        assert!(instances(&world, spline).is_empty());
    }

    #[test]
    fn viewport_point_drag_redeforms_live_and_is_one_undo_step() {
        use crate::procgen::tools::PointerPhase;
        let (mut world, terrain, spline, _) = world_with_road();
        let attached = heights(&world, terrain);
        let mut selection = crate::selection::Selection::default();
        selection.select_only(&[spline]);
        world.insert_resource(selection);
        let down = Vec3::NEG_Y;
        assert!(crate::procgen::view::handle_pointer(
            &mut world,
            PointerPhase::Press,
            Vec3::new(0.0, 100.0, 0.0),
            down
        ));
        for z in [5.0, 10.0, 15.0] {
            assert!(crate::procgen::view::handle_pointer(
                &mut world,
                PointerPhase::Move,
                Vec3::new(0.0, 100.0, z),
                down
            ));
            frame_effects(&mut world);
            assert_eq!(
                at(&world, terrain, 0.0, z),
                40.0,
                "the ground follows the drag live"
            );
        }
        assert!(crate::procgen::view::handle_pointer(
            &mut world,
            PointerPhase::Release,
            Vec3::new(0.0, 100.0, 15.0),
            down
        ));
        crate::procgen::undo::drain(&mut world);
        let dragged = heights(&world, terrain);
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        world.insert_resource(stack);
        frame_effects(&mut world);
        assert_eq!(
            heights(&world, terrain),
            attached,
            "one undo puts the ground back bit for bit"
        );
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.redo(&mut world));
        world.insert_resource(stack);
        frame_effects(&mut world);
        assert_eq!(heights(&world, terrain), dragged);
    }

    #[test]
    fn panel_renders_with_accessible_controls_and_valid_params() {
        use crate::canvas_keys::test_input::frame;
        use egui::accesskit::Role;

        let (mut world, terrain, spline, _) = world_with_road();
        world.init_resource::<AppTypeRegistry>();
        let layers = regia_terrain::LayerWeightMap::new(65, 65, 2).expect("layers");
        world.entity_mut(terrain).insert(TerrainPaint(layers));
        let other = world.spawn_empty().id();
        operate(
            &mut world,
            &json!({"op": "attach", "entity": other.to_bits(), "terrain": terrain.to_bits(),
                    "points": [[30.0, 40.0, 0.0], [30.0, 40.0, 20.0]], "width": 6.0, "falloff": 4.0}),
        )
        .expect("attach other");

        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| style.animation_time = 0.0);
        let size = [420.0, 640.0];
        let render = |world: &mut World| {
            frame(&ctx, size, vec![], &mut |ui: &mut egui::Ui| {
                egui::CentralPanel::default().show(ui, |ui| panel(ui, world));
            })
        };

        // 1. Nothing selected: prompts for a spline selection without panicking.
        let _ = render(&mut world);

        // 2. Unattached spline selected: shows the attach button.
        let loose = world
            .spawn(Spline::through([Vec3::ZERO, Vec3::new(10.0, 0.0, 0.0)]))
            .id();
        let mut sel = crate::selection::Selection::default();
        sel.select_only(&[loose]);
        world.insert_resource(sel);
        let _ = render(&mut world);
        let unattached = render(&mut world);
        let has_label = |update: &egui::accesskit::TreeUpdate, role: Role, needle: &str| {
            update
                .nodes
                .iter()
                .any(|(_, n)| n.role() == role && n.label().is_some_and(|l| l.contains(needle)))
        };
        assert!(
            has_label(&unattached, Role::Button, "Attach as road"),
            "attach button should have an accessible label"
        );

        // 3. Attached spline plus a second spline selected: every control is exposed with a label.
        let mut sel = crate::selection::Selection::default();
        sel.select_only(&[spline, other]);
        world.insert_resource(sel);
        let _ = render(&mut world);
        let attached = render(&mut world);
        for button in [
            "Apply width",
            "Insert point",
            "Remove point",
            "Apply paint",
            "Apply meshes",
            "Split at point",
            "Join selected",
            "Detach road",
        ] {
            assert!(
                has_label(&attached, Role::Button, button),
                "button `{button}` missing accessible label"
            );
        }
        for field in ["Point", "Width", "Falloff", "Paint layer", "Spacing", "Offset"] {
            assert!(
                attached
                    .nodes
                    .iter()
                    .any(|(_, n)| n.label().is_some_and(|l| l.contains(field))),
                "number field `{field}` missing accessible label"
            );
        }

        // 4. Every panel button's generated params executes cleanly through `operate`.
        let mut state = TerrainSplinePanel {
            index: 1,
            whole: false,
            width: 8.0,
            falloff: 3.0,
            layer: 1,
            strength: 0.75,
            prefab: PREFAB.to_owned(),
            spacing: 12.0,
            offset: 2.0,
            ..Default::default()
        };
        for op in ["set", "insert_point", "remove_point", "paint", "mesh", "split"] {
            let current = world.get::<Spline>(spline).expect("spline").clone();
            let params = state.params(op, spline.to_bits(), Some(other.to_bits()), &current);
            let out = operate(&mut world, &params).unwrap_or_else(|e| panic!("{op}: {e}"));
            assert_eq!(out["undoable"], true, "{op}: {out}");
        }
        // Join the second road onto the primary road, then detach the primary road.
        let current = world.get::<Spline>(spline).expect("spline").clone();
        let join_params = state.params("join", spline.to_bits(), Some(other.to_bits()), &current);
        assert!(operate(&mut world, &join_params).is_ok());
        state.prefab.clear();
        let current = world.get::<Spline>(spline).expect("spline").clone();
        let clear_mesh = state.params("mesh", spline.to_bits(), None, &current);
        assert!(operate(&mut world, &clear_mesh).is_ok());
        let detach_params = state.params("detach", spline.to_bits(), None, &current);
        assert!(operate(&mut world, &detach_params).is_ok());
    }

    #[test]
    fn split_head_detach_and_move_preserve_tail_height_and_paint() {
        let (mut world, terrain, head) = world_with_painted_road();
        let base_h = flat_terrain(65, 64.0, 32768).map.height_at_sample(0, 0);
        let pre_split_heights = heights(&world, terrain);
        let pre_split_layer1 = layer_sum(&world, terrain, 1);

        let split = operate(
            &mut world,
            &json!({"op": "split", "entity": head.to_bits(), "index": 1}),
        )
        .expect("split");
        let tail = Entity::from_bits(split["new_entity"].as_u64().expect("new_entity"));
        assert_eq!(
            heights(&world, terrain),
            pre_split_heights,
            "splitting a road must not alter its heights in the overlap"
        );
        assert_eq!(
            layer_sum(&world, terrain, 1),
            pre_split_layer1,
            "splitting a road must not alter its painted weights in the overlap"
        );

        // Moving the head's shared point away leaves the tail's start at road height and paint.
        operate(
            &mut world,
            &json!({"op": "move_point", "entity": head.to_bits(), "index": 1, "position": [0.0, 40.0, 30.0]}),
        )
        .expect("move head");
        assert_eq!(at(&world, terrain, 0.0, 0.0), 40.0);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 0.0), 255);
        assert_eq!(at(&world, terrain, 0.0, 30.0), 40.0);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 30.0), 255);

        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        world.insert_resource(stack);
        assert_eq!(heights(&world, terrain), pre_split_heights);
        assert_eq!(layer_sum(&world, terrain, 1), pre_split_layer1);

        // Detaching the head restores only the head-only ground; the tail's start and falloff stay.
        operate(&mut world, &json!({"op": "detach", "entity": head.to_bits()})).expect("detach head");
        assert_eq!(at(&world, terrain, 0.0, 0.0), 40.0);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 0.0), 255);
        assert_eq!(at(&world, terrain, -20.0, 0.0).to_bits(), base_h.to_bits());
        assert_eq!(layer_at(&world, terrain, 1, -20.0, 0.0), 0);
        let mid = at(&world, terrain, -5.0, 0.0);
        assert!(
            (mid - (base_h + (40.0 - base_h) * 0.5)).abs() < 1e-3,
            "tail falloff at (-5,0) should blend from bare ground: {mid}"
        );
        assert!(
            (127..=128).contains(&layer_at(&world, terrain, 1, -5.0, 0.0)),
            "tail falloff paint at (-5,0)"
        );

        // Undo and redo the head detach keep both halves consistent.
        let after_detach = heights(&world, terrain);
        let after_detach_paint = layer_sum(&world, terrain, 1);
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        assert_eq!(heights(&world, terrain), pre_split_heights);
        assert_eq!(layer_sum(&world, terrain, 1), pre_split_layer1);
        assert!(stack.redo(&mut world));
        assert_eq!(heights(&world, terrain), after_detach);
        assert_eq!(layer_sum(&world, terrain, 1), after_detach_paint);
        world.insert_resource(stack);

        // Detaching the tail restores the bare ground everywhere bit for bit.
        operate(&mut world, &json!({"op": "detach", "entity": tail.to_bits()})).expect("detach tail");
        let bare = flat_terrain(65, 64.0, 32768).map.heights().to_vec();
        assert_eq!(heights(&world, terrain), bare);
        assert_eq!(layer_sum(&world, terrain, 1), 0);
    }

    #[test]
    fn join_refuses_missing_paint_map_without_despawning_other() {
        let (mut world, terrain, a) = world_with_painted_road();
        let b = world.spawn_empty().id();
        operate(
            &mut world,
            &json!({"op": "attach", "entity": b.to_bits(), "terrain": terrain.to_bits(),
                    "points": [[30.0, 40.0, 0.0], [30.0, 40.0, 20.0]], "width": 6.0, "falloff": 4.0}),
        )
        .expect("attach b");
        // Remove the terrain's layer weight map so `check_paint` fails for `a`'s painted layer.
        world.entity_mut(terrain).remove::<TerrainPaint>();
        let before = heights(&world, terrain);
        let depth = world.resource::<UndoStack>().undo_depth();
        let err = operate(
            &mut world,
            &json!({"op": "join", "entity": a.to_bits(), "other": b.to_bits()}),
        )
        .expect_err("join must fail when the terrain lacks the painted layer map");
        assert!(err.contains("layer paint"), "{err}");
        assert!(
            world.get_entity(b).is_ok(),
            "refused join must not despawn `other`"
        );
        assert!(
            world.resource::<TerrainSplines>().get(b.to_bits()).is_some(),
            "refused join must keep `other` attached"
        );
        assert_eq!(world.get::<Spline>(a).expect("a").points.len(), 3);
        assert_eq!(heights(&world, terrain), before);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    }

    #[test]
    fn join_refuses_footprint_over_cap_without_despawning_other() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world.init_resource::<AppTypeRegistry>();
        // 2049 x 2049 = 4,198,401 > MAX_FOOTPRINT_SAMPLES (4,194,304), 1 m per sample.
        let terrain = world.spawn(flat_terrain(2049, 2048.0, 32768)).id();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        operate(
            &mut world,
            &json!({"op": "attach", "entity": a.to_bits(), "terrain": terrain.to_bits(),
                    "points": [[-1020.0, 40.0, -1020.0], [-1010.0, 40.0, -1020.0]],
                    "width": 6.0, "falloff": 4.0}),
        )
        .expect("attach a");
        operate(
            &mut world,
            &json!({"op": "attach", "entity": b.to_bits(), "terrain": terrain.to_bits(),
                    "points": [[1010.0, 40.0, 1020.0], [1020.0, 40.0, 1020.0]],
                    "width": 6.0, "falloff": 4.0}),
        )
        .expect("attach b");
        let generation = world.get::<TerrainEdits>(terrain).expect("edits").generation();
        let depth = world.resource::<UndoStack>().undo_depth();
        let err = operate(
            &mut world,
            &json!({"op": "join", "entity": a.to_bits(), "other": b.to_bits()}),
        )
        .expect_err("joined footprint spans the full 2049x2049 map, over MAX_FOOTPRINT_SAMPLES");
        assert!(
            err.contains("the spline covers")
                && err.contains(&format!("the limit is {MAX_FOOTPRINT_SAMPLES}")),
            "expected redeform footprint error text, got: {err}"
        );
        assert!(
            world.get_entity(b).is_ok(),
            "refused join must not despawn `other`"
        );
        assert!(
            world.resource::<TerrainSplines>().get(b.to_bits()).is_some(),
            "refused join must keep `other` attached"
        );
        assert_eq!(at(&world, terrain, 1015.0, 1020.0), 40.0);
        assert_eq!(world.get::<Spline>(a).expect("a").points.len(), 2);
        assert_eq!(
            world.get::<TerrainEdits>(terrain).expect("edits").generation(),
            generation,
            "refused join must not write to the terrain"
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    }

    #[test]
    fn join_measures_weld_gap_in_world_units_for_scaled_entities() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world.init_resource::<AppTypeRegistry>();
        let terrain = world.spawn(flat_terrain(65, 64.0, 32768)).id();
        // Entity A has uniform scale 10; nearest ends are 5 cm apart in world space (0.005 local).
        let a = world
            .spawn(GlobalTransform(Affine3A::from_scale(Vec3::splat(10.0))))
            .id();
        let b = world.spawn(GlobalTransform(Affine3A::IDENTITY)).id();
        operate(
            &mut world,
            &json!({"op": "attach", "entity": a.to_bits(), "terrain": terrain.to_bits(),
                    "points": [[-2.0, 4.0, 0.0], [0.0, 4.0, 0.0]], "width": 6.0, "falloff": 4.0}),
        )
        .expect("attach a");
        operate(
            &mut world,
            &json!({"op": "attach", "entity": b.to_bits(), "terrain": terrain.to_bits(),
                    "points": [[0.05, 40.0, 0.0], [20.0, 40.0, 0.0]], "width": 6.0, "falloff": 4.0}),
        )
        .expect("attach b");
        operate(
            &mut world,
            &json!({"op": "join", "entity": a.to_bits(), "other": b.to_bits()}),
        )
        .expect("join");
        assert_eq!(
            world.get::<Spline>(a).expect("a").points.len(),
            4,
            "5 cm world gap exceeds JOIN_WELD_M (1 cm) and must not weld"
        );

        // Ends 0.5 cm apart in world space (under JOIN_WELD_M) do weld even on a scaled entity.
        let c = world
            .spawn(GlobalTransform(Affine3A::from_scale(Vec3::splat(10.0))))
            .id();
        let d = world.spawn(GlobalTransform(Affine3A::IDENTITY)).id();
        operate(
            &mut world,
            &json!({"op": "attach", "entity": c.to_bits(), "terrain": terrain.to_bits(),
                    "points": [[-2.0, 4.0, 2.0], [0.0, 4.0, 2.0]], "width": 6.0, "falloff": 4.0}),
        )
        .expect("attach c");
        operate(
            &mut world,
            &json!({"op": "attach", "entity": d.to_bits(), "terrain": terrain.to_bits(),
                    "points": [[0.005, 40.0, 20.0], [20.0, 40.0, 20.0]], "width": 6.0, "falloff": 4.0}),
        )
        .expect("attach d");
        operate(
            &mut world,
            &json!({"op": "join", "entity": c.to_bits(), "other": d.to_bits()}),
        )
        .expect("join close");
        assert_eq!(
            world.get::<Spline>(c).expect("c").points.len(),
            3,
            "0.5 cm world gap is within JOIN_WELD_M and should weld"
        );
    }

    #[test]
    fn split_then_join_with_paint_and_undo_redo_keeps_overlap_exact() {
        let (mut world, terrain, head) = world_with_painted_road();
        let pre_split = heights(&world, terrain);
        let pre_split_paint = layer_sum(&world, terrain, 1);

        let split = operate(
            &mut world,
            &json!({"op": "split", "entity": head.to_bits(), "index": 1}),
        )
        .expect("split");
        let tail = split["new_entity"].as_u64().expect("new_entity");

        operate(
            &mut world,
            &json!({"op": "join", "entity": head.to_bits(), "other": tail}),
        )
        .expect("join");
        assert_eq!(heights(&world, terrain), pre_split);
        assert_eq!(layer_sum(&world, terrain, 1), pre_split_paint);

        // Undo the join: head and tail are both attached again, and detaching head keeps tail intact.
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        assert_eq!(heights(&world, terrain), pre_split);
        assert_eq!(layer_sum(&world, terrain, 1), pre_split_paint);
        assert!(stack.redo(&mut world));
        assert_eq!(heights(&world, terrain), pre_split);
        assert_eq!(layer_sum(&world, terrain, 1), pre_split_paint);
        assert!(stack.undo(&mut world));
        world.insert_resource(stack);

        operate(&mut world, &json!({"op": "detach", "entity": head.to_bits()})).expect("detach head");
        assert_eq!(at(&world, terrain, 0.0, 0.0), 40.0);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 0.0), 255);
    }

    #[test]
    fn split_head_direct_edit_via_frame_effects_preserves_tail() {
        let (mut world, terrain, head) = world_with_painted_road();
        operate(
            &mut world,
            &json!({"op": "split", "entity": head.to_bits(), "index": 1}),
        )
        .expect("split");
        let mut s = world.get::<Spline>(head).expect("head").clone();
        s.points[1].position = Vec3::new(0.0, 40.0, 30.0);
        world.entity_mut(head).insert(s);
        frame_effects(&mut world);
        assert_eq!(at(&world, terrain, 0.0, 0.0), 40.0);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 0.0), 255);
        assert_eq!(at(&world, terrain, 0.0, 30.0), 40.0);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 30.0), 255);
    }

    #[test]
    fn independent_overlapping_roads_preserve_each_other_and_foreign_sculpts() {
        let (mut world, terrain, road_a) = world_with_painted_road();
        let bare = flat_terrain(65, 64.0, 32768).map.heights().to_vec();
        let road_b = world.spawn_empty().id();
        operate(
            &mut world,
            &json!({"op": "attach", "entity": road_b.to_bits(), "terrain": terrain.to_bits(),
                    "points": [[0.0, 40.0, -30.0], [0.0, 40.0, 30.0]], "width": 6.0, "falloff": 4.0}),
        )
        .expect("attach b");
        operate(
            &mut world,
            &json!({"op": "paint", "entity": road_b.to_bits(), "layer": 1, "strength": 1.0}),
        )
        .expect("paint b");

        // Foreign sculpt (+2 m) inside the shared crossroads overlap at (5, 5).
        let [c, r] = world
            .get::<Terrain>(terrain)
            .expect("t")
            .map
            .world_to_grid(5.0, 5.0);
        let (c, r) = (c.round() as u32, r.round() as u32);
        let cell = DirtyRect {
            col_start: c,
            col_end: c + 1,
            row_start: r,
            row_end: r + 1,
        };
        {
            let mut t = world.get_mut::<Terrain>(terrain).expect("t");
            let now = t.map.height_at_sample(c.into(), r.into());
            regia_terrain::edit::write_height_samples(&mut t.map, cell, &[now + 2.0]);
        }

        // Detaching road A leaves road B intact across the crossroads.
        operate(&mut world, &json!({"op": "detach", "entity": road_a.to_bits()})).expect("detach a");
        assert_eq!(at(&world, terrain, 0.0, 0.0), 40.0);
        assert_eq!(layer_at(&world, terrain, 1, 0.0, 0.0), 255);
        assert_eq!(at(&world, terrain, -20.0, 0.0).to_bits(), bare[0].to_bits());
        assert_eq!(layer_at(&world, terrain, 1, -20.0, 0.0), 0);

        // Detaching road B restores bare ground everywhere except the +2 m foreign sculpt.
        operate(&mut world, &json!({"op": "detach", "entity": road_b.to_bits()})).expect("detach b");
        let bumped = world
            .get::<Terrain>(terrain)
            .expect("t")
            .map
            .height_at_sample(c.into(), r.into());
        assert!((bumped - (bare[0] + 2.0)).abs() < 1e-3, "{bumped}");
        let diffs = heights(&world, terrain)
            .iter()
            .enumerate()
            .filter(|(i, h)| h.to_bits() != bare[*i].to_bits())
            .count();
        assert_eq!(diffs, 1);
        assert_eq!(layer_sum(&world, terrain, 1), 0);
    }
}
