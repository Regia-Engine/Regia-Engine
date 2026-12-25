// SPDX-License-Identifier: MPL-2.0
//! Road-driven cut-and-fill corridor resolution (`docs/specs/82-terrain-editing.md` § 16.6-16.7,
//! ADR-16096).
//!
//! Links corridors to frozen `.road.ron` v1 profiles (`crate::road::RoadProfile`) and `RoadOf`
//! spline entities strictly from the corridor side without altering `.road.ron` or `RoadOf`:
//!
//! - Loads `.road.ron` assets with project-root path confinement and structured error reporting
//!   (missing or malformed road assets never panic).
//! - Resolves single or multiple `RoadOf` + `Spline` entities in deterministic `Entity::to_bits()`
//!   order, optionally expanding to intersecting/connected roads so junctions blend cleanly.
//! - Derives corridor bed half-widths, crown cross-fall and junction cut-back margin from each
//!   road's `.road.ron` profile.
//! - Computes a deterministic BLAKE3 `road_revision_hash` over all linked road splines, transforms,
//!   `.road.ron` bytes and the base `CorridorProfile` so editors can automatically re-derive live
//!   previews on any road edit.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use regia_app::prelude::*;
use regia_core::math::Affine3A;
use regia_scene::components::Name;
use regia_scene::spline::Spline;
use regia_scene::{GlobalTransform, Transform};
use regia_terrain::{
    CorridorApplyOptions, CorridorApplyOutcome, CorridorBranch, CorridorError, CorridorEvaluation,
    CorridorProfile, CorridorRoadMetrics, CorridorRoadSource, apply_corridor_network_to_world,
    preview_corridor_network_in_world,
};

use crate::road::{RoadOf, RoadProfile};

/// Largest `.road.ron` file read by the corridor resolver, bytes (1 MiB).
pub const MAX_ROAD_FILE_BYTES: usize = 1 << 20;

/// Errors raised while resolving linked road splines or `.road.ron` assets for cut-and-fill
/// corridor evaluation. [`Self::code`] is the agent protocol error code.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum RoadCorridorError {
    /// No project root is available to load relative `.road.ron` assets.
    #[error("cannot load road asset `{path}`: no open project root")]
    NoProjectRoot {
        /// Requested project-relative asset path.
        path: String,
    },
    /// The `.road.ron` asset path is empty, absolute, contains `..`, or escapes the project root.
    #[error("invalid road asset path `{path}`: {reason}")]
    InvalidRoadAssetPath {
        /// Offending path string.
        path: String,
        /// Human-readable reason.
        reason: String,
    },
    /// The `.road.ron` asset file does not exist or could not be read.
    #[error("road asset `{path}` not found or unreadable: {reason}")]
    RoadAssetMissing {
        /// Requested project-relative asset path.
        path: String,
        /// Human-readable reason.
        reason: String,
    },
    /// The `.road.ron` asset file exceeds [`MAX_ROAD_FILE_BYTES`] or failed to parse.
    #[error("road asset `{path}` parse error: {reason}")]
    RoadAssetParse {
        /// Requested project-relative asset path.
        path: String,
        /// Parse error message.
        reason: String,
    },
    /// An explicit road entity id does not exist or lacks a [`Spline`] component.
    #[error("road entity {entity_bits} not found or has no Spline component")]
    RoadEntityNotFound {
        /// Raw entity bits.
        entity_bits: u64,
    },
    /// No matching road spline entity was found in the world for the given selector.
    #[error("no road spline entity found in world matching {selector}")]
    NoMatchingRoadSplines {
        /// Human-readable selector summary.
        selector: String,
    },
    /// Underlying corridor evaluation or edit-layer error.
    #[error("{0}")]
    Corridor(#[from] CorridorError),
}

impl RoadCorridorError {
    /// Lowercase ASCII error code for the agent protocol (`book/agents/terrain-corridor.md`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoProjectRoot { .. } => "corridor_road_no_project",
            Self::InvalidRoadAssetPath { .. } => "corridor_road_invalid_path",
            Self::RoadAssetMissing { .. } => "corridor_road_not_found",
            Self::RoadAssetParse { .. } => "corridor_road_parse_error",
            Self::RoadEntityNotFound { .. } => "corridor_road_entity_not_found",
            Self::NoMatchingRoadSplines { .. } => "corridor_road_spline_not_found",
            Self::Corridor(e) => e.code(),
        }
    }
}

/// Converts a frozen `.road.ron` v1 [`RoadProfile`] into [`CorridorRoadMetrics`].
#[must_use]
pub fn road_metrics_from_profile(road: &RoadProfile) -> CorridorRoadMetrics {
    CorridorRoadMetrics {
        width_m: f64::from(road.width_m),
        shoulders_m: [f64::from(road.shoulders_m.0), f64::from(road.shoulders_m.1)],
        cross_slope_pct: f64::from(road.cross_slope_pct),
        flatten_extra_m: f64::from(road.terrain.flatten_extra_m),
        junction_margin_m: f64::from(road.junction.margin_m),
    }
}

/// Loads and parses a `.road.ron` v1 file under `project_root` with strict path confinement.
///
/// Returns `(RoadProfile, raw_text)`. Missing or malformed files return [`RoadCorridorError`] and
/// never panic.
///
/// # Errors
///
/// Returns [`RoadCorridorError::InvalidRoadAssetPath`], [`RoadCorridorError::RoadAssetMissing`],
/// or [`RoadCorridorError::RoadAssetParse`].
pub fn load_road_profile_file(
    project_root: &Path,
    rel_path: &str,
) -> Result<(RoadProfile, String), RoadCorridorError> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(RoadCorridorError::InvalidRoadAssetPath {
            path: rel_path.to_owned(),
            reason: "must be a non-empty relative path (<= 512 bytes, forward slashes)".into(),
        });
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(RoadCorridorError::InvalidRoadAssetPath {
            path: rel_path.to_owned(),
            reason: "must be relative to the project root without `..`".into(),
        });
    }
    let full = project_root.join(rel);
    let canon_root =
        std::fs::canonicalize(project_root).map_err(|e| RoadCorridorError::RoadAssetMissing {
            path: trimmed.to_owned(),
            reason: format!("project root unreadable: {e}"),
        })?;
    let canon_file = std::fs::canonicalize(&full).map_err(|e| RoadCorridorError::RoadAssetMissing {
        path: trimmed.to_owned(),
        reason: e.to_string(),
    })?;
    if !canon_file.starts_with(&canon_root) {
        return Err(RoadCorridorError::InvalidRoadAssetPath {
            path: trimmed.to_owned(),
            reason: "path escapes project root via symlink".into(),
        });
    }
    let meta = std::fs::metadata(&canon_file).map_err(|e| RoadCorridorError::RoadAssetMissing {
        path: trimmed.to_owned(),
        reason: e.to_string(),
    })?;
    if meta.len() as usize > MAX_ROAD_FILE_BYTES {
        return Err(RoadCorridorError::RoadAssetParse {
            path: trimmed.to_owned(),
            reason: format!("file is {} bytes (max {MAX_ROAD_FILE_BYTES})", meta.len()),
        });
    }
    let text = std::fs::read_to_string(&canon_file).map_err(|e| RoadCorridorError::RoadAssetMissing {
        path: trimmed.to_owned(),
        reason: e.to_string(),
    })?;
    if text.len() > MAX_ROAD_FILE_BYTES {
        return Err(RoadCorridorError::RoadAssetParse {
            path: trimmed.to_owned(),
            reason: format!("file is {} bytes (max {MAX_ROAD_FILE_BYTES})", text.len()),
        });
    }
    let profile = RoadProfile::from_ron(&text).map_err(|e| RoadCorridorError::RoadAssetParse {
        path: trimmed.to_owned(),
        reason: e,
    })?;
    Ok((profile, text))
}

/// Request specifying which road spline(s) and `.road.ron` asset(s) drive a corridor evaluation.
#[derive(Clone, Debug, Default)]
pub struct RoadCorridorRequest {
    /// Base corridor grading profile (if `profile.source_road` is set, its fields serve as
    /// defaults when the request overrides below are `None`).
    pub profile: CorridorProfile,
    /// Optional `.road.ron` asset path override.
    pub road_asset: Option<String>,
    /// Optional explicit road spline entities to evaluate (each entity uses `road_asset` if set,
    /// otherwise its own [`RoadOf::profile`]).
    pub road_entities: Vec<Entity>,
    /// Optional scene entity `Name` filter when scanning the world for [`RoadOf`] splines.
    pub road_name: Option<String>,
    /// Optional horizontal station slice `[start_m, end_m]` override.
    pub station_range_m: Option<[f64; 2]>,
    /// When `true`, expands the selection to include any other [`RoadOf`] spline in the world
    /// meeting a selected road so junctions blend smoothly without steps.
    pub include_connected_roads: bool,
}

/// One resolved road branch ready for multi-branch corridor evaluation.
#[derive(Clone, Debug)]
pub struct ResolvedRoadBranch {
    /// Scene entity holding the road [`Spline`].
    pub entity: Entity,
    /// Project-relative `.road.ron` asset path used for this branch.
    pub road_asset: String,
    /// Centerline spline cloned from `entity`.
    pub spline: Spline,
    /// World transform of `entity`, if any.
    pub transform: Option<Affine3A>,
    /// Derived corridor profile (bed half-widths and crown synchronized from `.road.ron`).
    pub profile: CorridorProfile,
    /// Junction cut-back margin from `RoadJunction::margin_m`, meters.
    pub junction_margin_m: f64,
}

/// Fully resolved road-linked corridor branches plus their deterministic revision digest.
#[derive(Clone, Debug)]
pub struct ResolvedRoadCorridor {
    /// Branches in deterministic ascending `Entity::to_bits()` order.
    pub branches: Vec<ResolvedRoadBranch>,
    /// Deterministic BLAKE3 hex digest of all linked road splines, transforms, `.road.ron` file
    /// bytes, and base `CorridorProfile`. Any road edit changes this digest.
    pub road_revision_hash: String,
}

/// Outcome of previewing a road-linked corridor on a world's terrain entity.
#[derive(Clone, Debug)]
pub struct RoadCorridorPreviewOutcome {
    /// Resolved road branches and revision hash.
    pub resolved: ResolvedRoadCorridor,
    /// Evaluated corridor deltas, masks, preview polylines, volumes and junction diagnostics.
    pub evaluation: CorridorEvaluation,
}

/// Outcome of applying a road-linked corridor on a world's terrain entity.
#[derive(Clone, Debug)]
pub struct RoadCorridorApplyOutcome {
    /// Resolved road branches and revision hash.
    pub resolved: ResolvedRoadCorridor,
    /// Edit-layer apply outcome.
    pub apply: CorridorApplyOutcome,
}

/// Lists every entity in `world` carrying both [`Spline`] and [`RoadOf`], ordered deterministically
/// by entity id: `(entity, display_label, road_profile_path)`.
#[must_use]
pub fn list_road_entities(world: &World) -> Vec<(Entity, String, String)> {
    let mut items: Vec<(Entity, String, String)> = world
        .iter_entities()
        .filter_map(|er| {
            let _spline = er.get::<Spline>()?;
            let road_of = er.get::<RoadOf>()?;
            let ent = er.id();
            let label = er
                .get::<Name>()
                .map(|n| n.as_str().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("Road {}", ent.to_bits()));
            Some((ent, label, road_of.profile.clone()))
        })
        .collect();
    items.sort_by_key(|(e, _, _)| e.to_bits());
    items
}

fn entity_transform(world: &World, entity: Entity) -> Option<Affine3A> {
    world
        .get::<GlobalTransform>(entity)
        .map(|gt| gt.0)
        .or_else(|| world.get::<Transform>(entity).map(Transform::compute_affine))
}

fn sample_xz_polyline(spline: &Spline, transform: Option<&Affine3A>) -> Vec<[f64; 2]> {
    if spline.points.len() < 2 || spline.points.iter().any(|p| !p.position.is_finite()) {
        return Vec::new();
    }
    let curve = match transform {
        Some(tf) => spline.world_curve(tf),
        None => spline.curve(),
    };
    let len = curve.length_f64();
    if !(len.is_finite() && len > 1.0e-4) {
        return Vec::new();
    }
    let steps = ((len / 1.0).ceil() as usize).clamp(4, 4096);
    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let p = curve.at_distance_f64(len * (i as f64) / (steps as f64)).position;
        if p.is_finite() {
            pts.push([f64::from(p.x), f64::from(p.z)]);
        }
    }
    pts
}

fn polylines_meet_xz(a: &[[f64; 2]], b: &[[f64; 2]], tol_m: f64) -> bool {
    if a.len() < 2 || b.len() < 2 {
        return false;
    }
    let mut a_min = [f64::INFINITY; 2];
    let mut a_max = [f64::NEG_INFINITY; 2];
    for p in a {
        a_min[0] = a_min[0].min(p[0]);
        a_min[1] = a_min[1].min(p[1]);
        a_max[0] = a_max[0].max(p[0]);
        a_max[1] = a_max[1].max(p[1]);
    }
    let mut b_min = [f64::INFINITY; 2];
    let mut b_max = [f64::NEG_INFINITY; 2];
    for p in b {
        b_min[0] = b_min[0].min(p[0]);
        b_min[1] = b_min[1].min(p[1]);
        b_max[0] = b_max[0].max(p[0]);
        b_max[1] = b_max[1].max(p[1]);
    }
    if a_max[0] + tol_m < b_min[0]
        || b_max[0] + tol_m < a_min[0]
        || a_max[1] + tol_m < b_min[1]
        || b_max[1] + tol_m < a_min[1]
    {
        return false;
    }
    let tol2 = tol_m * tol_m;
    for pa in a.windows(2) {
        for pb in b.windows(2) {
            if seg_dist2_xz(pa[0], pa[1], pb[0], pb[1]) <= tol2 {
                return true;
            }
        }
    }
    false
}

fn seg_dist2_xz(p0: [f64; 2], p1: [f64; 2], q0: [f64; 2], q1: [f64; 2]) -> f64 {
    // Crossing test first.
    let r = [p1[0] - p0[0], p1[1] - p0[1]];
    let s = [q1[0] - q0[0], q1[1] - q0[1]];
    let denom = r[0] * s[1] - r[1] * s[0];
    if denom.abs() > 1.0e-12 {
        let qp = [q0[0] - p0[0], q0[1] - p0[1]];
        let t = (qp[0] * s[1] - qp[1] * s[0]) / denom;
        let u = (qp[0] * r[1] - qp[1] * r[0]) / denom;
        if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
            return 0.0;
        }
    }
    let pt_seg = |pt: [f64; 2], a: [f64; 2], b: [f64; 2]| -> f64 {
        let ab = [b[0] - a[0], b[1] - a[1]];
        let l2 = ab[0] * ab[0] + ab[1] * ab[1];
        let t = if l2 > 1.0e-18 {
            (((pt[0] - a[0]) * ab[0] + (pt[1] - a[1]) * ab[1]) / l2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let dx = pt[0] - (a[0] + ab[0] * t);
        let dz = pt[1] - (a[1] + ab[1] * t);
        dx * dx + dz * dz
    };
    pt_seg(p0, q0, q1)
        .min(pt_seg(p1, q0, q1))
        .min(pt_seg(q0, p0, p1))
        .min(pt_seg(q1, p0, p1))
}

/// Resolves road spline(s) and `.road.ron` profile(s) from `world` and `project_root` into
/// deterministic [`ResolvedRoadCorridor`] branches plus a revision hash.
///
/// # Errors
///
/// Returns [`RoadCorridorError`] if any referenced `.road.ron` asset is missing/unreadable/invalid,
/// an explicit entity lacks a [`Spline`], or no matching road splines exist.
pub fn resolve_road_corridor(
    world: &World,
    project_root: Option<&Path>,
    request: &RoadCorridorRequest,
) -> Result<ResolvedRoadCorridor, RoadCorridorError> {
    let _span = tracing::info_span!(target: "regia_procgen", "road_corridor.resolve").entered();
    request.profile.validate()?;

    let src = request.profile.source_road.as_ref();
    let effective_road_asset = request
        .road_asset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| src.map(|s| s.road_asset.trim()).filter(|s| !s.is_empty()))
        .map(str::to_owned);
    let effective_road_name = request
        .road_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            src.and_then(|s| s.road_name.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned);
    let effective_station_range = request
        .station_range_m
        .or_else(|| src.and_then(|s| s.station_range_m));
    if let Some([start, end]) = effective_station_range
        && !(start.is_finite() && end.is_finite() && start >= 0.0 && end > start && end <= 1_000_000.0)
    {
        return Err(RoadCorridorError::Corridor(CorridorError::InvalidProfile {
            field: "station_range_m",
            message: format!(
                "must be finite [start, end] with 0 <= start < end <= 1e6 (got [{start}, {end}])"
            ),
        }));
    }

    let mut road_cache: BTreeMap<String, (RoadProfile, String)> = BTreeMap::new();
    let load_cached = |cache: &mut BTreeMap<String, (RoadProfile, String)>,
                       asset_path: &str|
     -> Result<(RoadProfile, String), RoadCorridorError> {
        let key = asset_path.trim();
        if let Some(hit) = cache.get(key) {
            return Ok(hit.clone());
        }
        let root = project_root.ok_or_else(|| RoadCorridorError::NoProjectRoot { path: key.to_owned() })?;
        let loaded = load_road_profile_file(root, key)?;
        cache.insert(key.to_owned(), loaded.clone());
        Ok(loaded)
    };

    // Map of selected entity bits -> (Entity, road_asset_path, apply_station_range).
    let mut selected: BTreeMap<u64, (Entity, String, bool)> = BTreeMap::new();

    if !request.road_entities.is_empty() {
        for &ent in &request.road_entities {
            if world.get::<Spline>(ent).is_none() {
                return Err(RoadCorridorError::RoadEntityNotFound {
                    entity_bits: ent.to_bits(),
                });
            }
            let asset_path = request
                .road_asset
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    world
                        .get::<RoadOf>(ent)
                        .map(|r| r.profile.trim().to_owned())
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| effective_road_asset.clone())
                .ok_or_else(|| RoadCorridorError::RoadAssetMissing {
                    path: "<unset>".to_owned(),
                    reason: format!(
                        "road entity {} has no RoadOf profile and no road_asset was supplied",
                        ent.to_bits()
                    ),
                })?;
            let _ = load_cached(&mut road_cache, &asset_path)?;
            selected.insert(ent.to_bits(), (ent, asset_path, true));
        }
    } else {
        let asset_path =
            effective_road_asset
                .clone()
                .ok_or_else(|| RoadCorridorError::NoMatchingRoadSplines {
                    selector: "no road_asset, road_entity, or profile.source_road supplied".into(),
                })?;
        // Always load and validate the requested road asset first so a missing asset is reported
        // directly rather than masked as "no splines".
        let _ = load_cached(&mut road_cache, &asset_path)?;
        for er in world.iter_entities() {
            if er.get::<Spline>().is_none() {
                continue;
            }
            let Some(road_of) = er.get::<RoadOf>() else {
                continue;
            };
            if road_of.profile.trim() != asset_path {
                continue;
            }
            if let Some(want_name) = &effective_road_name {
                let matches_name = er
                    .get::<Name>()
                    .is_some_and(|n| n.as_str().trim() == want_name.as_str());
                if !matches_name {
                    continue;
                }
            }
            let ent = er.id();
            selected.insert(ent.to_bits(), (ent, asset_path.clone(), true));
        }
        if selected.is_empty() {
            let selector = match &effective_road_name {
                Some(n) => format!("road_asset=`{asset_path}` and road_name=`{n}`"),
                None => format!("road_asset=`{asset_path}`"),
            };
            return Err(RoadCorridorError::NoMatchingRoadSplines { selector });
        }
    }

    // Optionally include other `RoadOf` roads in the scene that meet any selected road so
    // junctions blend automatically without steps.
    if request.include_connected_roads {
        struct CandidateRoad {
            bits: u64,
            entity: Entity,
            path: String,
            poly: Vec<[f64; 2]>,
            reach: f64,
        }
        let mut all_roads: Vec<CandidateRoad> = Vec::new();
        for er in world.iter_entities() {
            let Some(sp) = er.get::<Spline>() else {
                continue;
            };
            let Some(road_of) = er.get::<RoadOf>() else {
                continue;
            };
            let path = road_of.profile.trim().to_owned();
            if path.is_empty() {
                continue;
            }
            let tf = entity_transform(world, er.id());
            let poly = sample_xz_polyline(sp, tf.as_ref());
            if poly.len() < 2 {
                continue;
            }
            let reach = load_cached(&mut road_cache, &path)
                .map(|(rp, _)| {
                    f64::from(
                        rp.width_m * 0.5 + rp.shoulders_m.0.max(rp.shoulders_m.1) + rp.junction.margin_m,
                    )
                })
                .unwrap_or(5.0);
            all_roads.push(CandidateRoad {
                bits: er.id().to_bits(),
                entity: er.id(),
                path,
                poly,
                reach,
            });
        }
        all_roads.sort_by_key(|r| r.bits);

        let mut selected_set: BTreeSet<u64> = selected.keys().copied().collect();
        let mut polys_by_bits: BTreeMap<u64, (Vec<[f64; 2]>, f64)> = BTreeMap::new();
        let initial_selected: Vec<(u64, Entity, String)> = selected
            .values()
            .map(|(e, p, _)| (e.to_bits(), *e, p.clone()))
            .collect();
        for (bits, ent, path) in initial_selected {
            if let Some(sp) = world.get::<Spline>(ent) {
                let tf = entity_transform(world, ent);
                let poly = sample_xz_polyline(sp, tf.as_ref());
                let reach = road_cache.get(path.as_str()).map_or(5.0, |(rp, _)| {
                    f64::from(
                        rp.width_m * 0.5 + rp.shoulders_m.0.max(rp.shoulders_m.1) + rp.junction.margin_m,
                    )
                });
                polys_by_bits.insert(bits, (poly, reach));
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for cand in &all_roads {
                if selected_set.contains(&cand.bits) {
                    continue;
                }
                let touches = polys_by_bits.values().any(|(sel_poly, sel_reach)| {
                    polylines_meet_xz(sel_poly, &cand.poly, sel_reach + cand.reach + 0.5)
                });
                if touches {
                    let _ = load_cached(&mut road_cache, &cand.path)?;
                    selected.insert(cand.bits, (cand.entity, cand.path.clone(), false));
                    selected_set.insert(cand.bits);
                    polys_by_bits.insert(cand.bits, (cand.poly.clone(), cand.reach));
                    changed = true;
                }
            }
        }
    }

    // Build branches and deterministic revision hash.
    let mut hasher = blake3::Hasher::new();
    let base_ron = request.profile.to_ron()?;
    hasher.update(base_ron.as_bytes());
    hasher.update(&(selected.len() as u64).to_le_bytes());

    let mut branches = Vec::with_capacity(selected.len());
    for (bits, (ent, asset_path, apply_range)) in selected {
        let spline = world
            .get::<Spline>(ent)
            .cloned()
            .ok_or(RoadCorridorError::RoadEntityNotFound { entity_bits: bits })?;
        let transform = entity_transform(world, ent);
        let (road_prof, raw_road_text) = load_cached(&mut road_cache, &asset_path)?;
        let metrics = road_metrics_from_profile(&road_prof);

        let mut base_for_branch = request.profile.clone();
        if apply_range {
            if let Some(range) = effective_station_range {
                let mut road_src = base_for_branch.source_road.unwrap_or_else(|| CorridorRoadSource {
                    road_asset: asset_path.clone(),
                    ..CorridorRoadSource::default()
                });
                road_src.road_asset = asset_path.clone();
                road_src.station_range_m = Some(range);
                base_for_branch.source_road = Some(road_src);
            }
        } else if let Some(ref mut road_src) = base_for_branch.source_road {
            road_src.station_range_m = None;
        }
        let derived_profile = base_for_branch.with_road_metrics(&metrics)?;

        // Update deterministic revision hash for this branch.
        hasher.update(&bits.to_le_bytes());
        hasher.update(&(asset_path.len() as u64).to_le_bytes());
        hasher.update(asset_path.as_bytes());
        hasher.update(&(raw_road_text.len() as u64).to_le_bytes());
        hasher.update(raw_road_text.as_bytes());
        hasher.update(&[u8::from(spline.closed)]);
        hasher.update(&(spline.points.len() as u64).to_le_bytes());
        for pt in &spline.points {
            for v in [pt.position, pt.tangent_in, pt.tangent_out] {
                hasher.update(&v.x.to_bits().to_le_bytes());
                hasher.update(&v.y.to_bits().to_le_bytes());
                hasher.update(&v.z.to_bits().to_le_bytes());
            }
            hasher.update(pt.mode.name().as_bytes());
            hasher.update(&pt.roll_deg.to_bits().to_le_bytes());
            hasher.update(&pt.scale.x.to_bits().to_le_bytes());
            hasher.update(&pt.scale.y.to_bits().to_le_bytes());
        }
        match transform {
            None => {
                hasher.update(&[0u8]);
            }
            Some(tf) => {
                hasher.update(&[1u8]);
                for col in tf.matrix3.to_cols_array() {
                    hasher.update(&col.to_bits().to_le_bytes());
                }
                for c in tf.translation.to_array() {
                    hasher.update(&c.to_bits().to_le_bytes());
                }
            }
        }
        match derived_profile
            .source_road
            .as_ref()
            .and_then(|s| s.station_range_m)
        {
            None => {
                hasher.update(&[0u8]);
            }
            Some([s0, s1]) => {
                hasher.update(&[1u8]);
                hasher.update(&s0.to_bits().to_le_bytes());
                hasher.update(&s1.to_bits().to_le_bytes());
            }
        }

        branches.push(ResolvedRoadBranch {
            entity: ent,
            road_asset: asset_path,
            spline,
            transform,
            profile: derived_profile,
            junction_margin_m: metrics.junction_margin_m,
        });
    }

    Ok(ResolvedRoadCorridor {
        branches,
        road_revision_hash: hasher.finalize().to_hex().to_string(),
    })
}

/// Evaluates a road-linked corridor on `terrain_entity` without modifying the terrain.
///
/// # Errors
///
/// Returns [`RoadCorridorError`] if resolution or evaluation fails.
pub fn preview_road_corridor_in_world(
    world: &World,
    terrain_entity: Entity,
    project_root: Option<&Path>,
    request: &RoadCorridorRequest,
) -> Result<RoadCorridorPreviewOutcome, RoadCorridorError> {
    let resolved = resolve_road_corridor(world, project_root, request)?;
    let branch_refs: Vec<CorridorBranch<'_>> = resolved
        .branches
        .iter()
        .map(|b| CorridorBranch {
            spline: &b.spline,
            transform: b.transform.as_ref(),
            profile: &b.profile,
            junction_margin_m: b.junction_margin_m,
        })
        .collect();
    let evaluation = preview_corridor_network_in_world(world, terrain_entity, &branch_refs)?;
    Ok(RoadCorridorPreviewOutcome { resolved, evaluation })
}

/// Evaluates and applies a road-linked corridor onto `terrain_entity` as one non-destructive,
/// undoable `Add` edit layer.
///
/// # Errors
///
/// Returns [`RoadCorridorError`] if resolution, evaluation, or edit-layer apply fails.
pub fn apply_road_corridor_to_world(
    world: &mut World,
    terrain_entity: Entity,
    project_root: Option<&Path>,
    request: &RoadCorridorRequest,
    options: &CorridorApplyOptions,
) -> Result<RoadCorridorApplyOutcome, RoadCorridorError> {
    let resolved = resolve_road_corridor(world, project_root, request)?;
    let branch_refs: Vec<CorridorBranch<'_>> = resolved
        .branches
        .iter()
        .map(|b| CorridorBranch {
            spline: &b.spline,
            transform: b.transform.as_ref(),
            profile: &b.profile,
            junction_margin_m: b.junction_margin_m,
        })
        .collect();
    let apply = apply_corridor_network_to_world(world, terrain_entity, &branch_refs, options)?;
    Ok(RoadCorridorApplyOutcome { resolved, apply })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_terrain::{
        CdlodConfig, Terrain, TerrainLayers, TerrainMap, VerticalProfile, VerticalProfileMode,
        straight_spline,
    };

    fn world_with_flat_terrain(height: f32) -> (World, Entity) {
        let mut world = World::new();
        let n = 129u32;
        let map =
            TerrainMap::from_heights(n, n, vec![height; (n * n) as usize], 64.0, 100.0, -50.0).expect("map");
        let hf = map.to_heightfield();
        let terrain = Terrain::new(
            &hf,
            64.0,
            100.0,
            -50.0,
            CdlodConfig::default(),
            4,
            TerrainLayers::default(),
        )
        .expect("terrain");
        let ent = world.spawn(terrain).id();
        (world, ent)
    }

    fn write_road(root: &Path, rel: &str, width_m: f32, shoulders: (f32, f32), cross_slope: f32) {
        let full = root.join(rel);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
        let text = format!(
            "RoadProfile(\n\
             \tformat_version: 1,\n\
             \twidth_m: {width_m},\n\
             \tshoulders_m: ({}, {}),\n\
             \tcross_slope_pct: {cross_slope},\n\
             \tjunction: (margin_m: 1.0, material: None),\n\
             )\n",
            shoulders.0, shoulders.1
        );
        std::fs::write(&full, text).expect("write road");
    }

    #[test]
    fn road_asset_drives_corridor_and_road_edits_rederive_deterministically() {
        let dir = regia_test_utils::unique_temp_dir("road-corridor-edit");
        write_road(&dir, "roads/main.road.ron", 6.0, (1.0, 1.0), 0.0);

        let (mut world, terrain_ent) = world_with_flat_terrain(10.0);
        let road_ent = world
            .spawn((
                Name::new("MainRoad"),
                straight_spline([-16.0, 0.0], [16.0, 0.0], 7.0),
                RoadOf::new("roads/main.road.ron"),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ))
            .id();

        let profile = CorridorProfile {
            bed_half_width_left_m: 1.0, // overridden by .road.ron (6/2 + 1 = 4.0)
            bed_half_width_right_m: 1.0,
            cross_fall_pct: 5.0, // overridden to 0.0
            cut_slope_hv: 1.5,
            fill_slope_hv: 2.0,
            vertical: VerticalProfile {
                mode: VerticalProfileMode::SplineY,
                vertical_curve_k_m: 0.0,
                ..VerticalProfile::default()
            },
            source_road: Some(CorridorRoadSource {
                road_asset: "roads/main.road.ron".to_owned(),
                ..CorridorRoadSource::default()
            }),
            ..CorridorProfile::default()
        };
        let req = RoadCorridorRequest {
            profile,
            ..RoadCorridorRequest::default()
        };

        let first = preview_road_corridor_in_world(&world, terrain_ent, Some(&dir), &req).expect("first");
        let again = preview_road_corridor_in_world(&world, terrain_ent, Some(&dir), &req).expect("again");
        assert_eq!(
            first.evaluation.preview.determinism_hash, again.evaluation.preview.determinism_hash,
            "same inputs produce identical determinism hash"
        );
        assert_eq!(
            first.resolved.road_revision_hash,
            again.resolved.road_revision_hash
        );
        assert!((first.resolved.branches[0].profile.bed_half_width_left_m - 4.0).abs() < 1.0e-9);
        assert!((first.resolved.branches[0].profile.cross_fall_pct - 0.0).abs() < 1.0e-9);

        // Edit 1: move the road spline sideways by +6 m in Z -> corridor footprint moves and hash changes.
        *world.get_mut::<Spline>(road_ent).expect("spline") = straight_spline([-16.0, 6.0], [16.0, 6.0], 7.0);
        let moved = preview_road_corridor_in_world(&world, terrain_ent, Some(&dir), &req).expect("moved");
        assert_ne!(
            first.evaluation.preview.determinism_hash,
            moved.evaluation.preview.determinism_hash
        );
        assert_ne!(
            first.resolved.road_revision_hash,
            moved.resolved.road_revision_hash
        );
        let moved_z = moved.evaluation.preview.stations[0].xz[1];
        assert!((moved_z - 6.0).abs() < 1.0e-6, "corridor centerline moved to z=6");

        // Edit 2: widen the .road.ron asset from 6 m to 10 m -> bed half-width grows to 6 m and volume grows.
        write_road(&dir, "roads/main.road.ron", 10.0, (1.0, 1.0), 0.0);
        let widened = preview_road_corridor_in_world(&world, terrain_ent, Some(&dir), &req).expect("widened");
        assert!((widened.resolved.branches[0].profile.bed_half_width_left_m - 6.0).abs() < 1.0e-9);
        assert!(
            widened.evaluation.preview.volumes.cell_cut_m3 > moved.evaluation.preview.volumes.cell_cut_m3,
            "widening .road.ron must increase cut volume"
        );
        assert_ne!(
            moved.evaluation.preview.determinism_hash,
            widened.evaluation.preview.determinism_hash
        );
    }

    #[test]
    fn missing_road_asset_reports_error_and_never_panics() {
        let dir = regia_test_utils::unique_temp_dir("road-corridor-missing");
        let (world, terrain_ent) = world_with_flat_terrain(10.0);
        let req = RoadCorridorRequest {
            road_asset: Some("roads/does_not_exist.road.ron".to_owned()),
            ..RoadCorridorRequest::default()
        };
        let err = preview_road_corridor_in_world(&world, terrain_ent, Some(&dir), &req)
            .expect_err("missing road asset must return an error");
        assert_eq!(err.code(), "corridor_road_not_found");
        assert!(matches!(err, RoadCorridorError::RoadAssetMissing { .. }));

        // Path traversal is refused as invalid path, never panics.
        let escape_req = RoadCorridorRequest {
            road_asset: Some("../escape.road.ron".to_owned()),
            ..RoadCorridorRequest::default()
        };
        let esc_err = preview_road_corridor_in_world(&world, terrain_ent, Some(&dir), &escape_req)
            .expect_err("path traversal must fail");
        assert_eq!(esc_err.code(), "corridor_road_invalid_path");
    }

    #[test]
    fn two_linked_roads_at_junction_blend_smoothly_and_apply_to_terrain() {
        let dir = regia_test_utils::unique_temp_dir("road-corridor-junction");
        write_road(&dir, "roads/highway.road.ron", 7.0, (0.5, 0.5), 2.0);
        write_road(&dir, "roads/side.road.ron", 5.0, (0.5, 0.5), 2.0);

        let (mut world, terrain_ent) = world_with_flat_terrain(10.0);
        let e_main = world
            .spawn((
                Name::new("Highway"),
                straight_spline([-24.0, 0.0], [24.0, 0.0], 6.5),
                RoadOf::new("roads/highway.road.ron"),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ))
            .id();
        let _e_side = world
            .spawn((
                Name::new("SideRoad"),
                straight_spline([0.0, 2.0], [0.0, 24.0], 7.8),
                RoadOf::new("roads/side.road.ron"),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ))
            .id();

        let profile = CorridorProfile {
            cut_slope_hv: 1.5,
            fill_slope_hv: 2.0,
            vertical: VerticalProfile {
                mode: VerticalProfileMode::SplineY,
                max_grade_pct: 10.0,
                vertical_curve_k_m: 0.0,
                ..VerticalProfile::default()
            },
            ..CorridorProfile::default()
        };
        // Selecting only e_main with include_connected_roads: true automatically pulls in SideRoad.
        let req = RoadCorridorRequest {
            profile,
            road_entities: vec![e_main],
            include_connected_roads: true,
            ..RoadCorridorRequest::default()
        };
        let outcome = apply_road_corridor_to_world(
            &mut world,
            terrain_ent,
            Some(&dir),
            &req,
            &CorridorApplyOptions {
                layer_name: "road_junction".into(),
                bank_material_layer: None,
            },
        )
        .expect("apply junction");
        assert_eq!(outcome.resolved.branches.len(), 2);
        assert_eq!(outcome.apply.evaluation.preview.junctions.len(), 1);
        let j = &outcome.apply.evaluation.preview.junctions[0];
        assert!(
            j.max_bed_step_m <= 0.02,
            "junction bed step {} exceeded 0.02 m tolerance",
            j.max_bed_step_m
        );
        assert!(
            j.max_excess_step_m <= 0.05,
            "junction excess step {} exceeded 0.05 m tolerance",
            j.max_excess_step_m
        );

        // Verify post-quantization terrain heights inside the junction core directly on Terrain::map.
        let terrain = world.get::<Terrain>(terrain_ent).expect("terrain");
        let map = &terrain.map;
        let dx = f64::from(map.world_width()) / f64::from(map.width() - 1);
        let half = 0.5 * f64::from(map.world_width());
        let mut raw_core_step = 0.0_f64;
        for row in 1..(map.height() - 1) {
            let z = -half + f64::from(row) * dx;
            for col in 1..(map.width() - 1) {
                let x = -half + f64::from(col) * dx;
                if x * x + z * z <= 2.5 * 2.5 {
                    let h0 = f64::from(map.height_at_sample(i64::from(col), i64::from(row)));
                    let hx = f64::from(map.height_at_sample(i64::from(col + 1), i64::from(row)));
                    let hz = f64::from(map.height_at_sample(i64::from(col), i64::from(row + 1)));
                    raw_core_step = raw_core_step.max((h0 - hx).abs()).max((h0 - hz).abs());
                }
            }
        }
        assert!(
            raw_core_step <= 0.02,
            "post-quantization terrain height step inside junction core was {raw_core_step} m"
        );
    }
}
