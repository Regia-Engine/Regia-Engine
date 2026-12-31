// SPDX-License-Identifier: MPL-2.0
//! Instance placement brush (`editor.instance_palette`, `editor.instance_brush`, page
//! `book/agents/instance-brush.md`, ADR-13593).
//!
//! The rule-based scatter of `scatter_brush` paints class density on terrain; this brush places
//! individual mesh instances on any surface the viewport draws, terrain or static mesh. Each
//! placed instance is an ordinary level entity: a root with a `Transform` and a `MeshSource`
//! naming the palette entry's mesh. Nothing new is saved, so levels keep their format.
//!
//! **Palette.** [`InstancePalette`] is editor tool state (not a document): a list of
//! [`PaletteEntry`] (mesh, enabled, density, scale and yaw ranges, align to normal, slope and
//! height filters), the brush radius and the next stroke's random seed.
//!
//! **Membership.** An instance belongs to an entry when it is a root entity whose
//! `MeshSource::mesh` equals the entry's mesh. Erase, select and reapply act on the instances of
//! enabled entries only, so disabling an entry protects its instances.
//!
//! **Per-instance randomness.** Scale and yaw come from a hash of the instance's `EntityGuid`
//! mapped into the entry's ranges. The guid is saved with the level, so reapply after a range
//! change moves every instance to the same relative place in the new range.
//!
//! **Modes.** One stroke is one undo step on the global stack:
//! - *paint*: along the stroke, dabs one radius apart; at each dab, for each enabled entry, tops
//!   the instance count inside the disc up to `density × π r²`. Candidates are drawn uniformly
//!   over the disc in the surface's tangent plane and dropped onto the surface along the normal.
//! - *place*: one instance of one entry at each stroke point.
//! - *erase*: removes the instances inside each dab's disc.
//! - *select*: selects the instances inside each dab's disc (selection is not an undo step).
//! - *reapply*: recomputes scale, yaw and normal alignment of the instances inside the stroke, or
//!   of the selection, from the current entry settings; positions stay.
//! - *fill*: samples the surface of one mesh entity with area-weighted triangle picks,
//!   `density × area` per enabled entry.
//!
//! Every candidate passes the entry's slope filter (angle between the surface normal and world
//! up, degrees) and height filter (world Y, meters) or is dropped. New instances land in the
//! current level and layer through [`SpawnEntities`].

use std::collections::HashSet;

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_core::math::{Mat4, Quat, Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_render::{MeshRenderer, MeshSource};
use regia_scene::prelude::{EntityGuid, Transform};
use serde_json::{Value, json};

use crate::command::{CommandGroup, DespawnEntities, SetTransform, SpawnEntities};
use crate::mesh_brush::{self, BrushRay, MAX_STROKE_DABS};
use crate::selection::Selection;
use crate::surface_tools::{SurfacePoint, refresh_world_state, surface_on_ray};
use crate::viewport_agent::Handler;
use crate::views::ViewCamera;

/// Most entries a palette holds.
pub const MAX_PALETTE_ENTRIES: usize = 64;
/// Most instances one stroke places; the rest of the stroke is dropped and reported truncated.
pub const MAX_STROKE_INSTANCES: usize = 4096;
/// Highest entry density, instances per square meter.
pub const MAX_DENSITY: f32 = 100.0;
/// Largest brush radius, meters.
pub const MAX_RADIUS: f32 = 1000.0;
/// Largest uniform scale an entry may give.
pub const MAX_SCALE: f32 = 1000.0;
/// Height filter bound, meters: the default range is the whole world.
pub const HEIGHT_LIMIT: f32 = 100_000.0;
/// Tries per missing instance in a paint dab before the dab gives up (filters, misses).
const ATTEMPTS_PER_INSTANCE: usize = 4;
/// How far above the surface along the old up a reapply ray starts, meters.
const REAPPLY_LIFT: f32 = 0.5;
/// Hits farther than this along a reapply ray are another surface, meters.
const REAPPLY_REACH: f32 = 1.0;

/// One palette entry: what to place and how.
#[derive(Debug, Clone, PartialEq)]
pub struct PaletteEntry {
    /// The mesh: a glTF/GLB path under `assets/` or a built-in primitive (`builtin:cube`).
    pub mesh: String,
    /// Disabled entries place nothing and their instances are left alone by every mode.
    pub enabled: bool,
    /// Instances per square meter for paint and fill.
    pub density: f32,
    /// Uniform scale range, inclusive.
    pub scale: [f32; 2],
    /// Rotation about the instance's up axis, degrees, inclusive.
    pub yaw: [f32; 2],
    /// Turn the instance's up onto the surface normal (otherwise world up).
    pub align_to_normal: bool,
    /// Allowed surface slope, degrees from world up, inclusive.
    pub slope: [f32; 2],
    /// Allowed world height of the placement point, meters, inclusive.
    pub height: [f32; 2],
}

impl PaletteEntry {
    /// An enabled entry for `mesh` with the default settings: half an instance per square meter,
    /// scale 1, any yaw, aligned to the normal, every slope and height.
    #[must_use]
    pub fn new(mesh: impl Into<String>) -> Self {
        Self {
            mesh: mesh.into(),
            enabled: true,
            density: 0.5,
            scale: [1.0, 1.0],
            yaw: [0.0, 360.0],
            align_to_normal: true,
            slope: [0.0, 90.0],
            height: [-HEIGHT_LIMIT, HEIGHT_LIMIT],
        }
    }

    /// Whether a surface point with unit `normal` at `position` passes the slope and height
    /// filters.
    #[must_use]
    pub fn accepts(&self, position: Vec3, normal: Vec3) -> bool {
        let slope = normal.y.clamp(-1.0, 1.0).acos().to_degrees();
        slope >= self.slope[0]
            && slope <= self.slope[1]
            && position.y >= self.height[0]
            && position.y <= self.height[1]
    }

    /// The transform of the instance with `guid` standing at `position` on a surface with unit
    /// `normal`: up along the normal (or world up), yaw and scale from the guid's hash.
    #[must_use]
    pub fn instance_transform(&self, guid: Guid, position: Vec3, normal: Vec3) -> Transform {
        let up = if self.align_to_normal && normal.length_squared() > 0.5 {
            normal.normalize()
        } else {
            Vec3::Y
        };
        let yaw = lerp(self.yaw, guid_unit(guid, 1)).to_radians();
        let scale = lerp(self.scale, guid_unit(guid, 2));
        Transform {
            translation: position,
            rotation: (Quat::from_rotation_arc(Vec3::Y, up) * Quat::from_rotation_y(yaw)).normalize(),
            scale: Vec3::splat(scale),
        }
    }

    /// The entry as agent JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "mesh": self.mesh,
            "enabled": self.enabled,
            "density": self.density,
            "scale_min": self.scale[0],
            "scale_max": self.scale[1],
            "yaw_min": self.yaw[0],
            "yaw_max": self.yaw[1],
            "align_to_normal": self.align_to_normal,
            "slope_min": self.slope[0],
            "slope_max": self.slope[1],
            "height_min": self.height[0],
            "height_max": self.height[1],
        })
    }
}

/// The instance brush's palette and brush settings (editor tool state, not saved with a level).
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct InstancePalette {
    /// The entries, in palette order.
    pub entries: Vec<PaletteEntry>,
    /// Brush radius, meters.
    pub radius: f32,
    /// Seed of the next stroke's candidate positions; each stroke advances it.
    pub seed: u64,
}

impl Default for InstancePalette {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            radius: 2.0,
            seed: 0,
        }
    }
}

impl InstancePalette {
    /// The index of the enabled entry that owns an instance of `mesh` (the first such entry).
    #[must_use]
    pub fn enabled_entry_for(&self, mesh: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.enabled && e.mesh == mesh)
    }

    /// The palette as agent JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "entries": self.entries.iter().map(PaletteEntry::to_json).collect::<Vec<_>>(),
            "radius": self.radius,
            "seed": self.seed,
        })
    }
}

/// What a stroke does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrushMode {
    /// Paint instances to the entries' densities.
    Paint,
    /// Place one instance at each point.
    Place,
    /// Remove instances.
    Erase,
    /// Select instances.
    Select,
    /// Re-tune placed instances to the current entry settings.
    Reapply,
    /// Cover one mesh entity's surface.
    Fill,
}

impl BrushMode {
    /// The mode named `name` (`paint`, `place`, `erase`, `select`, `reapply`, `fill`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "paint" => Self::Paint,
            "place" => Self::Place,
            "erase" => Self::Erase,
            "select" => Self::Select,
            "reapply" => Self::Reapply,
            "fill" => Self::Fill,
            _ => return None,
        })
    }

    /// The mode's name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Paint => "paint",
            Self::Place => "place",
            Self::Erase => "erase",
            Self::Select => "select",
            Self::Reapply => "reapply",
            Self::Fill => "fill",
        }
    }
}

/// A placed instance of a palette entry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placed {
    /// The instance root.
    pub entity: Entity,
    /// The entry it belongs to.
    pub entry: usize,
    /// Its stable guid.
    pub guid: Guid,
    /// Its transform (a root's, so in world space).
    pub transform: Transform,
}

/// What a stroke did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StrokeReport {
    /// Instances created, erased, selected or re-tuned (entity ids after the stroke; erased ones
    /// are the ids they had).
    pub entities: Vec<Entity>,
    /// Candidates the slope or height filter dropped.
    pub filtered: usize,
    /// Stroke points or candidates whose ray met no surface.
    pub missed: usize,
    /// The stroke reached [`MAX_STROKE_INSTANCES`] and stopped placing.
    pub truncated: bool,
    /// The stroke pushed one undo entry.
    pub undoable: bool,
}

/// A stroke refused: a lowercase reason code and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrushError {
    /// The reason code documented on the book page.
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
}

impl BrushError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Every instance of an enabled entry of `palette`.
#[must_use]
pub fn placed_instances(world: &mut World, palette: &InstancePalette) -> Vec<Placed> {
    let mut query =
        world.query_filtered::<(Entity, &MeshSource, &Transform, &EntityGuid), Without<ChildOf>>();
    query
        .iter(world)
        .filter_map(|(entity, source, transform, guid)| {
            palette.enabled_entry_for(&source.mesh).map(|entry| Placed {
                entity,
                entry,
                guid: guid.0,
                transform: *transform,
            })
        })
        .collect()
}

/// Root entities whose mesh is any palette entry's (enabled or not): the brush's rays pass
/// through them so instances are never stacked on instances.
fn palette_roots(world: &mut World, palette: &InstancePalette) -> HashSet<Entity> {
    let meshes: HashSet<&str> = palette.entries.iter().map(|e| e.mesh.as_str()).collect();
    let mut query = world.query_filtered::<(Entity, &MeshSource), Without<ChildOf>>();
    query
        .iter(world)
        .filter(|(_, source)| meshes.contains(source.mesh.as_str()))
        .map(|(entity, _)| entity)
        .collect()
}

/// One stroke's input.
#[derive(Debug, Clone, Copy)]
pub struct StrokeInput<'a> {
    /// What the stroke does.
    pub mode: BrushMode,
    /// The pane camera the points are seen through.
    pub view: &'a ViewCamera,
    /// The pane size in pixels.
    pub size: Vec2,
    /// Ordered pane pixels of the stroke.
    pub points: &'a [[f32; 2]],
    /// The mesh entity a fill covers.
    pub target: Option<Entity>,
    /// The entry a place uses (default: the first enabled one).
    pub entry: Option<usize>,
    /// Seed of the candidate positions; `None` takes the palette's seed and advances it.
    pub seed: Option<u64>,
}

/// Runs one stroke.
///
/// # Errors
///
/// `instance_brush_empty_palette` when no entry is enabled (paint, place, fill),
/// `instance_brush_unknown_entry` / `instance_brush_disabled_entry` for a bad `entry`,
/// `instance_brush_no_target` / `instance_brush_no_mesh` for a fill without a mesh, and
/// `instance_brush_no_points` when a mode that needs points gets none.
pub fn run_stroke(world: &mut World, input: StrokeInput<'_>) -> Result<StrokeReport, BrushError> {
    let StrokeInput {
        mode,
        view,
        size,
        points,
        target,
        entry,
        seed,
    } = input;
    let _span =
        tracing::info_span!(target: "regia_editor", "instance_brush_stroke", mode = mode.name()).entered();
    let mut palette = world
        .get_resource::<InstancePalette>()
        .cloned()
        .unwrap_or_default();
    let needs_entry = matches!(mode, BrushMode::Paint | BrushMode::Place | BrushMode::Fill);
    if needs_entry && !palette.entries.iter().any(|e| e.enabled) {
        return Err(BrushError::new(
            "instance_brush_empty_palette",
            "the palette has no enabled entry",
        ));
    }
    let place_entry = match (mode, entry) {
        (BrushMode::Place, Some(index)) => {
            let found = palette.entries.get(index).ok_or_else(|| {
                BrushError::new(
                    "instance_brush_unknown_entry",
                    format!("no palette entry {index}"),
                )
            })?;
            if !found.enabled {
                return Err(BrushError::new(
                    "instance_brush_disabled_entry",
                    format!("palette entry {index} is disabled"),
                ));
            }
            Some(index)
        }
        (BrushMode::Place, None) => palette.entries.iter().position(|e| e.enabled),
        _ => None,
    };
    let points_needed = !matches!(mode, BrushMode::Fill | BrushMode::Reapply);
    if points_needed && points.is_empty() {
        return Err(BrushError::new(
            "instance_brush_no_points",
            format!("{} needs at least one stroke point", mode.name()),
        ));
    }
    if mode == BrushMode::Fill && target.is_none() {
        return Err(BrushError::new(
            "instance_brush_no_target",
            "fill needs a mesh entity: name one or select one",
        ));
    }
    let advance_seed = seed.is_none();
    let mut rng = SplitMix(seed.unwrap_or(palette.seed));
    refresh_world_state(world);
    let ignored = palette_roots(world, &palette);
    let hits: Vec<Option<SurfacePoint>> =
        mesh_brush::pick_path(view, size, points, |ray| surface_on_ray(world, ray, &ignored)).collect();
    let missed_points = hits.iter().filter(|h| h.is_none()).count();
    let mut report = match mode {
        BrushMode::Paint => paint(world, &palette, &hits, &ignored, &mut rng),
        BrushMode::Place => place(world, &palette, &hits, place_entry.unwrap_or(0)),
        BrushMode::Erase => erase(world, &palette, &hits)?,
        BrushMode::Select => select(world, &palette, &hits),
        BrushMode::Reapply => reapply(world, &palette, &hits, points.is_empty(), &ignored),
        BrushMode::Fill => match target {
            Some(target) => fill(world, &palette, target, &mut rng)?,
            None => StrokeReport::default(),
        },
    };
    report.missed += missed_points;
    if advance_seed {
        // Only a stroke that ran moves the seed on, so a refused call leaves the palette as it was.
        palette.seed = palette.seed.wrapping_add(1);
        world.insert_resource(palette);
    }
    refresh_world_state(world);
    Ok(report)
}

/// Dab centers one radius apart along the hit path, with normals blended toward each hit. The
/// spacing is measured from the last dab, so many close points still add a dab every radius.
/// A miss breaks the path; the next hit starts a new dab.
fn dabs_along(hits: &[Option<SurfacePoint>], radius: f32) -> Vec<(Vec3, Vec3)> {
    let mut dabs: Vec<(Vec3, Vec3)> = Vec::new();
    let mut last: Option<(Vec3, Vec3)> = None;
    for hit in hits {
        let Some(hit) = *hit else {
            last = None;
            continue;
        };
        let Some((mut from, mut from_normal)) = last else {
            dabs.push((hit.position, hit.normal));
            last = Some((hit.position, hit.normal));
            continue;
        };
        while dabs.len() < MAX_STROKE_DABS {
            let gap = from.distance(hit.position);
            if gap.is_nan() || gap < radius {
                break;
            }
            let t = radius / gap;
            from = from.lerp(hit.position, t);
            from_normal = from_normal.lerp(hit.normal, t).normalize_or(hit.normal);
            dabs.push((from, from_normal));
        }
        last = Some((from, from_normal));
        if dabs.len() >= MAX_STROKE_DABS {
            break;
        }
    }
    dabs
}

/// `dabs_along` when stroke settings are at their defaults. Otherwise the shared sampler, with
/// one radius as the absolute spacing. A dab cap falls back to `dabs_along`.
fn dabs_for(world: &World, hits: &[Option<SurfacePoint>], radius: f32) -> Vec<(Vec3, Vec3)> {
    let settings = crate::brush_stroke::settings_for(world, crate::brush_stroke::BRUSH_FOLIAGE);
    if settings.is_passthrough() {
        return dabs_along(hits, radius);
    }
    match dabs_quality(hits, radius, settings) {
        Some(dabs) => dabs,
        None => {
            tracing::warn!(
                target: "regia_editor",
                "foliage stroke exceeded the dab cap; using the unresampled path"
            );
            dabs_along(hits, radius)
        }
    }
}

fn dabs_quality(
    hits: &[Option<SurfacePoint>],
    radius: f32,
    settings: crate::brush_stroke::StrokeSettings,
) -> Option<Vec<(Vec3, Vec3)>> {
    let mut out = Vec::new();
    let mut run: Vec<SurfacePoint> = Vec::new();
    for hit in hits {
        match hit {
            Some(hit) => run.push(*hit),
            None => {
                push_quality_run(&mut run, &mut out, radius, settings)?;
            }
        }
    }
    push_quality_run(&mut run, &mut out, radius, settings)?;
    Some(out)
}

fn push_quality_run(
    run: &mut Vec<SurfacePoint>,
    out: &mut Vec<(Vec3, Vec3)>,
    radius: f32,
    settings: crate::brush_stroke::StrokeSettings,
) -> Option<()> {
    if run.is_empty() {
        return Some(());
    }
    let points: Vec<crate::brush_stroke::InputPoint> = run
        .iter()
        .map(|hit| crate::brush_stroke::InputPoint {
            position: hit.position,
            pressure: 1.0,
            starts_segment: false,
        })
        .collect();
    let dabs =
        crate::brush_stroke::expand_dabs(&points, radius, 1.0, radius, settings, MAX_STROKE_DABS).ok()?;
    for dab in dabs {
        if out.len() >= MAX_STROKE_DABS {
            return None;
        }
        out.push((dab.position, normal_along(run, dab.position)));
    }
    run.clear();
    Some(())
}

fn normal_along(run: &[SurfacePoint], position: Vec3) -> Vec3 {
    let Some(first) = run.first() else {
        return Vec3::Y;
    };
    if run.len() == 1 {
        return first.normal;
    }
    let mut best_dist = f32::MAX;
    let mut best = first.normal;
    for pair in run.windows(2) {
        let a = pair[0].position;
        let b = pair[1].position;
        let ab = b - a;
        let len2 = ab.length_squared();
        let t = if len2 > 1.0e-12 {
            ((position - a).dot(ab) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let closest = a.lerp(b, t);
        let dist = closest.distance_squared(position);
        if dist < best_dist {
            best_dist = dist;
            best = pair[0]
                .normal
                .lerp(pair[1].normal, t)
                .normalize_or(pair[1].normal);
        }
    }
    best
}

/// Two unit vectors that span the plane perpendicular to the unit `normal`.
fn tangent_basis(normal: Vec3) -> (Vec3, Vec3) {
    let helper = if normal.y.abs() < 0.9 { Vec3::Y } else { Vec3::X };
    let tangent = helper.cross(normal).normalize();
    (tangent, normal.cross(tangent))
}

/// Paint mode.
fn paint(
    world: &mut World,
    palette: &InstancePalette,
    hits: &[Option<SurfacePoint>],
    ignored: &HashSet<Entity>,
    rng: &mut SplitMix,
) -> StrokeReport {
    let radius = palette.radius;
    let mut report = StrokeReport::default();
    let existing = placed_instances(world, palette);
    let mut pending: Vec<(usize, Guid, Transform)> = Vec::new();
    let area = std::f32::consts::PI * radius * radius;
    'dabs: for (center, normal) in dabs_for(world, hits, radius) {
        let (tangent, bitangent) = tangent_basis(normal);
        for (index, entry) in palette.entries.iter().enumerate().filter(|(_, e)| e.enabled) {
            let goal = density_count(entry.density * area, rng);
            let inside = |p: Vec3| in_disc(p, center, normal, radius);
            let present = existing
                .iter()
                .filter(|p| p.entry == index && inside(p.transform.translation))
                .count()
                + pending
                    .iter()
                    .filter(|(e, _, t)| *e == index && inside(t.translation))
                    .count();
            let wanted = goal.saturating_sub(present);
            let room = MAX_STROKE_INSTANCES.saturating_sub(pending.len());
            if wanted > room {
                report.truncated = true;
            }
            let missing = wanted.min(room);
            let mut placed = 0;
            for _ in 0..missing * ATTEMPTS_PER_INSTANCE {
                if placed == missing {
                    break;
                }
                if pending.len() >= MAX_STROKE_INSTANCES {
                    report.truncated = true;
                    break 'dabs;
                }
                let angle = rng.unit() * std::f32::consts::TAU;
                let reach = radius * rng.unit().sqrt();
                let offset = (tangent * angle.cos() + bitangent * angle.sin()) * reach;
                let Some(ray) = BrushRay::new(center + offset + normal * radius, -normal) else {
                    report.missed += 1;
                    continue;
                };
                let hit = surface_on_ray(world, ray, ignored)
                    .filter(|hit| hit.position.distance(center + offset) <= radius * 2.0);
                let Some(hit) = hit else {
                    report.missed += 1;
                    continue;
                };
                if !entry.accepts(hit.position, hit.normal) {
                    report.filtered += 1;
                    continue;
                }
                let guid = Guid::new_random();
                pending.push((
                    index,
                    guid,
                    entry.instance_transform(guid, hit.position, hit.normal),
                ));
                placed += 1;
            }
        }
    }
    spawn_pending(world, palette, &pending, "Paint", &mut report);
    report
}

/// The whole number of instances `expected` asks for: the fraction becomes one more instance with
/// that probability, so low densities still place over many dabs.
fn density_count(expected: f32, rng: &mut SplitMix) -> usize {
    let whole = expected.floor();
    let extra = usize::from(rng.unit() < expected - whole);
    whole as usize + extra
}

/// Place mode.
fn place(
    world: &mut World,
    palette: &InstancePalette,
    hits: &[Option<SurfacePoint>],
    entry: usize,
) -> StrokeReport {
    let mut report = StrokeReport::default();
    let Some(chosen) = palette.entries.get(entry) else {
        return report;
    };
    let mut pending = Vec::new();
    for hit in hits.iter().flatten() {
        if pending.len() >= MAX_STROKE_INSTANCES {
            report.truncated = true;
            break;
        }
        if !chosen.accepts(hit.position, hit.normal) {
            report.filtered += 1;
            continue;
        }
        let guid = Guid::new_random();
        pending.push((
            entry,
            guid,
            chosen.instance_transform(guid, hit.position, hit.normal),
        ));
    }
    spawn_pending(world, palette, &pending, "Place", &mut report);
    report
}

/// The display name of an instance of `mesh`: the file stem, or the built-in's name.
fn instance_name(mesh: &str) -> String {
    let last = mesh.rsplit(['/', '\\', ':']).next().unwrap_or(mesh);
    let stem = last.split('.').next().unwrap_or(last);
    if stem.is_empty() {
        "Instance".to_string()
    } else {
        stem.to_string()
    }
}

/// Spawns the pending instances as one undo entry and records them in `report`.
fn spawn_pending(
    world: &mut World,
    palette: &InstancePalette,
    pending: &[(usize, Guid, Transform)],
    verb: &str,
    report: &mut StrokeReport,
) {
    if pending.is_empty() {
        return;
    }
    let mut command: Option<SpawnEntities> = None;
    for (entry, guid, transform) in pending {
        let Some(entry) = palette.entries.get(*entry) else {
            continue;
        };
        let one = SpawnEntities::new_entity(world, *guid, &instance_name(&entry.mesh), *transform)
            .and_then(|one| one.with_component(world, &MeshSource::new(entry.mesh.clone(), "")));
        match one {
            Ok(one) => match command.as_mut() {
                Some(command) => command.file.entities.extend(one.file.entities),
                None => command = Some(one),
            },
            Err(err) => tracing::warn!(target: "regia_editor", "instance brush: {err}"),
        }
    }
    let Some(command) = command else {
        return;
    };
    let guids: HashSet<Guid> = command.file.entities.iter().map(|e| e.guid).collect();
    let mut group = CommandGroup::new(format!("{verb} {} instances", guids.len()));
    group.push(Box::new(command));
    mesh_brush::commit_stroke(world, group);
    let mut query = world.query::<(Entity, &EntityGuid)>();
    report.entities = query
        .iter(world)
        .filter_map(|(entity, guid)| guids.contains(&guid.0).then_some(entity))
        .collect();
    report.undoable = true;
}

/// The instances of enabled entries inside any dab of the stroke, in placement order.
/// Whether `point` lies inside the tangent-plane disc of `radius` around `center` with surface
/// `normal`.
fn in_disc(point: Vec3, center: Vec3, normal: Vec3, radius: f32) -> bool {
    let delta = point - center;
    let planar = delta - normal * delta.dot(normal);
    planar.length_squared() <= radius * radius
}

fn instances_in_stroke(
    world: &mut World,
    palette: &InstancePalette,
    hits: &[Option<SurfacePoint>],
) -> Vec<Placed> {
    let dabs = dabs_for(world, hits, palette.radius);
    placed_instances(world, palette)
        .into_iter()
        .filter(|p| {
            dabs.iter()
                .any(|(center, normal)| in_disc(p.transform.translation, *center, *normal, palette.radius))
        })
        .collect()
}

/// Erase mode.
fn erase(
    world: &mut World,
    palette: &InstancePalette,
    hits: &[Option<SurfacePoint>],
) -> Result<StrokeReport, BrushError> {
    let mut report = StrokeReport::default();
    let doomed = instances_in_stroke(world, palette, hits);
    if doomed.is_empty() {
        return Ok(report);
    }
    report.entities = doomed.iter().map(|p| p.entity).collect();
    let mut group = CommandGroup::new(format!("Erase {} instances", doomed.len()));
    let bits = doomed.iter().map(|p| p.entity.to_bits()).collect();
    let delete = DespawnEntities::prepared(world, bits)
        .map_err(|err| BrushError::new("hierarchy_scene", err.reason))?;
    group.push(Box::new(delete));
    mesh_brush::commit_stroke(world, group);
    report.undoable = true;
    Ok(report)
}

/// Select mode.
fn select(world: &mut World, palette: &InstancePalette, hits: &[Option<SurfacePoint>]) -> StrokeReport {
    let found: Vec<Entity> = instances_in_stroke(world, palette, hits)
        .iter()
        .map(|p| p.entity)
        .collect();
    world
        .get_resource_or_insert_with::<Selection>(Selection::default)
        .select_only(&found);
    StrokeReport {
        entities: found,
        ..StrokeReport::default()
    }
}

/// Reapply mode: the instances inside the stroke, or the selected ones when `use_selection`.
fn reapply(
    world: &mut World,
    palette: &InstancePalette,
    hits: &[Option<SurfacePoint>],
    use_selection: bool,
    ignored: &HashSet<Entity>,
) -> StrokeReport {
    let mut report = StrokeReport::default();
    let targets: Vec<Placed> = if use_selection {
        let selected: HashSet<Entity> = world
            .get_resource::<Selection>()
            .map(|s| s.entities().iter().copied().collect())
            .unwrap_or_default();
        placed_instances(world, palette)
            .into_iter()
            .filter(|p| selected.contains(&p.entity))
            .collect()
    } else {
        instances_in_stroke(world, palette, hits)
    };
    let mut group = CommandGroup::new(String::new());
    for placed in &targets {
        let Some(entry) = palette.entries.get(placed.entry) else {
            continue;
        };
        let old_up = (placed.transform.rotation * Vec3::Y).normalize_or(Vec3::Y);
        let position = placed.transform.translation;
        let normal = if entry.align_to_normal {
            BrushRay::new(position + old_up * REAPPLY_LIFT, -old_up)
                .and_then(|ray| surface_on_ray(world, ray, ignored))
                .filter(|hit| hit.position.distance(position) <= REAPPLY_REACH)
                .map_or(old_up, |hit| hit.normal)
        } else {
            Vec3::Y
        };
        let after = entry.instance_transform(placed.guid, position, normal);
        if after != placed.transform {
            let command = SetTransform::capture(world, placed.entity, after);
            crate::command::apply_next(world, &mut group.commands, Box::new(command));
            report.entities.push(placed.entity);
        }
    }
    if !group.commands.is_empty() {
        group.label = format!("Reapply palette to {} instances", group.commands.len());
        // The commands are applied already: push the group without applying it again.
        crate::undo_agent::push_discrete(world, Box::new(group));
        report.undoable = true;
    }
    report
}

/// One triangle of a fill target, in world space.
struct Triangle {
    corners: [Vec3; 3],
    normal: Vec3,
}

/// The world-space triangles of every mesh drawn for `owner` (its own renderer and its model's
/// part entities). Skinned meshes are sampled in their bind pose.
fn world_triangles(world: &World, owner: Entity) -> Vec<Triangle> {
    let mut out = Vec::new();
    for entity in crate::picking::mesh_entities_of(world, owner) {
        let Some(renderer) = world.get::<MeshRenderer>(entity) else {
            continue;
        };
        let model = crate::mesh_source::world_matrix(world, entity).unwrap_or(Mat4::IDENTITY);
        let vertices = &renderer.mesh.vertices;
        let (triangles, _) = renderer.mesh.indices.as_chunks::<3>();
        for &[i0, i1, i2] in triangles {
            let corner = |i: u32| {
                vertices
                    .get(i as usize)
                    .map(|v| model.transform_point3(Vec3::from_array(v.position)))
            };
            let (Some(a), Some(b), Some(c)) = (corner(i0), corner(i1), corner(i2)) else {
                continue;
            };
            let cross = (b - a).cross(c - a);
            if cross.length_squared() > 0.0 && cross.is_finite() {
                out.push(Triangle {
                    corners: [a, b, c],
                    normal: cross.normalize(),
                });
            }
        }
    }
    out
}

/// Fill mode: area-weighted random points over `target`'s triangles.
fn fill(
    world: &mut World,
    palette: &InstancePalette,
    target: Entity,
    rng: &mut SplitMix,
) -> Result<StrokeReport, BrushError> {
    let triangles = world_triangles(world, target);
    let mut cumulative = Vec::with_capacity(triangles.len());
    let mut total = 0.0f32;
    for triangle in &triangles {
        let [a, b, c] = triangle.corners;
        total += (b - a).cross(c - a).length() * 0.5;
        cumulative.push(total);
    }
    if triangles.is_empty() || !total.is_finite() || total <= 0.0 {
        return Err(BrushError::new(
            "instance_brush_no_mesh",
            "the fill target draws no triangles",
        ));
    }
    let mut report = StrokeReport::default();
    let mut pending = Vec::new();
    'entries: for (index, entry) in palette.entries.iter().enumerate().filter(|(_, e)| e.enabled) {
        let wanted = density_count(entry.density * total, rng);
        let room = MAX_STROKE_INSTANCES.saturating_sub(pending.len());
        if wanted > room {
            report.truncated = true;
        }
        let count = wanted.min(room);
        for _ in 0..count {
            if pending.len() >= MAX_STROKE_INSTANCES {
                report.truncated = true;
                break 'entries;
            }
            let pick = rng.unit() * total;
            let at = cumulative
                .partition_point(|area| *area < pick)
                .min(triangles.len() - 1);
            let triangle = &triangles[at];
            let [a, b, c] = triangle.corners;
            // Uniform over the triangle: fold the unit square's upper half back onto it.
            let (mut u, mut v) = (rng.unit(), rng.unit());
            if u + v > 1.0 {
                (u, v) = (1.0 - u, 1.0 - v);
            }
            let position = a + (b - a) * u + (c - a) * v;
            if !entry.accepts(position, triangle.normal) {
                report.filtered += 1;
                continue;
            }
            let guid = Guid::new_random();
            pending.push((
                index,
                guid,
                entry.instance_transform(guid, position, triangle.normal),
            ));
        }
    }
    spawn_pending(world, palette, &pending, "Fill", &mut report);
    Ok(report)
}

/// `range[0] + t × (range[1] − range[0])`.
fn lerp(range: [f32; 2], t: f32) -> f32 {
    range[0] + (range[1] - range[0]) * t
}

/// A value in `[0, 1)` from `guid` and `salt`: the per-instance random draw that survives save,
/// reload and reapply.
fn guid_unit(guid: Guid, salt: u64) -> f32 {
    let raw = guid.as_u128();
    let mut mix = SplitMix(
        (raw as u64) ^ ((raw >> 64) as u64).rotate_left(17) ^ salt.wrapping_mul(0xA24B_AED4_963E_E407),
    );
    mix.unit()
}

/// SplitMix64 (Steele, Lea and Flood, "Fast splittable pseudorandom number generators", 2014):
/// small, seedable and good enough for placement jitter.
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)` from the top 24 bits.
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
}

// ---- agent methods ----

const HINT: &str = "see book/agents/instance-brush.md";

fn bad(reason: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: message.into(),
        data: Some(json!({ "code": "F0002", "reason": reason, "hint": HINT })),
    }
}

fn missing(reason: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: NOT_FOUND,
        message: message.into(),
        data: Some(json!({ "code": "F0003", "reason": reason, "hint": HINT })),
    }
}

impl From<BrushError> for RpcError {
    fn from(e: BrushError) -> Self {
        missing(e.code, e.message)
    }
}

/// A finite number param, `None` when absent or null.
fn number(params: &Value, key: &str) -> Result<Option<f32>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .map(|v| v as f32)
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| {
                bad(
                    "instance_palette_bad_field",
                    format!("`{key}` must be a finite number"),
                )
            }),
    }
}

/// A boolean param, `None` when absent or null.
fn flag(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| bad("instance_palette_bad_field", format!("`{key}` must be a boolean"))),
    }
}

/// Writes the entry fields present in `params` onto `entry` and checks the result.
fn edit_entry(entry: &mut PaletteEntry, params: &Value) -> Result<(), RpcError> {
    if let Some(mesh) = params.get("mesh").filter(|v| !v.is_null()) {
        let mesh = mesh.as_str().map(str::trim).unwrap_or_default();
        if mesh.is_empty() {
            return Err(bad(
                "instance_palette_bad_field",
                "`mesh` must be a non-empty mesh path",
            ));
        }
        entry.mesh = mesh.to_string();
    }
    if let Some(on) = flag(params, "enabled")? {
        entry.enabled = on;
    }
    if let Some(on) = flag(params, "align_to_normal")? {
        entry.align_to_normal = on;
    }
    let set = |key: &str, slot: &mut f32| -> Result<(), RpcError> {
        if let Some(v) = number(params, key)? {
            *slot = v;
        }
        Ok(())
    };
    set("density", &mut entry.density)?;
    set("scale_min", &mut entry.scale[0])?;
    set("scale_max", &mut entry.scale[1])?;
    set("yaw_min", &mut entry.yaw[0])?;
    set("yaw_max", &mut entry.yaw[1])?;
    set("slope_min", &mut entry.slope[0])?;
    set("slope_max", &mut entry.slope[1])?;
    set("height_min", &mut entry.height[0])?;
    set("height_max", &mut entry.height[1])?;
    let range = |key: &str, r: [f32; 2], lo: f32, hi: f32| {
        if r[0] < lo || r[1] > hi || r[0] > r[1] {
            Err(bad(
                "instance_palette_bad_field",
                format!("{key} must satisfy {lo} <= {key}_min <= {key}_max <= {hi}"),
            ))
        } else {
            Ok(())
        }
    };
    if !(0.0..=MAX_DENSITY).contains(&entry.density) {
        return Err(bad(
            "instance_palette_bad_field",
            format!("density must be 0..={MAX_DENSITY} instances per square meter"),
        ));
    }
    range("scale", entry.scale, f32::MIN_POSITIVE, MAX_SCALE)?;
    range("yaw", entry.yaw, -360.0, 720.0)?;
    range("slope", entry.slope, 0.0, 180.0)?;
    range("height", entry.height, -HEIGHT_LIMIT, HEIGHT_LIMIT)
}

/// The palette entry index in `params.index`.
fn index_param(params: &Value, palette: &InstancePalette) -> Result<usize, RpcError> {
    let index = params.get("index").and_then(Value::as_u64).ok_or_else(|| {
        bad(
            "instance_palette_bad_index",
            "`index` must be a palette entry index",
        )
    })?;
    usize::try_from(index)
        .ok()
        .filter(|i| *i < palette.entries.len())
        .ok_or_else(|| {
            missing(
                "instance_palette_unknown_entry",
                format!("no palette entry {index}"),
            )
        })
}

/// `editor.instance_palette`.
fn palette_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // Validate on a copy and write it back only when the whole call is valid.
    let mut palette = world
        .get_resource::<InstancePalette>()
        .cloned()
        .unwrap_or_default();
    let op = params.get("op").and_then(Value::as_str).unwrap_or("get");
    match op {
        "get" => {}
        "add" => {
            if palette.entries.len() >= MAX_PALETTE_ENTRIES {
                return Err(bad(
                    "instance_palette_full",
                    format!("a palette holds at most {MAX_PALETTE_ENTRIES} entries"),
                ));
            }
            if params.get("mesh").and_then(Value::as_str).is_none() {
                return Err(bad("instance_palette_bad_field", "`add` needs `mesh`"));
            }
            let mut entry = PaletteEntry::new(String::new());
            edit_entry(&mut entry, params)?;
            palette.entries.push(entry);
        }
        "set" => {
            let index = index_param(params, &palette)?;
            let mut entry = palette.entries[index].clone();
            edit_entry(&mut entry, params)?;
            palette.entries[index] = entry;
        }
        "remove" => {
            let index = index_param(params, &palette)?;
            palette.entries.remove(index);
        }
        "clear" => palette.entries.clear(),
        other => {
            return Err(bad(
                "instance_palette_bad_op",
                format!("unknown op `{other}` (get, add, set, remove, clear)"),
            ));
        }
    }
    if let Some(radius) = number(params, "radius")? {
        if radius.is_nan() || radius <= 0.0 || radius > MAX_RADIUS {
            return Err(bad(
                "instance_palette_bad_field",
                format!("radius must be in (0, {MAX_RADIUS}] meters"),
            ));
        }
        palette.radius = radius;
    }
    if let Some(seed) = params.get("seed").filter(|v| !v.is_null()) {
        palette.seed = seed.as_u64().ok_or_else(|| {
            bad(
                "instance_palette_bad_field",
                "`seed` must be a non-negative integer",
            )
        })?;
    }
    let out = palette.to_json();
    if op != "get" || params.get("radius").is_some() || params.get("seed").is_some() {
        world.insert_resource(palette);
    }
    Ok(out)
}

/// `editor.instance_brush`.
fn brush_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mode_name = params.get("mode").and_then(Value::as_str).unwrap_or_default();
    let mode = BrushMode::from_name(mode_name).ok_or_else(|| {
        bad(
            "instance_brush_bad_mode",
            "`mode` must be paint, place, erase, select, reapply or fill",
        )
    })?;
    let points = if mode != BrushMode::Fill && params.get("points").is_some_and(|v| !v.is_null()) {
        mesh_brush::rpc_points::<2>(params, "points", |error| {
            RpcError::invalid_params(error.to_string())
        })
        .map_err(|error| bad("instance_brush_bad_points", error.message))?
    } else {
        Vec::new()
    };
    let radius = match params.get("radius").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(
            v.as_f64()
                .map(|r| r as f32)
                .filter(|r| *r > 0.0 && *r <= MAX_RADIUS)
                .ok_or_else(|| {
                    bad(
                        "instance_brush_bad_radius",
                        format!("radius must be in (0, {MAX_RADIUS}] meters"),
                    )
                })?,
        ),
    };
    let seed = match params.get("seed").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| bad("instance_brush_bad_seed", "`seed` must be a non-negative integer"))?,
        ),
    };
    let entry = match params.get("entry").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => Some(v.as_u64().and_then(|i| usize::try_from(i).ok()).ok_or_else(|| {
            bad(
                "instance_brush_bad_entry",
                "`entry` must be a palette entry index",
            )
        })?),
    };
    let target = if mode == BrushMode::Fill {
        match params.get("entity") {
            None | Some(Value::Null) => world.get_resource::<Selection>().and_then(Selection::primary),
            Some(_) => Some(crate::undo_agent::live_entity(world, params, "entity")?),
        }
    } else {
        None
    };
    let (view, size) = crate::handles::pane_view(world, params)?;
    // A one-call radius: the stroke uses it and the palette keeps its own.
    let saved = world.get_resource::<InstancePalette>().cloned();
    if let Some(radius) = radius {
        let mut palette = saved.clone().unwrap_or_default();
        palette.radius = radius;
        world.insert_resource(palette);
    }
    let result = run_stroke(
        world,
        StrokeInput {
            mode,
            view: &view,
            size,
            points: &points,
            target,
            entry,
            seed,
        },
    );
    if radius.is_some() {
        let advanced = world.get_resource::<InstancePalette>().map(|p| p.seed);
        let mut restored = saved.unwrap_or_default();
        if let Some(seed) = advanced {
            restored.seed = seed;
        }
        world.insert_resource(restored);
    }
    let report = result?;
    Ok(json!({
        "mode": mode.name(),
        "entities": report.entities.iter().map(|e| e.to_bits()).collect::<Vec<_>>(),
        "count": report.entities.len(),
        "filtered": report.filtered,
        "missed": report.missed,
        "truncated": report.truncated,
        "undoable": report.undoable,
    }))
}

const BRUSH_PARAMS: [ParamSchema; 9] = [
    ParamSchema {
        name: "mode",
        kind: "string",
        required: true,
        description: "paint, place, erase, select, reapply or fill.",
    },
    ParamSchema {
        name: "points",
        kind: "array",
        required: false,
        description: "Ordered pane pixels [[x, y], ...]. Required for paint, place, erase and select; reapply without points re-tunes the selection; fill ignores them.",
    },
    ParamSchema {
        name: "radius",
        kind: "number",
        required: false,
        description: "Brush radius in meters for this stroke. Default: the palette's radius.",
    },
    ParamSchema {
        name: "entry",
        kind: "integer",
        required: false,
        description: "Palette entry index place uses. Default: the first enabled entry.",
    },
    ParamSchema {
        name: "entity",
        kind: "integer",
        required: false,
        description: "The mesh entity fill covers. Default: the primary selection.",
    },
    ParamSchema {
        name: "seed",
        kind: "integer",
        required: false,
        description: "Seed of the candidate positions. Default: the palette's seed, which then advances.",
    },
    ParamSchema {
        name: "width",
        kind: "number",
        required: false,
        description: "Pane width in pixels. Default 640.",
    },
    ParamSchema {
        name: "height",
        kind: "number",
        required: false,
        description: "Pane height in pixels. Default 480.",
    },
    ParamSchema {
        name: "view",
        kind: "string",
        required: false,
        description: "Pane camera: perspective (default), top, front or side.",
    },
];

const PALETTE_PARAMS: [ParamSchema; 16] = [
    ParamSchema {
        name: "op",
        kind: "string",
        required: false,
        description: "get (default), add, set, remove or clear.",
    },
    ParamSchema {
        name: "index",
        kind: "integer",
        required: false,
        description: "The entry set and remove change.",
    },
    ParamSchema {
        name: "mesh",
        kind: "string",
        required: false,
        description: "Mesh path under assets/ or a built-in (builtin:cube). Required for add.",
    },
    ParamSchema {
        name: "enabled",
        kind: "boolean",
        required: false,
        description: "Whether the entry places and its instances are edited.",
    },
    ParamSchema {
        name: "density",
        kind: "number",
        required: false,
        description: "Instances per square meter, 0 to 100. Default 0.5.",
    },
    ParamSchema {
        name: "scale_min",
        kind: "number",
        required: false,
        description: "Smallest uniform scale. Default 1.",
    },
    ParamSchema {
        name: "scale_max",
        kind: "number",
        required: false,
        description: "Largest uniform scale. Default 1.",
    },
    ParamSchema {
        name: "yaw_min",
        kind: "number",
        required: false,
        description: "Smallest rotation about the instance's up, degrees. Default 0.",
    },
    ParamSchema {
        name: "yaw_max",
        kind: "number",
        required: false,
        description: "Largest rotation about the instance's up, degrees. Default 360.",
    },
    ParamSchema {
        name: "align_to_normal",
        kind: "boolean",
        required: false,
        description: "Turn the instance's up onto the surface normal. Default true.",
    },
    ParamSchema {
        name: "slope_min",
        kind: "number",
        required: false,
        description: "Smallest surface slope placed on, degrees from world up. Default 0.",
    },
    ParamSchema {
        name: "slope_max",
        kind: "number",
        required: false,
        description: "Largest surface slope placed on, degrees. Default 90.",
    },
    ParamSchema {
        name: "height_min",
        kind: "number",
        required: false,
        description: "Lowest world height placed at, meters.",
    },
    ParamSchema {
        name: "height_max",
        kind: "number",
        required: false,
        description: "Highest world height placed at, meters.",
    },
    ParamSchema {
        name: "radius",
        kind: "number",
        required: false,
        description: "Brush radius in meters, any op.",
    },
    ParamSchema {
        name: "seed",
        kind: "integer",
        required: false,
        description: "Seed of the next stroke, any op.",
    },
];

/// The instance placement agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.instance_palette",
                tool: "instance_palette",
                description: "Reads or edits the instance brush palette: entries (mesh, enabled, density, scale and yaw ranges, align to normal, slope and height filters), the brush radius and the next stroke's seed. Tool state, not a document edit.",
                params: &PALETTE_PARAMS,
                result: "{ entries: [{ mesh, enabled, density, scale_min, scale_max, yaw_min, yaw_max, align_to_normal, slope_min, slope_max, height_min, height_max }], radius, seed }",
                mutating: true,
                permission: Permission::EditScene,
            },
            palette_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.instance_brush",
                tool: "instance_brush",
                description: "Runs one instance brush stroke along pane pixels on any drawn mesh or terrain: paint to the palette densities, place one per point, erase, select, reapply the palette to placed instances, or fill a mesh entity's surface. Instances land in the current level and layer; each stroke is one undo step.",
                params: &BRUSH_PARAMS,
                result: "{ mode, entities, count, filtered, missed, truncated, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            brush_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    use std::sync::Arc;

    use regia_agent::LocalReply;
    use regia_ecs::reflect::AppTypeRegistry;
    use regia_render::{CpuMesh, LabMaterial};
    use regia_scene::GlobalTransform;

    fn spawn_box(world: &mut World, half: [f32; 3], transform: Transform) -> Entity {
        let (vertices, indices) = regia_render::box_mesh(half);
        world
            .spawn((
                transform,
                GlobalTransform(transform.compute_affine()),
                MeshRenderer::new(
                    Arc::new(CpuMesh { vertices, indices }),
                    Arc::new(LabMaterial::default()),
                ),
            ))
            .id()
    }

    fn spawn_flat_terrain(world: &mut World) -> Entity {
        use regia_terrain::{CdlodConfig, Terrain, TerrainLayers, TerrainMap};
        let n = 129u32;
        let map =
            TerrainMap::from_heights(n, n, vec![0.0; (n * n) as usize], 128.0, 100.0, 0.0).expect("map");
        let terrain = Terrain::new(
            &map.to_heightfield(),
            128.0,
            100.0,
            0.0,
            CdlodConfig::default(),
            4,
            TerrainLayers::default(),
        )
        .expect("terrain");
        world.spawn(terrain).id()
    }

    fn agent_world() -> World {
        let mut world = World::new();
        world.init_resource::<regia_app::Time>();
        crate::agent_ext::install(&mut world);
        {
            let registry = world.resource::<AppTypeRegistry>().clone();
            let mut registry = registry.write();
            registry.register::<Transform>();
            registry.register::<MeshSource>();
        }
        world
    }

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, Value> {
        match regia_agent::call_local(world, method, params, None) {
            LocalReply::Done(Ok(result)) => Ok(result),
            LocalReply::Done(Err(error)) => Err(serde_json::to_value(&error).unwrap()),
            LocalReply::Pending(_) => panic!("{method}: answered later"),
        }
    }

    fn reason(error: &Value) -> &str {
        error["data"]["reason"].as_str().unwrap_or_default()
    }

    fn undo_depth(world: &World) -> usize {
        world
            .get_resource::<crate::command::UndoStack>()
            .map_or(0, crate::command::UndoStack::undo_depth)
    }

    fn cube_count(world: &mut World) -> usize {
        let mut query = world.query::<&MeshSource>();
        query
            .iter(world)
            .filter(|s| s.mesh == MeshSource::BUILTIN_CUBE)
            .count()
    }

    fn pixel(world: &World, view: &str, at: Vec3) -> [f32; 2] {
        let (camera, size) = crate::handles::pane_view(world, &json!({ "view": view })).unwrap();
        let p = camera.project(at, size).expect("on screen");
        [p.x, p.y]
    }

    #[test]
    fn wld01_paint_on_terrain_is_one_undo_step_in_density() {
        let mut world = agent_world();
        let terrain = spawn_flat_terrain(&mut world);
        let ground = regia_pick::raycast_terrain(&world, Vec3::new(0.0, 500.0, 0.0), Vec3::NEG_Y, 1000.0)
            .expect("terrain under origin");
        assert_eq!(ground.entity, terrain);
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "add", "mesh": "builtin:cube", "density": 1.0, "scale_min": 0.5, "scale_max": 2.0, "radius": 2.0 }),
        )
        .unwrap();
        let p = pixel(&world, "top", ground.point);
        let depth = undo_depth(&world);
        let out = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "paint", "points": [p], "view": "top", "seed": 7 }),
        )
        .unwrap();
        let count = out["count"].as_u64().unwrap() as usize;
        // density 1 over a 2 m disc: 12 or 13 instances.
        assert!((12..=13).contains(&count), "{out}");
        assert_eq!(undo_depth(&world), depth + 1);
        assert_eq!(cube_count(&mut world), count);
        for bits in out["entities"].as_array().unwrap() {
            let entity = Entity::from_bits(bits.as_u64().unwrap());
            let t = *world.get::<Transform>(entity).unwrap();
            assert!(
                (t.translation.y - ground.point.y).abs() < 1e-3,
                "on the ground: {t:?}"
            );
            assert!(
                Vec2::new(t.translation.x - ground.point.x, t.translation.z - ground.point.z).length()
                    <= 2.0 + 1e-3
            );
            assert!((0.5..=2.0).contains(&t.scale.x));
        }
        // Painting the same disc again adds nothing: the disc is at density.
        let again = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "paint", "points": [p], "view": "top", "seed": 8 }),
        )
        .unwrap();
        assert!(again["count"].as_u64().unwrap() <= 1, "{again}");
        call(&mut world, "editor.undo", json!({})).unwrap();
        if again["undoable"] == json!(true) {
            call(&mut world, "editor.undo", json!({})).unwrap();
        }
        assert_eq!(cube_count(&mut world), 0);
        call(&mut world, "editor.redo", json!({})).unwrap();
        assert_eq!(cube_count(&mut world), count);
    }

    #[test]
    fn wld01_place_on_static_mesh_aligns_to_normal() {
        let mut world = agent_world();
        // A box whose +Z face looks at the front camera.
        spawn_box(&mut world, [2.0; 3], Transform::IDENTITY);
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "add", "mesh": "builtin:cube", "yaw_min": 0.0, "yaw_max": 0.0 }),
        )
        .unwrap();
        let p = pixel(&world, "front", Vec3::new(0.5, 0.5, 2.0));
        let out = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "place", "points": [p], "view": "front" }),
        )
        .unwrap();
        assert_eq!(out["count"], json!(1), "{out}");
        let entity = Entity::from_bits(out["entities"][0].as_u64().unwrap());
        let t = *world.get::<Transform>(entity).unwrap();
        assert!((t.translation.z - 2.0).abs() < 1e-3, "{t:?}");
        assert!(
            (t.rotation * Vec3::Y).distance(Vec3::Z) < 1e-3,
            "up along the face normal: {t:?}"
        );
        // The slope filter refuses a vertical face.
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "set", "index": 0, "slope_max": 45.0 }),
        )
        .unwrap();
        let out = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "place", "points": [p], "view": "front" }),
        )
        .unwrap();
        assert_eq!(out["count"], json!(0));
        assert_eq!(out["filtered"], json!(1));
        assert_eq!(out["undoable"], json!(false));
    }

    #[test]
    fn wld01_erase_and_select_act_on_enabled_entries_inside_the_disc() {
        let mut world = agent_world();
        spawn_flat_terrain(&mut world);
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "add", "mesh": "builtin:cube" }),
        )
        .unwrap();
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "add", "mesh": "builtin:sphere" }),
        )
        .unwrap();
        let ground = |x: f32| {
            regia_pick::raycast_terrain(&world, Vec3::new(x, 500.0, 0.0), Vec3::NEG_Y, 1000.0)
                .unwrap()
                .point
        };
        let (near, far) = (ground(0.0), ground(6.0));
        let pn = pixel(&world, "top", near);
        let pf = pixel(&world, "top", far);
        call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "place", "points": [pn, pf], "view": "top", "entry": 0 }),
        )
        .unwrap();
        call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "place", "points": [pn], "view": "top", "entry": 1 }),
        )
        .unwrap();
        let selected = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "select", "points": [pn], "view": "top" }),
        )
        .unwrap();
        assert_eq!(
            selected["count"],
            json!(2),
            "cube and sphere at the near point: {selected}"
        );
        assert_eq!(world.resource::<Selection>().entities().len(), 2);
        // Disabled entries are protected.
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "set", "index": 1, "enabled": false }),
        )
        .unwrap();
        let depth = undo_depth(&world);
        let erased = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "erase", "points": [pn], "view": "top" }),
        )
        .unwrap();
        assert_eq!(erased["count"], json!(1), "{erased}");
        assert_eq!(undo_depth(&world), depth + 1);
        assert_eq!(cube_count(&mut world), 1, "the far cube stays");
        call(&mut world, "editor.undo", json!({})).unwrap();
        assert_eq!(cube_count(&mut world), 2);
    }

    #[test]
    fn wld01_reapply_retunes_scale_in_one_undo_step() {
        let mut world = agent_world();
        spawn_flat_terrain(&mut world);
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "add", "mesh": "builtin:cube", "density": 2.0, "radius": 1.5 }),
        )
        .unwrap();
        let ground =
            regia_pick::raycast_terrain(&world, Vec3::new(0.0, 500.0, 0.0), Vec3::NEG_Y, 1000.0).unwrap();
        let p = pixel(&world, "top", ground.point);
        let painted = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "paint", "points": [p], "view": "top", "seed": 3 }),
        )
        .unwrap();
        let count = painted["count"].as_u64().unwrap();
        assert!(count > 0);
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "set", "index": 0, "scale_min": 3.0, "scale_max": 4.0 }),
        )
        .unwrap();
        let depth = undo_depth(&world);
        let out = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "reapply", "points": [p], "view": "top" }),
        )
        .unwrap();
        assert_eq!(out["count"].as_u64().unwrap(), count, "{out}");
        assert_eq!(undo_depth(&world), depth + 1);
        let scales: Vec<f32> = painted["entities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                world
                    .get::<Transform>(Entity::from_bits(b.as_u64().unwrap()))
                    .unwrap()
                    .scale
                    .x
            })
            .collect();
        assert!(scales.iter().all(|s| (3.0..=4.0).contains(s)), "{scales:?}");
        call(&mut world, "editor.undo", json!({})).unwrap();
        let back = world
            .get::<Transform>(Entity::from_bits(painted["entities"][0].as_u64().unwrap()))
            .unwrap()
            .scale
            .x;
        assert!((back - 1.0).abs() < 1e-6);
    }

    #[test]
    fn wld01_fill_covers_a_selected_mesh_surface() {
        let mut world = agent_world();
        let target = spawn_box(&mut world, [1.0; 3], Transform::IDENTITY);
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "add", "mesh": "builtin:cube", "density": 2.0, "slope_max": 1.0 }),
        )
        .unwrap();
        let out = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "fill", "entity": target.to_bits(), "seed": 11 }),
        )
        .unwrap();
        // 24 m² of box at 2/m² gives 48 candidates; only the top face (4 m²) passes slope <= 1°.
        let count = out["count"].as_u64().unwrap();
        assert!(count > 0 && count < 48, "{out}");
        assert_eq!(count + out["filtered"].as_u64().unwrap(), 48);
        for bits in out["entities"].as_array().unwrap() {
            let t = *world
                .get::<Transform>(Entity::from_bits(bits.as_u64().unwrap()))
                .unwrap();
            assert!((t.translation.y - 1.0).abs() < 1e-4, "on the top face: {t:?}");
        }
        assert_eq!(out["undoable"], json!(true));
    }

    #[test]
    fn wld01_refusals_leave_the_palette_and_level_unchanged() {
        let mut world = agent_world();
        let err = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "paint", "points": [[1.0, 1.0]] }),
        )
        .unwrap_err();
        assert_eq!(reason(&err), "instance_brush_empty_palette");
        let err = call(&mut world, "editor.instance_brush", json!({ "mode": "smudge" })).unwrap_err();
        assert_eq!(reason(&err), "instance_brush_bad_mode");
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "add", "mesh": "builtin:cube" }),
        )
        .unwrap();
        let before = world.resource::<InstancePalette>().clone();
        for (params, code) in [
            (
                json!({ "op": "set", "index": 0, "scale_min": 5.0, "scale_max": 1.0 }),
                "instance_palette_bad_field",
            ),
            (
                json!({ "op": "set", "index": 0, "density": -1.0 }),
                "instance_palette_bad_field",
            ),
            (
                json!({ "op": "set", "index": 4 }),
                "instance_palette_unknown_entry",
            ),
            (json!({ "op": "add" }), "instance_palette_bad_field"),
            (json!({ "op": "twist" }), "instance_palette_bad_op"),
            (
                json!({ "op": "get", "radius": 0.0 }),
                "instance_palette_bad_field",
            ),
        ] {
            let err = call(&mut world, "editor.instance_palette", params.clone()).unwrap_err();
            assert_eq!(reason(&err), code, "{params}");
        }
        assert_eq!(*world.resource::<InstancePalette>(), before);
        for (params, code) in [
            (
                json!({ "mode": "paint", "points": [[1.0, 1.0]], "radius": -2.0 }),
                "instance_brush_bad_radius",
            ),
            (
                json!({ "mode": "place", "points": [[1.0, 1.0]], "entry": 9 }),
                "instance_brush_unknown_entry",
            ),
            (
                json!({ "mode": "paint", "points": [] }),
                "instance_brush_bad_points",
            ),
            (json!({ "mode": "paint" }), "instance_brush_no_points"),
            (json!({ "mode": "fill" }), "instance_brush_no_target"),
            (
                json!({ "mode": "paint", "points": [[1.0, 1.0]], "seed": -1 }),
                "instance_brush_bad_seed",
            ),
        ] {
            let err = call(&mut world, "editor.instance_brush", params.clone()).unwrap_err();
            assert_eq!(reason(&err), code, "{params}");
        }
        assert_eq!(undo_depth(&world), 0);
        assert_eq!(cube_count(&mut world), 0);
    }

    #[test]
    fn wld01_guid_draws_are_stable_and_inside_ranges() {
        let mut entry = PaletteEntry::new("builtin:cube");
        entry.scale = [2.0, 3.0];
        entry.yaw = [10.0, 20.0];
        let guid = Guid::from_u128(0x1234_5678_9abc_def0_0fed_cba9_8765_4321);
        let a = entry.instance_transform(guid, Vec3::ZERO, Vec3::Y);
        let b = entry.instance_transform(guid, Vec3::ZERO, Vec3::Y);
        assert_eq!(a, b);
        assert!((2.0..=3.0).contains(&a.scale.x));
        let (axis, angle) = a.rotation.to_axis_angle();
        assert!(
            axis.y.abs() > 0.99 && (10.0..=20.0).contains(&angle.to_degrees()),
            "{axis} {angle}"
        );
        assert!(entry.accepts(Vec3::ZERO, Vec3::Y));
        entry.slope = [10.0, 30.0];
        assert!(!entry.accepts(Vec3::ZERO, Vec3::Y));
        entry.slope = [0.0, 90.0];
        entry.height = [5.0, 6.0];
        assert!(!entry.accepts(Vec3::new(0.0, 4.0, 0.0), Vec3::Y));
        assert_eq!(instance_name("assets/props/rock_a.glb"), "rock_a");
        assert_eq!(instance_name("builtin:cube"), "cube");
    }

    #[test]
    fn wld01_reapply_selection_and_align_to_normal_off() {
        let mut world = agent_world();
        spawn_box(&mut world, [2.0; 3], Transform::IDENTITY);
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "add", "mesh": "builtin:cube", "yaw_min": 0.0, "yaw_max": 0.0 }),
        )
        .unwrap();
        let p = pixel(&world, "front", Vec3::new(0.5, 0.5, 2.0));
        let placed = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "place", "points": [p], "view": "front" }),
        )
        .unwrap();
        let entity = Entity::from_bits(placed["entities"][0].as_u64().unwrap());
        let before = *world.get::<Transform>(entity).unwrap();
        assert!((before.rotation * Vec3::Y).distance(Vec3::Z) < 1e-3);

        // Select the placed instance, switch align_to_normal off, and reapply with no points.
        call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "select", "points": [p], "view": "front" }),
        )
        .unwrap();
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "set", "index": 0, "align_to_normal": false }),
        )
        .unwrap();
        let depth = undo_depth(&world);
        let retuned = call(&mut world, "editor.instance_brush", json!({ "mode": "reapply" })).unwrap();
        assert_eq!(retuned["count"], json!(1), "{retuned}");
        assert_eq!(retuned["undoable"], json!(true));
        assert_eq!(undo_depth(&world), depth + 1);
        let after = *world.get::<Transform>(entity).unwrap();
        assert_eq!(after.translation, before.translation);
        assert!((after.rotation * Vec3::Y).distance(Vec3::Y) < 1e-3, "{after:?}");

        // A second reapply with the same settings changes nothing and pushes no undo step.
        let noop = call(&mut world, "editor.instance_brush", json!({ "mode": "reapply" })).unwrap();
        assert_eq!(noop["count"], json!(0), "{noop}");
        assert_eq!(noop["undoable"], json!(false));
        assert_eq!(undo_depth(&world), depth + 1);

        // Undo restores alignment to the box face normal.
        call(&mut world, "editor.undo", json!({})).unwrap();
        let restored = *world.get::<Transform>(entity).unwrap();
        assert!(
            (restored.rotation * Vec3::Y).distance(Vec3::Z) < 1e-3,
            "{restored:?}"
        );
    }

    #[test]
    fn wld01_height_filter_fill_selection_and_palette_ops() {
        let mut world = agent_world();
        spawn_flat_terrain(&mut world);
        let ground = regia_pick::raycast_terrain(&world, Vec3::new(0.0, 500.0, 0.0), Vec3::NEG_Y, 1000.0)
            .unwrap()
            .point;
        call(
            &mut world,
            "editor.instance_palette",
            json!({
                "op": "add",
                "mesh": "builtin:cube",
                "height_min": ground.y + 10.0,
                "height_max": ground.y + 20.0,
                "radius": 2.5,
                "seed": 42
            }),
        )
        .unwrap();
        let p = pixel(&world, "top", ground);
        // Height filter drops the ground point; one-call radius leaves palette.radius unchanged while seed advances.
        let filtered = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "place", "points": [p], "view": "top", "radius": 9.0 }),
        )
        .unwrap();
        assert_eq!(filtered["count"], json!(0));
        assert_eq!(filtered["filtered"], json!(1));
        let pal = call(&mut world, "editor.instance_palette", json!({ "op": "get" })).unwrap();
        assert_eq!(pal["radius"], json!(2.5));
        assert_eq!(pal["seed"], json!(43));

        // Disabled entry refuses explicit place.
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "add", "mesh": "builtin:sphere", "enabled": false }),
        )
        .unwrap();
        let err = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "place", "points": [p], "view": "top", "entry": 1 }),
        )
        .unwrap_err();
        assert_eq!(reason(&err), "instance_brush_disabled_entry");

        // Fill on an entity without a mesh returns instance_brush_no_mesh.
        let empty = world.spawn_empty().id();
        world
            .get_resource_or_insert_with::<Selection>(Selection::default)
            .select_only(&[empty]);
        let err = call(&mut world, "editor.instance_brush", json!({ "mode": "fill" })).unwrap_err();
        assert_eq!(reason(&err), "instance_brush_no_mesh");

        // Fill without `entity` uses the primary selection.
        let target = spawn_box(
            &mut world,
            [1.0; 3],
            Transform::from_translation(Vec3::new(0.0, 15.0, 0.0)),
        );
        world.resource_mut::<Selection>().select_only(&[target]);
        let filled = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "fill", "seed": 5 }),
        )
        .unwrap();
        assert!(filled["count"].as_u64().unwrap() > 0, "{filled}");

        // Remove and clear ops.
        let after_remove = call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "remove", "index": 0 }),
        )
        .unwrap();
        assert_eq!(after_remove["entries"].as_array().unwrap().len(), 1);
        let after_clear = call(&mut world, "editor.instance_palette", json!({ "op": "clear" })).unwrap();
        assert!(after_clear["entries"].as_array().unwrap().is_empty());
    }

    #[test]
    fn wld01_multi_dab_paint_does_not_stack_and_undoes_in_one_step() {
        let mut world = agent_world();
        spawn_flat_terrain(&mut world);
        call(
            &mut world,
            "editor.instance_palette",
            json!({ "op": "add", "mesh": "builtin:cube", "density": 1.0, "radius": 1.5 }),
        )
        .unwrap();
        let ground = |x: f32| {
            regia_pick::raycast_terrain(&world, Vec3::new(x, 500.0, 0.0), Vec3::NEG_Y, 1000.0)
                .unwrap()
                .point
        };
        let p0 = pixel(&world, "top", ground(-4.0));
        let p1 = pixel(&world, "top", ground(4.0));
        let ground_y = ground(0.0).y;
        let depth = undo_depth(&world);
        let out = call(
            &mut world,
            "editor.instance_brush",
            json!({ "mode": "paint", "points": [p0, p1], "view": "top", "seed": 19 }),
        )
        .unwrap();
        let count = out["count"].as_u64().unwrap() as usize;
        // Multiple dabs along an 8 m stroke with radius 1.5 m place well over a single disc (~7).
        assert!(count > 12, "{out}");
        assert_eq!(undo_depth(&world), depth + 1);
        for bits in out["entities"].as_array().unwrap() {
            let t = *world
                .get::<Transform>(Entity::from_bits(bits.as_u64().unwrap()))
                .unwrap();
            assert!((t.translation.y - ground_y).abs() < 1e-3, "not stacked: {t:?}");
        }
        call(&mut world, "editor.undo", json!({})).unwrap();
        assert_eq!(cube_count(&mut world), 0);
    }
}
