// SPDX-License-Identifier: MPL-2.0
//! A fixed forest large enough to reach the horizon, and the counters a quality sweep reads
//! (ADR-16494).
//!
//! Placement reuses [`super::stress::synthetic_forest`]: one candidate per cell, three stand-in
//! species, plus a fourth class that shares the broadleaf mesh at another scale. The camera paths
//! are functions of the heightfield. A quality tier only changes fade distances, the LOD size
//! scale and whether every emitted mesh is forced to LOD 0.
//!
//! Triangle counts are this field's own. `color_triangles` is the triangles of the color draws
//! `collect` emits. `visible_triangles` is that count for instances whose bounding sphere meets
//! the CPU frustum. Neither number is a GPU Hi-Z result.

use std::sync::{Arc, OnceLock};

use regia_render::{LabMaterial, LabVertex};

use super::super::ScatterError;
use super::super::field::{ScatterCpuPhases, ScatterField, ScatterFrameStats, ScatterMeshLod, ScatterView};
use super::super::impostor::ImpostorSettings;
use super::super::set::{ScatterClass, ScatterMeshRef, ScatterSet};
use super::query::ScatterQuery;
use super::stress::{ForestSpec, SyntheticForest, synthetic_forest};
use crate::sampler::TerrainMap;

/// Placement seed of the horizon forest. Not the flythrough seed.
pub const HORIZON_SEED: u64 = 0xF0E5_7B0C_1903_4A11;
/// Terrain side, metres.
pub const HORIZON_WORLD_M: f32 = 3072.0;
/// Broadleaf cell, metres. The other classes scale from it.
pub const HORIZON_SPACING_M: f32 = 40.0;
/// Heightfield samples per side.
pub const HORIZON_SAMPLES: u32 = 129;
/// Hill amplitude, metres.
pub const HORIZON_HILL_M: f32 = 120.0;
/// Lowest tree count the horizon scene is built to land in.
pub const HORIZON_TREE_MIN: u32 = 16_000;
/// Highest tree count the horizon scene is built to land in.
pub const HORIZON_TREE_MAX: u32 = 22_000;
/// Bytes above which a full-mesh reference is reported as not resident.
pub const NO_LOD_BYTE_CEILING: u64 = 8 << 30;
/// GPU cache namespace of the horizon field.
pub const HORIZON_FIELD_KEY: u64 = 0x0F0E_5B0C;
/// Bytes counted per resident instance in the full-mesh estimate (matrix, bounds, ids).
const INSTANCE_RECORD_BYTES: u64 = 64;
/// Material-key namespace of the scatter LOD debug colors. Disjoint from scatter mesh keys.
const DEBUG_MATERIAL_KEY: u64 = 0x5CA7_10D0_0000_0001;

/// Unlit magenta of an instance inside a LOD cross-fade or an impostor dither band.
pub const SCATTER_DEBUG_FADING: [f32; 3] = [0.90, 0.15, 0.75];
/// Unlit cyan of a full impostor (past the mesh fade).
pub const SCATTER_DEBUG_IMPOSTOR: [f32; 3] = [0.10, 0.85, 0.95];

/// Which debug color an emitted scatter draw takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScatterDebugKind {
    /// Mesh LOD 0, 1, 2, or 3 and coarser (the index is already clamped).
    Lod(u8),
    /// The draw is cross-fading or dithering against an impostor.
    Fading,
    /// The draw stands in for a full impostor.
    Impostor,
}

/// A quality step of the horizon bench.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HorizonTier {
    /// Short fades and a small LOD scale.
    Low,
    /// Mid fades.
    Medium,
    /// The default fades and LOD scale.
    High,
    /// Long fades and a large LOD scale.
    Ultra,
    /// Every emitted mesh forced to LOD 0, impostors off.
    NoLod,
}

impl HorizonTier {
    /// Every tier, in report order.
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::Ultra, Self::NoLod];

    /// Stable name (`low`, `medium`, `high`, `ultra`, `no_lod`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Ultra => "ultra",
            Self::NoLod => "no_lod",
        }
    }

    /// [`ScatterField::set_lod_scale`] for this tier.
    #[must_use]
    pub fn lod_scale(self) -> f32 {
        match self {
            Self::Low => 0.25,
            Self::Medium => 0.55,
            Self::High => 1.0,
            Self::Ultra => 2.0,
            Self::NoLod => 4.0,
        }
    }

    /// Canopy fade start and end, metres.
    #[must_use]
    pub fn canopy_fade(self) -> [f32; 2] {
        match self {
            Self::Low => [80.0, 120.0],
            Self::Medium => [200.0, 280.0],
            Self::High => [400.0, 520.0],
            Self::Ultra => [800.0, 1100.0],
            Self::NoLod => [8000.0, 9000.0],
        }
    }

    /// Understory fade start and end, metres. `NoLod` uses the canopy band.
    #[must_use]
    pub fn understory_fade(self) -> [f32; 2] {
        match self {
            Self::Low => [40.0, 70.0],
            Self::Medium => [80.0, 120.0],
            Self::High => [150.0, 220.0],
            Self::Ultra => [300.0, 450.0],
            Self::NoLod => self.canopy_fade(),
        }
    }

    /// `Some(0)` forces every mesh to its finest LOD.
    #[must_use]
    pub fn force_lod(self) -> Option<u8> {
        match self {
            Self::NoLod => Some(0),
            _ => None,
        }
    }

    /// Whether the tier draws an impostor far field.
    #[must_use]
    pub fn impostors(self) -> bool {
        !matches!(self, Self::NoLod)
    }

    /// Impostor far end, metres: the canopy fade end plus a short band, not the 2 km default.
    #[must_use]
    pub fn impostor_far_m(self) -> f32 {
        self.canopy_fade()[1] + 200.0
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tier| tier.name() == name)
    }
}

/// One scripted camera path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HorizonPathKind {
    /// A short pan from the high ground in the +X +Z quadrant.
    Overview,
    /// A walk at eye height on the forest floor.
    Floor,
    /// The floor polyline, flown above the crowns.
    Flight,
}

impl HorizonPathKind {
    /// Every path, in report order.
    pub const ALL: [Self; 3] = [Self::Overview, Self::Floor, Self::Flight];

    /// Stable name (`overview`, `floor`, `flight`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Floor => "floor",
            Self::Flight => "flight",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// One pose on a horizon path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HorizonEye {
    /// Camera position, metres.
    pub eye: [f32; 3],
    /// Look target, metres.
    pub target: [f32; 3],
}

/// What one settled pose emitted, plus optional CPU times.
///
/// The times stay 0 unless the caller asked to measure. A measured collect includes the calling
/// thread's wait for the parallel collect pool.
#[derive(Clone, Copy, Debug)]
pub struct PoseSample {
    /// The field's frame counters.
    pub stats: ScatterFrameStats,
    /// Milliseconds inside streaming settle. 0 when measurement is off.
    pub cpu_scatter_ms: f32,
    /// Milliseconds inside collect. 0 when measurement is off.
    pub cpu_cull_ms: f32,
}

/// The horizon [`ForestSpec`]. Fades are the High tier; [`apply_tier_fades`] replaces them.
#[must_use]
pub fn horizon_spec() -> ForestSpec {
    ForestSpec {
        seed: HORIZON_SEED,
        world_width_m: HORIZON_WORLD_M,
        samples: HORIZON_SAMPLES,
        hill_m: HORIZON_HILL_M,
        spacing_m: HORIZON_SPACING_M,
        canopy_fade_m: HorizonTier::High.canopy_fade(),
        understory_fade_m: HorizonTier::High.understory_fade(),
        gaps: None,
        gap_map_side: 129,
    }
}

/// A small forest with the same seed and species, for tests that settle a field.
#[must_use]
pub fn small_spec() -> ForestSpec {
    ForestSpec {
        world_width_m: 256.0,
        samples: 33,
        hill_m: 20.0,
        spacing_m: 12.0,
        ..horizon_spec()
    }
}

/// Builds `spec` and adds `canopy_birch`, which reuses the broadleaf stand-in.
///
/// # Errors
///
/// [`ScatterError`] when the heightfield cannot be built.
pub fn forest_from_spec(spec: &ForestSpec) -> Result<SyntheticForest, ScatterError> {
    let mut forest = synthetic_forest(spec)?;
    let spacing = spec.spacing_m.max(1.0);
    let fade = spec.canopy_fade_m;
    forest.set.classes.push(ScatterClass {
        name: "canopy_birch".into(),
        meshes: vec![ScatterMeshRef {
            mesh: "standin/broadleaf.glb".into(),
            weight: 1.0,
            min_scale: 0.7,
            max_scale: 1.05,
            scale_bias: 1.0,
        }],
        cell_size: (spacing * 2.0).max(1.0),
        density: 0.8,
        slope_max: 0.7,
        yaw_jitter: std::f32::consts::TAU,
        align_to_normal: 0.0,
        tilt_max: 0.05,
        tilt_jitter: 0.02,
        sink: 0.01,
        tint_jitter: 0.12,
        contact_ao: 0.0,
        fade_start: fade[0],
        fade_end: fade[1].max(fade[0] + 1.0),
        cast_shadows: true,
        shadow_max_lod: 2,
        ..ScatterClass::default()
    });
    Ok(forest)
}

/// The horizon forest (about nineteen thousand trees on a few kilometres of terrain).
///
/// # Errors
///
/// [`ScatterError`] when the heightfield cannot be built.
pub fn horizon_forest() -> Result<SyntheticForest, ScatterError> {
    forest_from_spec(&horizon_spec())
}

/// [`small_spec`] built the same way as the horizon forest.
///
/// # Errors
///
/// [`ScatterError`] when the heightfield cannot be built.
pub fn small_forest() -> Result<SyntheticForest, ScatterError> {
    forest_from_spec(&small_spec())
}

/// Instances whose cells meet the whole map. Placement only; nothing is streamed.
///
/// # Errors
///
/// [`ScatterError`] when a mesh the set names is missing.
pub fn count_trees(forest: &SyntheticForest) -> Result<u32, ScatterError> {
    let query = ScatterQuery::new(&forest.set, forest.source.clone(), &forest.library)?;
    let half = forest.source.map.world_width() * 0.5;
    let mut count = 0u32;
    query.visit_rect([-half, -half], [half, half], 0.0, None, |_| {
        count = count.saturating_add(1);
    });
    Ok(count)
}

/// A copy of `set` whose class fades are `tier`'s. Canopy names take the canopy band.
#[must_use]
pub fn apply_tier_fades(set: &ScatterSet, tier: HorizonTier) -> ScatterSet {
    let mut out = set.clone();
    let canopy = tier.canopy_fade();
    let under = tier.understory_fade();
    for class in &mut out.classes {
        let fade = if class.name.starts_with("understory") {
            under
        } else {
            canopy
        };
        class.fade_start = fade[0];
        class.fade_end = fade[1].max(fade[0] + 1.0);
    }
    out
}

/// Opens a field for `tier`: fades applied, cross-fade off, streaming on the calling thread.
///
/// # Errors
///
/// [`ScatterError`] when a mesh the set names is missing.
pub fn open_field(forest: &SyntheticForest, tier: HorizonTier) -> Result<ScatterField, ScatterError> {
    let set = apply_tier_fades(&forest.set, tier);
    let mut field = ScatterField::new(&set, forest.source.clone(), &forest.library, HORIZON_FIELD_KEY)?;
    field.set_lod_scale(tier.lod_scale());
    field.set_lod_crossfade(false);
    field.set_background_streaming(false);
    field.apply_default_frame_budget();
    field.set_force_lod(tier.force_lod());
    if tier.impostors() {
        let settings = ImpostorSettings {
            far_end_m: tier.impostor_far_m(),
            ..ImpostorSettings::default()
        };
        field.set_impostors(Some(settings));
    }
    Ok(field)
}

/// The view of one pose. `far` is the clip plane, metres.
#[must_use]
pub fn view_of(pose: HorizonEye, far: f32) -> ScatterView {
    ScatterView::look_at(
        pose.eye,
        pose.target,
        50f32.to_radians(),
        16.0 / 9.0,
        0.3,
        far.max(1.0),
    )
}

/// One frame after [`sample_frame_phases`] has warmed the first pose.
#[derive(Clone, Copy, Debug)]
pub struct HorizonFrameCpu {
    /// Phases of that update and that collect.
    pub phases: ScatterCpuPhases,
    /// Tiles still waiting after that update.
    pub pending_tiles: u32,
}

/// `fraction` of the way through `samples` after sorting a copy.
///
/// Index is `ceil(fraction * len) - 1`, clamped. An empty slice is 0. `0.5` is the p50 and
/// `0.95` is the p95 under that rule.
#[must_use]
pub fn percentile_u64(samples: &[u64], fraction: f64) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let fraction = fraction.clamp(0.0, 1.0);
    let index = ((fraction * sorted.len() as f64).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[index]
}

/// The phase that took the most nanoseconds on `phases`.
///
/// `tile_stream_in` is a place phase that placed tiles. `full_recollect` rebuilt every replayed
/// tile (nothing was reused). `dirty_tiles` rebuilt some tiles and replayed others. `order_sort`,
/// `resit`, `replay`, `scan` and `evict` name those phases. `idle` is an all-zero sample.
#[must_use]
pub fn phase_spike_kind(phases: ScatterCpuPhases) -> &'static str {
    let parts = [
        ("scan", phases.scan_ns),
        ("place", phases.place_ns),
        ("evict", phases.evict_ns),
        ("sort", phases.sort_ns),
        ("resit", phases.resit_ns),
        ("collect_build", phases.collect_build_ns),
        ("collect_replay", phases.collect_replay_ns),
    ];
    let Some((name, ns)) = parts.iter().max_by_key(|(_, ns)| *ns) else {
        return "idle";
    };
    if *ns == 0 {
        return "idle";
    }
    match *name {
        "place" if phases.tiles_placed > 0 => "tile_stream_in",
        "collect_build" if phases.tiles_reused == 0 => "full_recollect",
        "collect_build" => "dirty_tiles",
        "sort" => "order_sort",
        "resit" => "resit",
        "collect_replay" => "replay",
        "evict" => "evict",
        "scan" => "scan",
        _ => "idle",
    }
}

/// Updates `eye` until two updates in a row place nothing and leave no pending tiles, then
/// forgets LOD history.
///
/// A finite tile budget ([`crate::SCATTER_FRAME_TILE_BUDGET`]) takes several updates. The loop stops
/// after one million updates if the field never settles.
pub fn warm_streaming(field: &mut ScatterField, eye: [f32; 3]) {
    let mut idle = 0u32;
    for _ in 0..1_000_000 {
        let stats = field.update(eye);
        if stats.pending_tiles == 0 && stats.placed_tiles == 0 {
            idle += 1;
            if idle >= 2 {
                break;
            }
        } else {
            idle = 0;
        }
    }
    field.restart_lod();
}

/// One update and one collect per pose, after [`warm_streaming`] at the first pose.
///
/// A collect at that pose fills the record buffers, then LOD history is cleared again so
/// the timed frames select each LOD from scratch and reuse those buffers. The first measured
/// collect rebuilds the records. Later poses keep that history. An empty path returns
/// nothing. `far` is the collect clip plane, metres.
#[must_use]
pub fn sample_frame_phases(field: &mut ScatterField, poses: &[HorizonEye], far: f32) -> Vec<HorizonFrameCpu> {
    let Some(first) = poses.first() else {
        return Vec::new();
    };
    warm_streaming(field, first.eye);
    {
        let mut draws = Vec::new();
        let _stats = field.collect(&view_of(*first, far), &mut draws);
    }
    field.restart_lod();
    let mut out = Vec::with_capacity(poses.len());
    for pose in poses {
        let stream = field.update(pose.eye);
        // The draw list borrows the field, so it dies before the next update.
        let mut draws = Vec::new();
        let _stats = field.collect(&view_of(*pose, far), &mut draws);
        out.push(HorizonFrameCpu {
            phases: field.cpu_phases(),
            pending_tiles: stream.pending_tiles,
        });
    }
    out
}

/// Settles `pose`, drops LOD history, and collects one frame.
///
/// `measure` records CPU milliseconds. Tests pass `false`.
#[must_use]
pub fn sample_pose(field: &mut ScatterField, pose: HorizonEye, far: f32, measure: bool) -> PoseSample {
    let _span = tracing::info_span!(target: "regia_terrain", "forest_horizon_sample").entered();
    let scatter_at = measure.then(std::time::Instant::now);
    field.settle_streaming(pose.eye);
    field.restart_lod();
    let cpu_scatter_ms = scatter_at
        .map(|t| t.elapsed().as_secs_f32() * 1000.0)
        .unwrap_or(0.0);
    let cull_at = measure.then(std::time::Instant::now);
    let view = view_of(pose, far);
    let mut draws = Vec::new();
    let stats = field.collect(&view, &mut draws);
    let cpu_cull_ms = cull_at.map(|t| t.elapsed().as_secs_f32() * 1000.0).unwrap_or(0.0);
    PoseSample {
        stats,
        cpu_scatter_ms,
        cpu_cull_ms,
    }
}

/// Poses of `kind` on `map`. The same map returns the same poses.
#[must_use]
pub fn path_samples(map: &TerrainMap, kind: HorizonPathKind) -> Vec<HorizonEye> {
    match kind {
        HorizonPathKind::Overview => overview_path(map),
        HorizonPathKind::Floor => ground_path(map, 1.7, false),
        HorizonPathKind::Flight => ground_path(map, flight_altitude(map), true),
    }
}

/// The middle pose. An empty path returns the origin.
#[must_use]
pub fn representative_pose(eyes: &[HorizonEye]) -> HorizonEye {
    eyes.get(eyes.len() / 2).copied().unwrap_or(HorizonEye {
        eye: [0.0, 1.7, 0.0],
        target: [0.0, 1.7, -1.0],
    })
}

/// LOD 0 bytes of every library mesh (the asset and its parts) plus `instances` records.
#[must_use]
pub fn no_lod_bytes(forest: &SyntheticForest, instances: u32) -> u64 {
    let mut mesh = 0u64;
    for asset in forest.library.values() {
        if let Some(lod) = asset.lods.first() {
            mesh = mesh.saturating_add(lod_bytes(lod));
        }
        for part in &asset.parts {
            if let Some(lod) = part.lods.first() {
                mesh = mesh.saturating_add(lod_bytes(lod));
            }
        }
    }
    mesh.saturating_add(u64::from(instances).saturating_mul(INSTANCE_RECORD_BYTES))
}

/// Whether [`no_lod_bytes`] is within [`NO_LOD_BYTE_CEILING`].
#[must_use]
pub fn no_lod_fits(bytes: u64) -> bool {
    bytes <= NO_LOD_BYTE_CEILING
}

/// The debug color of one draw. An impostor stand-in wins, then any non-zero dither, then the LOD.
#[must_use]
pub fn scatter_debug_kind(debug_kind: u8, lod: u8, dither: f32) -> ScatterDebugKind {
    if debug_kind == 1 {
        ScatterDebugKind::Impostor
    } else if dither != 0.0 {
        ScatterDebugKind::Fading
    } else {
        ScatterDebugKind::Lod(lod.min(3))
    }
}

/// Shared unlit material for `kind`.
#[must_use]
pub fn scatter_debug_ref(kind: ScatterDebugKind) -> &'static LabMaterial {
    palette_slot(kind).as_ref()
}

/// [`scatter_debug_ref`] as an `Arc` for an extracted mesh.
#[must_use]
pub fn scatter_debug_arc(kind: ScatterDebugKind) -> Arc<LabMaterial> {
    Arc::clone(palette_slot(kind))
}

/// Cache key of [`scatter_debug_ref`]. It does not collide with a lit scatter material.
#[must_use]
pub fn scatter_debug_material_key(kind: ScatterDebugKind) -> u64 {
    let index = match kind {
        ScatterDebugKind::Lod(level) => u64::from(level.min(3)),
        ScatterDebugKind::Fading => 4,
        ScatterDebugKind::Impostor => 5,
    };
    DEBUG_MATERIAL_KEY | (index << 8)
}

/// Projects `points` (world position, linear RGBA) from `eye` toward `target` into an RGBA image.
#[must_use]
pub fn raster_positions(
    width: u32,
    height: u32,
    points: &[([f32; 3], [f32; 4])],
    eye: [f32; 3],
    target: [f32; 3],
) -> Vec<u8> {
    let width = width.max(1);
    let height = height.max(1);
    let mut rgba = vec![0u8; width as usize * height as usize * 4];
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.copy_from_slice(&[12, 18, 28, 255]);
    }
    let forward = normalize([target[0] - eye[0], target[1] - eye[1], target[2] - eye[2]]);
    let right = normalize(cross(forward, [0.0, 1.0, 0.0]));
    let up = cross(right, forward);
    let tan_half = (50f32.to_radians() * 0.5).tan().max(1e-4);
    let aspect = width as f32 / height as f32;
    for &(position, color) in points {
        let v = [position[0] - eye[0], position[1] - eye[1], position[2] - eye[2]];
        let z = dot(v, forward);
        if z < 0.2 {
            continue;
        }
        let ndc_x = dot(v, right) / (z * tan_half * aspect);
        let ndc_y = dot(v, up) / (z * tan_half);
        if !(-1.0..=1.0).contains(&ndc_x) || !(-1.0..=1.0).contains(&ndc_y) {
            continue;
        }
        let px = ((ndc_x * 0.5 + 0.5) * width as f32) as i32;
        let py = ((1.0 - (ndc_y * 0.5 + 0.5)) * height as f32) as i32;
        stamp(&mut rgba, width, height, px, py, color);
    }
    rgba
}

/// Encodes an RGBA8 image. The length must be `width * height * 4`.
///
/// # Errors
///
/// A length mismatch, or a PNG encode error.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if rgba.len() != expected || width == 0 || height == 0 {
        return Err("rgba length does not match the image".into());
    }
    let mut buf = Vec::new();
    let mut encoder = png::Encoder::new(std::io::Cursor::new(&mut buf), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|err| err.to_string())?;
    writer.write_image_data(rgba).map_err(|err| err.to_string())?;
    drop(writer);
    Ok(buf)
}

fn lod_bytes(lod: &ScatterMeshLod) -> u64 {
    (lod.vertices.len() * std::mem::size_of::<LabVertex>() + lod.indices.len() * std::mem::size_of::<u32>())
        as u64
}

fn flight_altitude(map: &TerrainMap) -> f32 {
    (map.world_width() * 0.02).clamp(12.0, 70.0)
}

fn clamp_xz(map: &TerrainMap, x: f32, z: f32) -> (f32, f32) {
    let half = (map.world_width() * 0.5 - 1.0).max(0.0);
    (x.clamp(-half, half), z.clamp(-half, half))
}

fn overview_path(map: &TerrainMap) -> Vec<HorizonEye> {
    let (hx, hz, height) = hilltop(map);
    let half = map.world_width() * 0.5;
    let scale = (half / 512.0).clamp(0.2, 1.0);
    let offsets = [[0.0, 0.0], [24.0, -16.0], [-20.0, 28.0], [12.0, 36.0]];
    let (tx, tz) = clamp_xz(map, hx - half * 0.35, hz - half * 0.35);
    let target = [tx, map.sample_bilinear(tx, tz) + 12.0, tz];
    offsets
        .into_iter()
        .map(|[dx, dz]| {
            let (x, z) = clamp_xz(map, hx + dx * scale, hz + dz * scale);
            HorizonEye {
                eye: [x, height + 18.0, z],
                target,
            }
        })
        .collect()
}

fn ground_path(map: &TerrainMap, extra_y: f32, look_level: bool) -> Vec<HorizonEye> {
    let half = map.world_width() * 0.5;
    let reach = half * 0.35;
    let corners = [
        [-reach, -reach * 0.2],
        [-reach * 0.3, reach * 0.4],
        [reach * 0.2, reach * 0.1],
        [reach, -reach * 0.3],
    ];
    let samples = polyline(&corners, 8);
    let mut eyes = Vec::with_capacity(samples.len());
    for (i, [x, z]) in samples.iter().enumerate() {
        let (x, z) = clamp_xz(map, *x, *z);
        let ground = map.sample_bilinear(x, z);
        let eye = [x, ground + extra_y, z];
        let next = samples[(i + 1).min(samples.len() - 1)];
        let (nx, nz) = clamp_xz(map, next[0], next[1]);
        let target_y = if look_level {
            eye[1]
        } else {
            map.sample_bilinear(nx, nz) + extra_y
        };
        let target = if i + 1 == samples.len() {
            [
                x + (x - samples[i.saturating_sub(1)][0]),
                target_y,
                z + (z - samples[i.saturating_sub(1)][1]),
            ]
        } else {
            [nx, target_y, nz]
        };
        eyes.push(HorizonEye { eye, target });
    }
    eyes
}

fn hilltop(map: &TerrainMap) -> (f32, f32, f32) {
    let half = map.world_width() * 0.5;
    let inset = 64.0_f32.min(half * 0.25).max(0.0);
    let end = half - inset;
    if end < inset {
        return (0.0, 0.0, map.sample_bilinear(0.0, 0.0));
    }
    let step = 64.0_f32.min((end - inset) / 4.0).max(1.0);
    let mut best = (inset, inset, map.sample_bilinear(inset, inset));
    let mut x = inset;
    while x <= end + 1e-3 {
        let mut z = inset;
        while z <= end + 1e-3 {
            let h = map.sample_bilinear(x, z);
            if h > best.2 {
                best = (x, z, h);
            }
            z += step;
        }
        x += step;
    }
    best
}

fn polyline(points: &[[f32; 2]], steps: usize) -> Vec<[f32; 2]> {
    if points.len() < 2 || steps <= 1 {
        return points.first().copied().into_iter().collect();
    }
    let mut lengths = Vec::with_capacity(points.len() - 1);
    let mut total = 0.0f32;
    for pair in points.windows(2) {
        let len = ((pair[1][0] - pair[0][0]).powi(2) + (pair[1][1] - pair[0][1]).powi(2)).sqrt();
        lengths.push(len);
        total += len;
    }
    let mut out = Vec::with_capacity(steps);
    for i in 0..steps {
        let mut left = if total <= 1e-6 {
            0.0
        } else {
            total * i as f32 / (steps - 1) as f32
        };
        let mut placed = points[points.len() - 1];
        for (seg, &len) in lengths.iter().enumerate() {
            if left <= len || seg + 1 == lengths.len() {
                let f = if len > 1e-6 {
                    (left / len).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let a = points[seg];
                let b = points[seg + 1];
                placed = [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f];
                break;
            }
            left -= len;
        }
        out.push(placed);
    }
    out
}

struct Palette {
    lod: [Arc<LabMaterial>; 4],
    fading: Arc<LabMaterial>,
    impostor: Arc<LabMaterial>,
}

fn palette() -> &'static Palette {
    static SHARED: OnceLock<Palette> = OnceLock::new();
    SHARED.get_or_init(|| {
        let unlit = |color: [f32; 3]| {
            Arc::new(LabMaterial {
                base_color: [color[0], color[1], color[2], 1.0],
                unlit: true,
                ..LabMaterial::default()
            })
        };
        Palette {
            lod: std::array::from_fn(|level| {
                Arc::new(regia_render::debug_shading::lod_color_material(level))
            }),
            fading: unlit(SCATTER_DEBUG_FADING),
            impostor: unlit(SCATTER_DEBUG_IMPOSTOR),
        }
    })
}

fn palette_slot(kind: ScatterDebugKind) -> &'static Arc<LabMaterial> {
    let shared = palette();
    match kind {
        ScatterDebugKind::Lod(level) => &shared.lod[usize::from(level.min(3))],
        ScatterDebugKind::Fading => &shared.fading,
        ScatterDebugKind::Impostor => &shared.impostor,
    }
}

fn stamp(rgba: &mut [u8], width: u32, height: u32, px: i32, py: i32, color: [f32; 4]) {
    let byte = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    let pixel = [byte(color[0]), byte(color[1]), byte(color[2]), byte(color[3])];
    for dy in -1..=1 {
        for dx in -1..=1 {
            let x = px + dx;
            let y = py + dy;
            if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
                continue;
            }
            let at = (y as usize * width as usize + x as usize) * 4;
            rgba[at..at + 4].copy_from_slice(&pixel);
        }
    }
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = dot(v, v).sqrt().max(1e-6);
    [v[0] / len, v[1] / len, v[2] / len]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SCATTER_FRAME_TILE_BUDGET;

    fn colors_of(rgba: &[u8]) -> usize {
        let mut seen = std::collections::BTreeSet::new();
        for pixel in rgba.as_chunks::<4>().0 {
            seen.insert([pixel[0], pixel[1], pixel[2], pixel[3]]);
        }
        seen.len()
    }

    #[test]
    fn horizon_census_is_about_nineteen_thousand_trees() {
        let forest = horizon_forest().expect("forest");
        let names: Vec<_> = forest.set.classes.iter().map(|c| c.name.as_str()).collect();
        for name in ["canopy_broadleaf", "canopy_conifer", "canopy_birch", "understory"] {
            assert!(names.contains(&name), "{names:?}");
        }
        let count = count_trees(&forest).expect("count");
        assert!(
            (HORIZON_TREE_MIN..=HORIZON_TREE_MAX).contains(&count),
            "tree count {count} outside {HORIZON_TREE_MIN}..={HORIZON_TREE_MAX}"
        );
    }

    #[test]
    fn horizon_paths_are_deterministic() {
        let forest = horizon_forest().expect("forest");
        let small = small_forest().expect("small");
        for map in [forest.source.map.as_ref(), small.source.map.as_ref()] {
            for kind in HorizonPathKind::ALL {
                let a = path_samples(map, kind);
                let b = path_samples(map, kind);
                assert_eq!(a, b);
                assert!(a.len() >= 3, "{}", kind.name());
                assert!(a.iter().all(|p| p.eye.iter().all(|v| v.is_finite())));
            }
        }
        assert!(path_samples(&forest.source.map, HorizonPathKind::Overview).len() >= 4);
    }

    #[test]
    fn horizon_tiers_change_lod_mix() {
        let forest = small_forest().expect("forest");
        let pose = representative_pose(&path_samples(&forest.source.map, HorizonPathKind::Overview));
        let sample = |tier| {
            let mut field = open_field(&forest, tier).expect("field");
            let once = sample_pose(&mut field, pose, 2000.0, false);
            let twice = sample_pose(&mut field, pose, 2000.0, false);
            assert_eq!(once.stats, twice.stats);
            assert_eq!(once.cpu_cull_ms, 0.0);
            once
        };
        let low = sample(HorizonTier::Low);
        let high = sample(HorizonTier::High);
        assert!(high.stats.emitted > low.stats.emitted, "{high:?} vs {low:?}");
        assert!(low.stats.impostor > 0, "low impostors {}", low.stats.impostor);
        for sample in [&low, &high] {
            let mesh: u32 = sample.stats.per_lod.iter().sum();
            assert_eq!(
                mesh + sample.stats.impostor + sample.stats.culled,
                sample.stats.resident,
                "{sample:?}"
            );
        }
    }

    #[test]
    fn force_lod_zero_emits_only_lod_zero() {
        let forest = small_forest().expect("forest");
        let pose = representative_pose(&path_samples(&forest.source.map, HorizonPathKind::Overview));
        let mut field = open_field(&forest, HorizonTier::NoLod).expect("field");
        let sample = sample_pose(&mut field, pose, 4000.0, false);
        assert!(sample.stats.emitted > 0);
        assert_eq!(sample.stats.per_lod[0], sample.stats.emitted);
        let mesh: u32 = sample.stats.per_lod.iter().sum();
        assert_eq!(
            mesh + sample.stats.impostor + sample.stats.culled,
            sample.stats.resident
        );
        assert_eq!(sample.stats.lod_fading, 0);
        assert_eq!(sample.stats.impostor, 0);
        assert!(sample.stats.per_lod[1..].iter().all(|n| *n == 0));
    }

    #[test]
    fn scatter_lod_colors_are_distinct() {
        let lod0 = scatter_debug_ref(ScatterDebugKind::Lod(0));
        let lod1 = scatter_debug_ref(ScatterDebugKind::Lod(1));
        let fading = scatter_debug_ref(ScatterDebugKind::Fading);
        let impostor = scatter_debug_ref(ScatterDebugKind::Impostor);
        assert!(lod0.unlit && fading.unlit && impostor.unlit);
        assert_ne!(lod0.base_color, lod1.base_color);
        assert_ne!(lod0.base_color, fading.base_color);
        assert_ne!(lod0.base_color, impostor.base_color);
        assert_ne!(fading.base_color, impostor.base_color);
        assert_ne!(
            scatter_debug_material_key(ScatterDebugKind::Lod(0)),
            scatter_debug_material_key(ScatterDebugKind::Impostor)
        );
    }

    #[test]
    fn lod_debug_paints_extracted_meshes() {
        let forest = small_forest().expect("forest");
        let pose = representative_pose(&path_samples(&forest.source.map, HorizonPathKind::Overview));
        let mut field = open_field(&forest, HorizonTier::High).expect("field");
        field.set_lod_debug(true);
        field.settle_streaming(pose.eye);
        field.restart_lod();
        let mut draws = Vec::new();
        let stats = field.collect(&view_of(pose, 2000.0), &mut draws);
        assert!(stats.emitted > 0);
        assert!(!draws.is_empty());
        let palette = [
            scatter_debug_ref(ScatterDebugKind::Lod(0)).base_color,
            scatter_debug_ref(ScatterDebugKind::Lod(1)).base_color,
            scatter_debug_ref(ScatterDebugKind::Lod(2)).base_color,
            scatter_debug_ref(ScatterDebugKind::Lod(3)).base_color,
            scatter_debug_ref(ScatterDebugKind::Fading).base_color,
            scatter_debug_ref(ScatterDebugKind::Impostor).base_color,
        ];
        for mesh in &draws {
            assert!(mesh.material.unlit);
            assert!(
                palette.contains(&mesh.material.base_color),
                "{:?}",
                mesh.material.base_color
            );
        }
    }

    #[test]
    fn no_lod_fit_decision_is_finite() {
        let forest = horizon_forest().expect("forest");
        let count = count_trees(&forest).expect("count");
        let bytes = no_lod_bytes(&forest, count);
        assert!(no_lod_fits(bytes), "{bytes}");
        assert!(!no_lod_fits(no_lod_bytes(&forest, u32::MAX)));
    }

    #[test]
    fn overview_raster_png_has_more_than_one_color() {
        let rgba = raster_positions(
            64,
            36,
            &[
                ([0.0, 0.0, 0.0], [0.1, 0.8, 0.15, 1.0]),
                ([4.0, 0.0, 2.0], [0.9, 0.85, 0.1, 1.0]),
            ],
            [0.0, 8.0, 20.0],
            [0.0, 0.0, 0.0],
        );
        assert!(colors_of(&rgba) > 1);
        let png = encode_rgba_png(64, 36, &rgba).expect("png");
        assert_eq!(&png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
    }

    #[test]
    fn impostor_atlas_bytes_are_stable() {
        let forest = small_forest().expect("forest");
        let field = open_field(&forest, HorizonTier::High).expect("field");
        let settings = ImpostorSettings {
            grid: 2,
            cell: 8,
            far_end_m: 400.0,
            ..ImpostorSettings::default()
        };
        let first = field.bake_impostors(Some(settings));
        let second = field.bake_impostors(Some(settings));
        assert!(first.bytes() > 0);
        assert_eq!(first.bytes(), second.bytes());
    }

    #[test]
    #[ignore = "informational forest horizon count; not a gate"]
    fn perf_count_forest_horizon_overview_high_triangles() {
        let forest = horizon_forest().expect("forest");
        let mut field = open_field(&forest, HorizonTier::High).expect("field");
        let pose = representative_pose(&path_samples(&forest.source.map, HorizonPathKind::Overview));
        let sample = sample_pose(&mut field, pose, 6000.0, false);
        println!(
            "perf-count forest_horizon_overview_high_triangles: ops=1 events={}",
            sample.stats.color_triangles
        );
    }

    /// One drawn instance: object, mesh, material, shadow class, dither bits, debug color, model bits.
    type DrawnPicture = (u64, u64, u64, u8, u32, [u32; 4], [u32; 16]);

    /// Object key, mesh, material, shadow class, dither bits, debug color and model bits.
    fn picture(draws: &[regia_render::FrameMesh<'_>]) -> Vec<DrawnPicture> {
        draws
            .iter()
            .map(|mesh| {
                let shadow = match mesh.shadow {
                    regia_render::ShadowCast::Off => 0,
                    regia_render::ShadowCast::All => 1,
                    regia_render::ShadowCast::Local { .. } => 2,
                };
                let color = mesh.material.base_color.map(f32::to_bits);
                let mut model = [0u32; 16];
                for (column, values) in mesh.model.iter().enumerate() {
                    for (row, value) in values.iter().enumerate() {
                        model[column * 4 + row] = value.to_bits();
                    }
                }
                (
                    mesh.object_key,
                    mesh.mesh_key,
                    mesh.material_key,
                    shadow,
                    mesh.lod_dither.to_bits(),
                    color,
                    model,
                )
            })
            .collect()
    }

    fn settled_picture(
        forest: &super::super::stress::SyntheticForest,
        tier: HorizonTier,
        pose: HorizonEye,
        unlimited: bool,
    ) -> (ScatterFrameStats, Vec<DrawnPicture>) {
        let mut field = open_field(forest, tier).expect("field");
        if unlimited {
            field.set_tile_budget(usize::MAX);
        }
        field.set_lod_debug(true);
        field.settle_streaming(pose.eye);
        field.restart_lod();
        let mut draws = Vec::new();
        let stats = field.collect(&view_of(pose, 2000.0), &mut draws);
        (stats, picture(&draws))
    }

    #[test]
    fn budgeted_settle_matches_the_unlimited_picture() {
        let forest = small_forest().expect("forest");
        let poses_of = |kind| path_samples(&forest.source.map, kind);
        for tier in [HorizonTier::High, HorizonTier::Ultra] {
            for kind in HorizonPathKind::ALL {
                for pose in poses_of(kind) {
                    let (unlimited, unlimited_draws) = settled_picture(&forest, tier, pose, true);
                    let (budgeted, budgeted_draws) = settled_picture(&forest, tier, pose, false);
                    assert_eq!(unlimited, budgeted, "{tier:?} {} {pose:?}", kind.name());
                    assert_eq!(unlimited_draws, budgeted_draws, "{tier:?} {}", kind.name());
                    let mesh: u32 = budgeted.per_lod.iter().sum();
                    assert_eq!(mesh + budgeted.impostor + budgeted.culled, budgeted.resident);
                }
            }
        }
        for tier in [HorizonTier::Low, HorizonTier::Medium, HorizonTier::NoLod] {
            for kind in HorizonPathKind::ALL {
                let pose = representative_pose(&poses_of(kind));
                let (unlimited, unlimited_draws) = settled_picture(&forest, tier, pose, true);
                let (budgeted, budgeted_draws) = settled_picture(&forest, tier, pose, false);
                assert_eq!(unlimited, budgeted, "{tier:?} {}", kind.name());
                assert_eq!(unlimited_draws, budgeted_draws);
            }
        }
    }

    #[test]
    fn a_still_frame_replays_without_rebuilding_tiles() {
        let forest = small_forest().expect("forest");
        let pose = representative_pose(&path_samples(&forest.source.map, HorizonPathKind::Overview));
        let mut field = open_field(&forest, HorizonTier::Ultra).expect("field");
        field.set_lod_debug(true);
        field.settle_streaming(pose.eye);
        field.restart_lod();
        let view = view_of(pose, 2000.0);
        let (first, built) = {
            let mut draws = Vec::new();
            let stats = field.collect(&view, &mut draws);
            (stats, picture(&draws))
        };
        assert!(field.cpu_phases().tiles_rebuilt > 0);
        let second = {
            let mut draws = Vec::new();
            let stats = field.collect(&view, &mut draws);
            assert_eq!(built, picture(&draws));
            stats
        };
        assert_eq!(first, second);
        assert_eq!(field.cpu_phases().tiles_rebuilt, 0);
        assert!(field.cpu_phases().tiles_reused > 0);
        let stream = field.update(pose.eye);
        assert_eq!(stream.placed_tiles, 0);
        assert_eq!(stream.pending_tiles, 0);
        let third = {
            let mut draws = Vec::new();
            let stats = field.collect(&view, &mut draws);
            assert_eq!(built, picture(&draws));
            stats
        };
        assert_eq!(first, third);
        assert_eq!(field.cpu_phases().tiles_rebuilt, 0);
    }

    #[test]
    fn a_moved_eye_settles_to_the_unlimited_picture() {
        let forest = small_forest().expect("forest");
        let pose = representative_pose(&path_samples(&forest.source.map, HorizonPathKind::Floor));
        let moved = HorizonEye {
            eye: [pose.eye[0] + 6.0, pose.eye[1], pose.eye[2] - 4.0],
            target: pose.target,
        };
        let mut walked = open_field(&forest, HorizonTier::High).expect("field");
        walked.set_lod_debug(true);
        walked.settle_streaming(pose.eye);
        walked.settle_streaming(moved.eye);
        walked.restart_lod();
        let mut draws = Vec::new();
        let walked_stats = walked.collect(&view_of(moved, 2000.0), &mut draws);
        let walked_picture = picture(&draws);
        let (fresh, fresh_picture) = settled_picture(&forest, HorizonTier::High, moved, true);
        assert_eq!(walked_stats, fresh);
        assert_eq!(walked_picture, fresh_picture);
    }

    #[test]
    fn a_path_places_at_most_the_frame_budget() {
        let forest = small_forest().expect("forest");
        let poses = path_samples(&forest.source.map, HorizonPathKind::Overview);
        let mut field = open_field(&forest, HorizonTier::Ultra).expect("field");
        let frames = sample_frame_phases(&mut field, &poses, 2000.0);
        assert_eq!(frames.len(), poses.len());
        for frame in &frames {
            assert!(
                frame.phases.tiles_placed as usize <= SCATTER_FRAME_TILE_BUDGET,
                "placed {} pending {}",
                frame.phases.tiles_placed,
                frame.pending_tiles
            );
        }
        assert_eq!(frames[0].phases.tiles_placed, 0);
        assert_eq!(frames[0].pending_tiles, 0);
    }

    #[test]
    #[ignore = "informational scatter CPU phases; not a gate"]
    fn perf_count_scatter_cpu_frame_p95_us() {
        let forest = small_forest().expect("forest");
        let poses = path_samples(&forest.source.map, HorizonPathKind::Overview);
        let mut field = open_field(&forest, HorizonTier::Ultra).expect("field");
        let frames = sample_frame_phases(&mut field, &poses, 2000.0);
        let totals: Vec<u64> = frames.iter().map(|frame| frame.phases.total_ns()).collect();
        let p95_us = percentile_u64(&totals, 0.95) / 1_000;
        println!("perf-count scatter_cpu_frame_p95_us: ops=1 events={p95_us}");
    }
}
