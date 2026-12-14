// SPDX-License-Identifier: MPL-2.0
//! Shadow cache refresh only for moving plants (spec 141 § 8.2, spec 88 § 2.3, ADR-10997, ADR-11748).
//!
//! A dynamics plant joins the dynamic-caster class (ADR-2028: its pages are redrawn in the
//! refreshed cascades) only while it actually moves: per instance and per cascade the tracker
//! keeps the state that cascade's pages were last drawn with (modal coordinates `q`, motion
//! radius, flutter amplitude, and—when supplied—the drawn bone poses). Drift against a cascade's
//! drawn state is the largest of the modal drift `Σ_k |q_k − q_k^drawn| m_k`, the pose-radius
//! change `|r − r^drawn|` (contact corrections outside `q`), and exact `pose_drift` when poses
//! are supplied, plus both states' flutter amplitudes.
//!
//! Under half a shadow texel the instance is a plain cached caster whose box is the rest box
//! grown by the radius it was last committed with, bit for bit the same every frame, so the page
//! cache neither projects nor compares it (ADR-3079). Above it, the caster is dynamic for the
//! frame with its live box grown by the current radius: the cache dirties the pages that box
//! covers, and, when the box changed, the union with the box the pages were drawn with.
//!
//! Each cascade's drawn reference advances in [`FoliageShadowDrift::after_update`] only when that
//! cascade actually redrew the plant (dynamic refresh in `dynamic_mask`, a full redraw of that
//! cascade, or a box change that dirtied its pages). A skipped cascade never acknowledges motion
//! its pages did not draw, and a full redraw of one cascade never resets plants outside it.
//!
//! Original code (spec 141 § 8.2).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use regia_ecs::prelude::*;

use super::bounds::{ClusterMotionTable, modal_drift};
use super::pose::BonePose;
use crate::key_hash::KeyMap;
use crate::paged_shadow::{
    Aabb3, CasterPose, PageUpdate, ShadowCaster, dynamic_footprint_pages, footprint_pages, shadow_texel_m,
};
use crate::skin::JointMatrix;

/// One dynamics plant offered to the shadow pass this frame.
#[derive(Clone, Copy, Debug)]
pub struct FoliageShadowInput<'a> {
    /// Stable caster id (the same id across frames is the same plant).
    pub id: u64,
    /// World box of the plant at rest.
    pub rest_aabb: Aabb3,
    /// Sun cascades the plant is drawn into (bit `i` = cascade `i`).
    pub cascades: u8,
    /// The instance's model matrix and rest bounding sphere.
    pub pose: CasterPose,
    /// The modal coordinates the frame draws (interpolated between the ticks).
    pub q: &'a [f32],
    /// The species' `m_k` ([`super::instance_mode_bounds`]).
    pub mode_bounds: &'a [f32],
    /// The bounds pass's cull radius for the frame, metres (spec 141 § 8.1).
    pub radius_m: f32,
    /// The leaf flutter amplitude this frame, metres (0 in calm air).
    pub flutter_m: f32,
}

/// The frame's foliage shadow counts (spec 141 § 8.2, § 12): `DynamicCasterReport` carries them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FoliageShadowCounts {
    /// Dynamics plants whose drift passed half a texel: in the dynamic class this frame.
    pub moving: u32,
    /// Dynamics plants under the gate: cached like static casters.
    pub still: u32,
    /// Sun pages the moving plants made the frame redraw (pages their boxes cover in the
    /// refreshed cascades that were not redrawn whole; before the merge with other dirty pages).
    pub pages: u32,
}

#[derive(Clone, Copy)]
struct ShadowUpdateCtx<'a> {
    update: &'a PageUpdate,
    light_vps: &'a [[[f32; 4]; 4]],
    dynamic_mask: u8,
    pages_per_axis: u32,
}

#[derive(Clone, Debug)]
struct CascadeDrawn {
    q: Vec<f32>,
    radius_m: f32,
    flutter_m: f32,
    poses: Vec<BonePose>,
}

impl CascadeDrawn {
    fn from_input(input: &FoliageShadowInput<'_>, radius_m: f32, poses: Option<&[BonePose]>) -> Self {
        Self {
            q: input.q.to_vec(),
            radius_m,
            flutter_m: input.flutter_m.max(0.0),
            poses: poses.map_or_else(Vec::new, <[BonePose]>::to_vec),
        }
    }

    fn update_from(&mut self, input: &FoliageShadowInput<'_>, radius_m: f32, poses: Option<&[BonePose]>) {
        self.q.clear();
        self.q.extend_from_slice(input.q);
        self.radius_m = radius_m;
        self.flutter_m = input.flutter_m.max(0.0);
        self.poses.clear();
        if let Some(p) = poses {
            self.poses.extend_from_slice(p);
        }
    }
}

#[derive(Clone, Debug)]
struct PlantState {
    /// Per cascade `0..8`: the state that cascade's pages last drew this plant with.
    cascades: [Option<CascadeDrawn>; 8],
    /// The radius of the box last committed to the page cache (kept bit-for-bit identical while
    /// still so `SunPageCache` skips projecting and comparing it).
    cached_radius_m: f32,
    /// The frame the plant was last offered.
    seen: u64,
}

/// The per-instance drawn states and the gate (spec 141 § 8.2).
#[derive(Clone, Debug, Default)]
pub struct FoliageShadowDrift {
    drawn: KeyMap<u64, PlantState>,
    frame: u64,
    counts: FoliageShadowCounts,
    /// The `dynamic_mask` passed to the most recent `after_update` (0 before the first).
    last_dynamic_mask: u8,
}

/// Half a shadow texel of the finest cascade in `dynamic_mask`, metres: the drift gate. `map_texels`
/// is the cascade shadow map's edge in texels. Infinite when the mask names no cascade.
pub fn foliage_half_texel_m(light_vps: &[[[f32; 4]; 4]], dynamic_mask: u8, map_texels: u32) -> f32 {
    light_vps
        .iter()
        .enumerate()
        .filter(|(i, _)| *i < 8 && dynamic_mask & (1u8 << i) != 0)
        .map(|(_, vp)| 0.5 * shadow_texel_m(vp, map_texels))
        .fold(f32::INFINITY, f32::min)
}

fn grow(aabb: Aabb3, r: f32) -> Aabb3 {
    let r = if r.is_finite() { r.max(0.0) } else { 0.0 };
    Aabb3 {
        min: aabb.min.map(|x| x - r),
        max: aabb.max.map(|x| x + r),
    }
}

fn nan_max(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else {
        a.max(b)
    }
}

fn max_axis_scale(model: [[f32; 4]; 4]) -> f32 {
    let sx = model[0][0] * model[0][0] + model[0][1] * model[0][1] + model[0][2] * model[0][2];
    let sy = model[1][0] * model[1][0] + model[1][1] * model[1][1] + model[1][2] * model[1][2];
    let sz = model[2][0] * model[2][0] + model[2][1] * model[2][1] + model[2][2] * model[2][2];
    let s = sx.max(sy).max(sz).sqrt();
    if s.is_finite() { s } else { 1.0 }
}

fn cascade_drift(
    input: &FoliageShadowInput<'_>,
    drawn: &CascadeDrawn,
    pose_check: Option<(&ClusterMotionTable, &[BonePose])>,
) -> f32 {
    let m_drift = modal_drift(input.q, &drawn.q, input.mode_bounds);
    let r_drift = (input.radius_m - drawn.radius_m).abs();
    let p_drift = match pose_check {
        Some((table, now_poses)) if !drawn.poses.is_empty() => {
            let local = (0..table.cluster_count())
                .map(|c| table.pose_drift(c, now_poses, &drawn.poses))
                .fold(0.0f64, f64::max) as f32;
            local * max_axis_scale(input.pose.model)
        }
        _ => 0.0,
    };
    let flutter = if input.flutter_m.is_nan() {
        f32::NAN
    } else {
        input.flutter_m.max(0.0)
    };
    nan_max(nan_max(m_drift, r_drift), p_drift) + flutter + drawn.flutter_m
}

impl FoliageShadowDrift {
    /// An empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// The counts of the last frame ([`Self::casters`] and [`Self::after_update`]).
    pub fn counts(&self) -> FoliageShadowCounts {
        self.counts
    }

    /// The drift of plant `id` against its drawn state (`None` for a plant not seen yet):
    /// the largest drift across the cascades `input` casts into, combining modal drift,
    /// pose-radius change (contact corrections outside `q`), and flutter.
    pub fn drift(&self, input: &FoliageShadowInput<'_>) -> Option<f32> {
        let state = self.drawn.get(&input.id)?;
        let mut best: Option<f32> = None;
        for (c, slot) in state.cascades.iter().enumerate() {
            if input.cascades & (1u8 << c) == 0 {
                continue;
            }
            if let Some(d) = slot.as_ref() {
                let v = cascade_drift(input, d, None);
                best = Some(best.map_or(v, |prev| nan_max(prev, v)));
            }
        }
        if best.is_some() {
            return best;
        }
        for d in state.cascades.iter().flatten() {
            let v = cascade_drift(input, d, None);
            best = Some(best.map_or(v, |prev| nan_max(prev, v)));
        }
        best
    }

    /// Decides this frame's caster for every plant and appends it to `out` (spec 141 § 8.2):
    /// `half_texel_m` is the gate ([`foliage_half_texel_m`]). A plant seen for the first time is
    /// drawn at its current state (the cache draws a new caster's pages anyway). Drawn references
    /// are NOT advanced here; [`Self::after_update`] advances each cascade's reference only after
    /// that cascade actually redrew the plant. Plants not offered this frame are forgotten.
    pub fn casters(
        &mut self,
        inputs: &[FoliageShadowInput<'_>],
        half_texel_m: f32,
        out: &mut Vec<ShadowCaster>,
    ) {
        self.casters_inner(inputs, &[], None, half_texel_m, out);
    }

    /// [`Self::casters`] with per-cascade gates from `light_vps` / `dynamic_mask` and optional
    /// exact bone-pose drift ([`ClusterMotionTable::pose_drift`]) so non-modal contact motion
    /// invalidates shadows even when `q` and `radius_m` stay unchanged.
    pub fn casters_with_poses(
        &mut self,
        inputs: &[FoliageShadowInput<'_>],
        poses: &[Option<(&ClusterMotionTable, &[BonePose])>],
        light_vps: &[[[f32; 4]; 4]],
        dynamic_mask: u8,
        map_texels: u32,
        out: &mut Vec<ShadowCaster>,
    ) {
        let mut per_cascade = [f32::INFINITY; 8];
        for (c, vp) in light_vps.iter().enumerate().take(8) {
            per_cascade[c] = 0.5 * shadow_texel_m(vp, map_texels);
        }
        let finest = foliage_half_texel_m(light_vps, dynamic_mask, map_texels);
        self.casters_inner(inputs, poses, Some((dynamic_mask, per_cascade)), finest, out);
    }

    fn casters_inner(
        &mut self,
        inputs: &[FoliageShadowInput<'_>],
        poses: &[Option<(&ClusterMotionTable, &[BonePose])>],
        mask_gates: Option<(u8, [f32; 8])>,
        half_texel_m: f32,
        out: &mut Vec<ShadowCaster>,
    ) {
        let _span = tracing::trace_span!("foliage_shadow_drift", plants = inputs.len()).entered();
        self.frame += 1;
        let frame = self.frame;
        let mut counts = FoliageShadowCounts::default();
        for (idx, input) in inputs.iter().enumerate() {
            let pose_check = poses.get(idx).copied().flatten();
            let cur_poses = pose_check.map(|(_, p)| p);
            let Some(state) = self.drawn.get_mut(&input.id) else {
                let mut cascades: [Option<CascadeDrawn>; 8] = Default::default();
                for (c, slot) in cascades.iter_mut().enumerate() {
                    if input.cascades & (1u8 << c) != 0 {
                        *slot = Some(CascadeDrawn::from_input(input, input.radius_m, cur_poses));
                    }
                }
                self.drawn.insert(
                    input.id,
                    PlantState {
                        cascades,
                        cached_radius_m: input.radius_m,
                        seen: frame,
                    },
                );
                counts.still += 1;
                out.push(ShadowCaster {
                    id: input.id,
                    aabb: grow(input.rest_aabb, input.radius_m),
                    cascades: input.cascades,
                    pose: input.pose,
                    dynamic: false,
                    is_static: false,
                });
                continue;
            };
            state.seen = frame;
            let moving = match mask_gates {
                Some((dynamic_mask, per_cascade)) => {
                    let refreshed = input.cascades & dynamic_mask;
                    let mut m = false;
                    for (c, &gate) in per_cascade.iter().enumerate() {
                        if refreshed & (1u8 << c) == 0 {
                            continue;
                        }
                        if let Some(d) = state.cascades[c].as_ref() {
                            let dr = cascade_drift(input, d, pose_check);
                            if dr.is_nan() || dr > gate {
                                m = true;
                                break;
                            }
                        }
                    }
                    // Even outside refreshed cascades, a contact-grown box past the plant's own
                    // finest cascade gate must emit its live radius so the cache updates its box.
                    if !m {
                        let r_diff = (input.radius_m - state.cached_radius_m).abs();
                        let plant_gate = per_cascade
                            .iter()
                            .enumerate()
                            .filter(|(c, _)| input.cascades & (1u8 << c) != 0)
                            .map(|(_, &g)| g)
                            .fold(f32::INFINITY, f32::min);
                        if r_diff.is_nan() || r_diff > plant_gate {
                            m = true;
                        }
                    }
                    m
                }
                None => {
                    // When the caller did not pass `dynamic_mask` to `casters`, check cascades
                    // that were refreshed last frame; if none of this plant's cascades were in
                    // that mask (or before the first `after_update`), check all of its cascades.
                    let active = input.cascades & self.last_dynamic_mask;
                    let check_mask = if active != 0 { active } else { input.cascades };
                    let mut m = false;
                    for (c, slot) in state.cascades.iter().enumerate() {
                        if check_mask & (1u8 << c) == 0 {
                            continue;
                        }
                        if let Some(d) = slot.as_ref() {
                            let dr = cascade_drift(input, d, pose_check);
                            if dr.is_nan() || dr > half_texel_m {
                                m = true;
                                break;
                            }
                        }
                    }
                    m
                }
            };
            let box_radius = if moving {
                counts.moving += 1;
                input.radius_m
            } else {
                counts.still += 1;
                state.cached_radius_m
            };
            out.push(ShadowCaster {
                id: input.id,
                aabb: grow(input.rest_aabb, box_radius),
                cascades: input.cascades,
                pose: input.pose,
                dynamic: moving,
                is_static: false,
            });
        }
        self.drawn.retain(|_, s| s.seen == frame);
        self.counts = counts;
    }

    /// Reads the page cache's decision for the frame: counts the pages the moving plants made it
    /// redraw (`casters` is what [`Self::casters`] appended, `light_vps`, `dynamic_mask` and
    /// `pages_per_axis` what the cache ran with), and advances each plant's per-cascade drawn
    /// reference ONLY for cascades that actually redrew that plant (dynamic refresh in
    /// `dynamic_mask`, a full redraw of that cascade while the plant casts into it, or a box
    /// change that dirtied its pages).
    pub fn after_update(
        &mut self,
        inputs: &[FoliageShadowInput<'_>],
        casters: &[ShadowCaster],
        update: &PageUpdate,
        light_vps: &[[[f32; 4]; 4]],
        dynamic_mask: u8,
        pages_per_axis: u32,
    ) {
        self.after_update_inner(
            inputs,
            &[],
            casters,
            ShadowUpdateCtx {
                update,
                light_vps,
                dynamic_mask,
                pages_per_axis,
            },
        );
    }

    /// [`Self::after_update`] storing exact drawn bone poses alongside the modal state for
    /// [`Self::casters_with_poses`].
    pub fn after_update_poses(
        &mut self,
        inputs_and_poses: &[(FoliageShadowInput<'_>, Option<&[BonePose]>)],
        casters: &[ShadowCaster],
        update: &PageUpdate,
        light_vps: &[[[f32; 4]; 4]],
        dynamic_mask: u8,
        pages_per_axis: u32,
    ) {
        let inputs: Vec<FoliageShadowInput<'_>> = inputs_and_poses.iter().map(|(i, _)| *i).collect();
        let poses: Vec<Option<&[BonePose]>> = inputs_and_poses.iter().map(|(_, p)| *p).collect();
        self.after_update_inner(
            &inputs,
            &poses,
            casters,
            ShadowUpdateCtx {
                update,
                light_vps,
                dynamic_mask,
                pages_per_axis,
            },
        );
    }

    fn after_update_inner(
        &mut self,
        inputs: &[FoliageShadowInput<'_>],
        poses: &[Option<&[BonePose]>],
        casters: &[ShadowCaster],
        ctx: ShadowUpdateCtx<'_>,
    ) {
        let ShadowUpdateCtx {
            update,
            light_vps,
            dynamic_mask,
            pages_per_axis,
        } = ctx;
        self.last_dynamic_mask = dynamic_mask;
        self.counts.pages = dynamic_footprint_pages(
            casters.iter().filter(|c| c.dynamic),
            light_vps,
            dynamic_mask,
            pages_per_axis,
            &update.cascade_full_redraw,
        );
        let cascade_count = light_vps.len().min(8);
        for (idx, input) in inputs.iter().enumerate() {
            let Some(state) = self.drawn.get_mut(&input.id) else {
                continue;
            };
            let caster = casters
                .get(idx)
                .filter(|c| c.id == input.id)
                .or_else(|| casters.iter().find(|c| c.id == input.id));
            let is_dynamic = caster.is_some_and(|c| c.dynamic);
            let emitted_radius = if is_dynamic {
                input.radius_m
            } else {
                state.cached_radius_m
            };
            let box_changed = emitted_radius.to_bits() != state.cached_radius_m.to_bits();
            let cur_poses = poses.get(idx).copied().flatten();
            let mut any_redrawn = false;
            for (c, vp) in light_vps.iter().enumerate().take(cascade_count) {
                let bit = 1u8 << c;
                if input.cascades & bit == 0 {
                    // Plant does not cast into cascade `c`: clear its entry so re-entering
                    // cascade `c` later starts from the state drawn on re-entry, and never let a
                    // full redraw of cascade `c` acknowledge another cascade's drift.
                    state.cascades[c] = None;
                    continue;
                }
                let full = update.cascade_full_redraw.get(c).copied().unwrap_or(false);
                let dyn_refreshed = is_dynamic && (dynamic_mask & bit != 0);
                let newly_entered = state.cascades[c].is_none();
                let box_dirtied = box_changed
                    && !update.dirty.is_empty()
                    && caster.is_some_and(|cstr| {
                        let pages = footprint_pages(cstr.aabb, *vp, c as u32, pages_per_axis);
                        !pages.is_empty() && pages.iter().all(|p| update.dirty.binary_search(p).is_ok())
                    });
                if full || dyn_refreshed || newly_entered || box_dirtied {
                    match state.cascades[c].as_mut() {
                        Some(d) => d.update_from(input, emitted_radius, cur_poses),
                        None => {
                            state.cascades[c] =
                                Some(CascadeDrawn::from_input(input, emitted_radius, cur_poses));
                        }
                    }
                    any_redrawn = true;
                }
            }
            if any_redrawn && is_dynamic {
                state.cached_radius_m = emitted_radius;
            }
        }
    }

    /// Plants tracked (those offered last frame).
    pub fn len(&self) -> usize {
        self.drawn.len()
    }

    /// No plant is tracked.
    pub fn is_empty(&self) -> bool {
        self.drawn.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Extracted frame -> FrameRenderer carrier (zero overhead when no dynamics plants)
// ---------------------------------------------------------------------------

/// Per-entity foliage dynamics shadow data written by [`super::system::update_foliage_dynamics`]
/// and read by [`crate::extract_frame`] and [`crate::FrameRenderer`] (spec 141 § 8.1, § 8.2).
///
/// Managed automatically by [`super::FoliageDynamicsPlugin`]; fields are crate-internal.
#[derive(Component, Clone, Debug)]
pub struct FoliageShadowTrack {
    /// Current modal coordinates `q` (interpolated for T1, closed-form for T0).
    pub(crate) q: Vec<f32>,
    /// Species per-mode bounds `m_k` ([`super::instance_mode_bounds`]).
    pub(crate) mode_bounds: Arc<[f32]>,
    /// Frame cull/shadow motion radius in object space, metres.
    pub(crate) radius_m: f32,
    /// Leaf flutter amplitude this frame, metres.
    pub(crate) flutter_m: f32,
    /// Rest-pose object-space AABB `(min, max)`.
    pub(crate) rest_aabb_local: ([f32; 3], [f32; 3]),
    /// Rest-pose object-space bounding sphere `(center, radius)`.
    pub(crate) rest_sphere: ([f32; 3], f32),
    /// Whole-mesh cluster motion table for exact pose drift.
    pub(crate) table: Option<Arc<ClusterMotionTable>>,
    /// Current bone poses for exact pose drift.
    pub(crate) poses: Vec<BonePose>,
}

type FoliageShadowKey = (usize, usize, u64);

static ACTIVE_FOLIAGE_RECORDS: AtomicUsize = AtomicUsize::new(0);
static FOLIAGE_SHADOW_TABLE: OnceLock<Mutex<KeyMap<FoliageShadowKey, Arc<FoliageShadowTrack>>>> =
    OnceLock::new();

fn shadow_table() -> &'static Mutex<KeyMap<FoliageShadowKey, Arc<FoliageShadowTrack>>> {
    FOLIAGE_SHADOW_TABLE.get_or_init(|| Mutex::new(KeyMap::default()))
}

#[derive(Debug, Default)]
struct FoliageShadowLease {
    keys: Mutex<Vec<FoliageShadowKey>>,
}

impl FoliageShadowLease {
    fn register(&self, key: FoliageShadowKey, track: Arc<FoliageShadowTrack>) {
        let mut table = shadow_table()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inserted = table.insert(key, track).is_none();
        if inserted {
            ACTIVE_FOLIAGE_RECORDS.fetch_add(1, Ordering::Relaxed);
        }
        drop(table);
        let mut keys = self
            .keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inserted {
            keys.push(key);
        }
    }

    fn clear(&self) {
        let mut keys = self
            .keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if keys.is_empty() {
            return;
        }
        let mut table = shadow_table()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut removed = 0usize;
        for key in keys.drain(..) {
            if table.remove(&key).is_some() {
                removed += 1;
            }
        }
        if removed > 0 {
            ACTIVE_FOLIAGE_RECORDS.fetch_sub(removed, Ordering::Relaxed);
        }
    }
}

impl Drop for FoliageShadowLease {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Per-frame foliage dynamics shadow tracks extracted by [`crate::extract_frame`] and carried into
/// `FrameRenderer` via [`crate::ExtractedFrame::frame_scene`] (spec 141 § 8.1, § 8.2).
///
/// Empty (zero heap allocation, zero lock overhead) for frames with no dynamics plants.
#[derive(Debug, Default)]
pub struct ExtractedFoliageShadows {
    entries: Vec<(usize, Arc<FoliageShadowTrack>)>,
    lease: OnceLock<FoliageShadowLease>,
}

impl Clone for ExtractedFoliageShadows {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            // A clone owns distinct `Vec<JointMatrix>` buffers; it acquires its own lease if
            // `frame_scene` is called on it.
            lease: OnceLock::new(),
        }
    }
}

impl ExtractedFoliageShadows {
    /// Number of dynamics plants extracted this frame.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no dynamics plants were extracted this frame.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drops any active leases and clears extracted entries (must run before `ExtractedFrame::meshes`
    /// releases its joint buffers).
    pub(crate) fn clear(&mut self) {
        if let Some(lease) = self.lease.take() {
            lease.clear();
        }
        self.entries.clear();
    }

    /// Records the shadow track for the mesh at `mesh_index` in `ExtractedFrame::meshes`.
    pub(crate) fn push(&mut self, mesh_index: usize, track: FoliageShadowTrack) {
        self.entries.push((mesh_index, Arc::new(track)));
    }

    /// Publishes active `(joints_ptr, joints_len, object_key)` entries for `FrameRenderer` while
    /// a [`crate::FrameScene`] borrows from this [`crate::ExtractedFrame`].
    pub(crate) fn publish_for_scene(&self, mesh_index: usize, joints: &[JointMatrix], object_key: u64) {
        if self.entries.is_empty() || joints.is_empty() {
            return;
        }
        if let Ok(pos) = self.entries.binary_search_by_key(&mesh_index, |(idx, _)| *idx) {
            let track = Arc::clone(&self.entries[pos].1);
            let key = (joints.as_ptr() as usize, joints.len(), object_key);
            let lease = self.lease.get_or_init(FoliageShadowLease::default);
            lease.register(key, track);
        }
    }
}

/// Looks up the foliage shadow track for a `FrameMesh` by its borrowed joint slice address and
/// `object_key`. Fast-paths with a single relaxed atomic load when no dynamics plants are active.
pub(crate) fn lookup_foliage_shadow(
    joints: &[JointMatrix],
    object_key: u64,
) -> Option<Arc<FoliageShadowTrack>> {
    if joints.is_empty() || ACTIVE_FOLIAGE_RECORDS.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let key = (joints.as_ptr() as usize, joints.len(), object_key);
    let table = shadow_table()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    table.get(&key).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paged_shadow::{PageId, SunPageCache, footprint_pages, project_aabb_to_shadow_uv};

    /// Pages per cascade edge and shadow-map texels per cascade edge of the test cascades.
    const PAGES: u32 = 8;
    const TEXELS: u32 = 2048;
    /// Four modes with these `m_k`, metres per unit `q_k`.
    const MODE_BOUNDS: [f32; 4] = [0.8, 0.5, 0.3, 0.2];

    /// Cascade 0 covers world x, z in [-50, 50]; cascade 1 in [-200, 200].
    fn vps() -> Vec<[[f32; 4]; 4]> {
        [0.02f32, 0.005]
            .iter()
            .map(|&s| {
                [
                    [s, 0.0, 0.0, 0.0],
                    [0.0, 0.0, 0.0, 0.0],
                    [0.0, s, 0.0, 0.0],
                    [0.0, 0.0, 0.0, 1.0],
                ]
            })
            .collect()
    }

    /// A 1 m plant at `(x, z)`.
    fn plant(id: u64, x: f32, z: f32) -> (u64, Aabb3, CasterPose) {
        let aabb = Aabb3 {
            min: [x - 0.5, 0.0, z - 0.5],
            max: [x + 0.5, 1.0, z + 0.5],
        };
        let mut model = [[0.0f32; 4]; 4];
        for (i, col) in model.iter_mut().enumerate() {
            col[i] = 1.0;
        }
        model[3] = [x, 0.0, z, 1.0];
        let pose = CasterPose {
            model,
            center: [0.0, 0.5, 0.0],
            radius: 0.9,
        };
        (id, aabb, pose)
    }

    /// 1000 plants on a 2.5 m grid inside cascade 0.
    fn field() -> Vec<(u64, Aabb3, CasterPose)> {
        (0..1000u64)
            .map(|i| {
                plant(
                    i + 1,
                    -40.0 + 2.5 * (i % 32) as f32,
                    -40.0 + 2.5 * (i / 32) as f32,
                )
            })
            .collect()
    }

    fn radius(q: &[f32]) -> f32 {
        q.iter().zip(MODE_BOUNDS).map(|(q, m)| q.abs() * m).sum()
    }

    struct Frame {
        update: PageUpdate,
        casters: Vec<ShadowCaster>,
        counts: FoliageShadowCounts,
    }

    /// One frame: the tracker decides the casters, the cache updates with cascade 0 refreshed.
    fn frame(
        drift: &mut FoliageShadowDrift,
        cache: &mut SunPageCache,
        plants: &[(u64, Aabb3, CasterPose)],
        q: &dyn Fn(u64) -> Vec<f32>,
    ) -> Frame {
        let vps = vps();
        let states: Vec<Vec<f32>> = plants.iter().map(|p| q(p.0)).collect();
        let inputs: Vec<FoliageShadowInput<'_>> = plants
            .iter()
            .zip(&states)
            .map(|(&(id, rest_aabb, pose), q)| FoliageShadowInput {
                id,
                rest_aabb,
                cascades: u8::MAX,
                pose,
                q,
                mode_bounds: &MODE_BOUNDS,
                radius_m: radius(q),
                flutter_m: 0.0,
            })
            .collect();
        let gate = foliage_half_texel_m(&vps, 0b01, TEXELS);
        let mut casters = Vec::new();
        drift.casters(&inputs, gate, &mut casters);
        let update = cache.update_with_footprints(&casters, &vps, 0b01, |cascade, index| {
            project_aabb_to_shadow_uv(casters[index].aabb, vps[cascade])
        });
        drift.after_update(&inputs, &casters, &update, &vps, 0b01, PAGES);
        Frame {
            counts: drift.counts(),
            update,
            casters,
        }
    }

    fn pages_of(aabb: Aabb3, cascades: &[u32]) -> Vec<PageId> {
        let vps = vps();
        let mut out: Vec<PageId> = cascades
            .iter()
            .flat_map(|&c| footprint_pages(aabb, vps[c as usize], c, PAGES))
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    #[test]
    fn the_gate_is_half_a_texel_of_the_finest_refreshed_cascade() {
        let vps = vps();
        let texel0 = 100.0 / TEXELS as f32;
        assert!((foliage_half_texel_m(&vps, 0b01, TEXELS) - 0.5 * texel0).abs() < 1e-6);
        assert!((foliage_half_texel_m(&vps, 0b10, TEXELS) - 2.0 * texel0).abs() < 1e-5);
        assert!((foliage_half_texel_m(&vps, 0b11, TEXELS) - 0.5 * texel0).abs() < 1e-6);
        assert!(foliage_half_texel_m(&vps, 0, TEXELS).is_infinite());
    }

    /// Spec 141 § 14 Shadows: in still air 1000 rigged plants in cascade 0 redraw no page.
    #[test]
    fn calm_air_redraws_no_foliage_pages() {
        let plants = field();
        let mut drift = FoliageShadowDrift::new();
        let mut cache = SunPageCache::new(2, PAGES);
        let calm = |_: u64| vec![0.0f32; 4];
        let first = frame(&mut drift, &mut cache, &plants, &calm);
        assert!(
            first.update.cascade_full_redraw.iter().all(|f| *f),
            "the first frame draws everything"
        );
        for n in 0..10 {
            let f = frame(&mut drift, &mut cache, &plants, &calm);
            assert_eq!(f.counts.moving, 0, "frame {n}: {:?}", f.counts);
            assert_eq!(f.counts.still, 1000, "frame {n}");
            assert_eq!(f.counts.pages, 0, "frame {n}");
            assert!(f.update.dirty.is_empty(), "frame {n}: {:?}", f.update.dirty);
            assert_eq!(f.update.dynamic_pages, 0, "frame {n}");
            if n > 0 {
                // The first update after a redraw builds the references (ADR-3079); after that a
                // held plant is not even projected.
                assert_eq!(f.update.casters_visited, 0, "frame {n}");
            }
            assert!(f.casters.iter().all(|c| !c.dynamic));
        }
        assert_eq!(drift.len(), 1000);
    }

    /// Spec 141 § 14 Shadows: one contacted bush among 1000 still plants dirties exactly the pages
    /// its bounds cover: the union of the box its pages were drawn with and its grown box on the
    /// frame the box grows (the cache's moved-caster rule, every cascade it is drawn into), then
    /// its grown box in the refreshed cascade while it keeps moving, and nothing once it rests.
    #[test]
    fn one_bush_dirties_its_pages() {
        let plants = field();
        let bush = 500u64;
        let (_, rest, _) = plants[(bush - 1) as usize];
        let mut drift = FoliageShadowDrift::new();
        let mut cache = SunPageCache::new(2, PAGES);
        let push = std::cell::Cell::new(0.0f32);
        let q = |id: u64| {
            if id == bush {
                let p = push.get();
                vec![p, -0.5 * p, 0.25 * p, 0.0]
            } else {
                vec![0.0; 4]
            }
        };
        frame(&mut drift, &mut cache, &plants, &q);
        frame(&mut drift, &mut cache, &plants, &q);
        // The contact bends the bush: about 1.3 m of motion radius.
        push.set(1.0);
        let r = radius(&q(bush));
        let grown = grow(rest, r);
        let f = frame(&mut drift, &mut cache, &plants, &q);
        assert_eq!(f.counts.moving, 1, "{:?}", f.counts);
        assert_eq!(f.counts.still, 999);
        let want = {
            let mut all = pages_of(rest, &[0, 1]);
            all.extend(pages_of(grown, &[0, 1]));
            all.sort_unstable();
            all.dedup();
            all
        };
        assert_eq!(
            f.update.dirty, want,
            "the drawn box and the grown box, nothing else"
        );
        assert_eq!(f.counts.pages, pages_of(grown, &[0]).len() as u32);
        assert!(f.counts.pages > 0);
        let caster = f.casters.iter().find(|c| c.id == bush).expect("the bush");
        assert!(caster.dynamic);
        assert_eq!(caster.aabb, grown);
        // Still moving, same radius: only its grown box in the refreshed cascade.
        push.set(-1.0);
        let f = frame(&mut drift, &mut cache, &plants, &q);
        assert_eq!(f.counts.moving, 1);
        assert_eq!(f.update.dirty, pages_of(grown, &[0]));
        assert_eq!(f.update.dynamic_pages, f.counts.pages);
        // Held where it was last drawn (a character standing in the bush): kept.
        let f = frame(&mut drift, &mut cache, &plants, &q);
        assert_eq!(f.counts.moving, 0);
        assert!(f.update.dirty.is_empty(), "{:?}", f.update.dirty);
    }

    /// Spec 141 § 14 Shadows: a drift under half a texel keeps the pages, even as it creeps frame
    /// after frame, until the drift against the drawn state (not against last frame) passes the
    /// gate; then the plant redraws once and is kept again.
    #[test]
    fn sub_texel_drift_keeps_pages() {
        let plants = [plant(1, 0.0, 0.0), plant(2, 10.0, 10.0)];
        let gate = foliage_half_texel_m(&vps(), 0b01, TEXELS);
        // Each frame mode 0 creeps by 0.3 of the gate's worth of q.
        let step = 0.3 * gate / MODE_BOUNDS[0];
        let tick = std::cell::Cell::new(0u32);
        let q = |id: u64| {
            if id == 1 {
                vec![step * tick.get() as f32, 0.0, 0.0, 0.0]
            } else {
                vec![0.0; 4]
            }
        };
        let mut drift = FoliageShadowDrift::new();
        let mut cache = SunPageCache::new(2, PAGES);
        frame(&mut drift, &mut cache, &plants, &q);
        frame(&mut drift, &mut cache, &plants, &q);
        let mut redraws = Vec::new();
        for t in 1..=12 {
            tick.set(t);
            let f = frame(&mut drift, &mut cache, &plants, &q);
            if f.counts.moving > 0 {
                assert!(!f.update.dirty.is_empty());
                redraws.push(t);
            } else {
                assert!(
                    f.update.dirty.is_empty(),
                    "tick {t}: sub-texel drift keeps the pages"
                );
            }
        }
        // 0.3 of the gate per frame: the drift passes it on the fourth frame after each redraw.
        assert_eq!(redraws, vec![4, 8, 12], "redraws once per accumulated half texel");
        // A NaN state is never kept.
        let broken = |id: u64| if id == 1 { vec![f32::NAN; 4] } else { vec![0.0; 4] };
        let f = frame(&mut drift, &mut cache, &plants, &broken);
        assert_eq!(f.counts.moving, 1);
    }

    #[test]
    fn gone_plants_are_forgotten() {
        let mut drift = FoliageShadowDrift::new();
        let mut cache = SunPageCache::new(2, PAGES);
        let calm = |_: u64| vec![0.0f32; 4];
        frame(&mut drift, &mut cache, &field(), &calm);
        assert_eq!(drift.len(), 1000);
        frame(&mut drift, &mut cache, &field()[..10], &calm);
        assert_eq!(drift.len(), 10);
        frame(&mut drift, &mut cache, &[], &calm);
        assert!(drift.is_empty());
    }

    /// A skipped dynamic refresh must not acknowledge a pose that no shadow page drew.
    #[test]
    fn review_drift_survives_a_frame_without_a_refreshed_cascade() {
        // Only the far cascade covers this plant (cascade 0 ends at x = 50 m).
        let (id, rest_aabb, pose) = plant(1, 80.0, 0.0);
        let vps = vps();
        let mut drift = FoliageShadowDrift::new();
        let mut cache = SunPageCache::new(2, PAGES);
        let mut update = |q: &[f32], mask: u8| {
            let inputs = [FoliageShadowInput {
                id,
                rest_aabb,
                cascades: 0b10,
                pose,
                q,
                mode_bounds: &MODE_BOUNDS,
                // Opposite modal positions have identical radii and root transforms.
                radius_m: radius(q),
                flutter_m: 0.0,
            }];
            let mut casters = Vec::new();
            let threshold = foliage_half_texel_m(&vps, mask, TEXELS);
            drift.casters(&inputs, threshold, &mut casters);
            let result = cache.update_with_footprints(&casters, &vps, mask, |cascade, index| {
                project_aabb_to_shadow_uv(casters[index].aabb, vps[cascade])
            });
            drift.after_update(&inputs, &casters, &result, &vps, mask, PAGES);
            result
        };
        update(&[0.2, 0.0, 0.0, 0.0], 0b11);
        update(&[0.2, 0.0, 0.0, 0.0], 0b11);
        // Cascade 0 is refreshed while this plant only casts into cascade 1. The global
        // finest-refreshed gate is finite, but none of this plant's pages redraw.
        let skipped = update(&[-0.2, 0.0, 0.0, 0.0], 0b01);
        assert!(
            skipped.dirty.is_empty(),
            "unchanged bounds in an unrefreshed cascade"
        );
        let resumed = update(&[-0.2, 0.0, 0.0, 0.0], 0b11);
        assert!(
            !resumed.dirty.is_empty(),
            "cascade 1 still holds +0.2, so refreshing it at -0.2 must redraw its pages"
        );
    }

    /// T2 contact corrections are in the pose bound, outside the modal state (§ 8.1).
    #[test]
    fn review_contact_motion_outside_q_invalidates_the_shadow() {
        let (id, rest_aabb, pose) = plant(1, 0.0, 0.0);
        let mut drift = FoliageShadowDrift::new();
        let q = [0.0; 4];
        let mut input = FoliageShadowInput {
            id,
            rest_aabb,
            cascades: 0b01,
            pose,
            q: &q,
            mode_bounds: &MODE_BOUNDS,
            radius_m: 0.0,
            flutter_m: 0.0,
        };
        let mut out = Vec::new();
        drift.casters(&[input], 0.01, &mut out);
        // A contact joint correction displaces a branch 0.5 m without changing q or
        // the instance's root transform. The pose bounds pass reports that motion.
        input.radius_m = 0.5;
        out.clear();
        drift.casters(&[input], 0.01, &mut out);
        assert!(
            out[0].dynamic,
            "a corrected branch outside the old rest box must invalidate its shadow"
        );
        assert_eq!(out[0].aabb, grow(rest_aabb, 0.5));
    }

    /// A full redraw of cascade 0 must never reset a far-only plant's drift in cascade 1.
    #[test]
    fn full_redraw_of_other_cascade_keeps_far_plant_drift() {
        let (id, rest_aabb, pose) = plant(1, 80.0, 0.0);
        let vps = vps();
        let mut drift = FoliageShadowDrift::new();
        let mut cache = SunPageCache::new(2, PAGES);
        let q_pos = [0.2, 0.0, 0.0, 0.0];
        let q_neg = [-0.2, 0.0, 0.0, 0.0];
        fn make_input<'a>(
            id: u64,
            rest_aabb: Aabb3,
            pose: CasterPose,
            q: &'a [f32],
        ) -> FoliageShadowInput<'a> {
            FoliageShadowInput {
                id,
                rest_aabb,
                cascades: 0b10,
                pose,
                q,
                mode_bounds: &MODE_BOUNDS,
                radius_m: radius(q),
                flutter_m: 0.0,
            }
        }
        for _ in 0..2 {
            let inputs = [make_input(id, rest_aabb, pose, &q_pos)];
            let mut casters = Vec::new();
            drift.casters_with_poses(&inputs, &[], &vps, 0b11, TEXELS, &mut casters);
            let update = cache.update_with_footprints(&casters, &vps, 0b11, |c, i| {
                project_aabb_to_shadow_uv(casters[i].aabb, vps[c])
            });
            drift.after_update(&inputs, &casters, &update, &vps, 0b11, PAGES);
        }
        // Shift cascade 0's matrix so cascade 0 does a full redraw while cascade 1 does not,
        // and only cascade 0 is in dynamic_mask. Meanwhile the far-only plant flips to -0.2.
        let mut shifted_vps = vps.clone();
        shifted_vps[0][3][0] = 0.5;
        let inputs = [make_input(id, rest_aabb, pose, &q_neg)];
        let mut casters = Vec::new();
        drift.casters_with_poses(&inputs, &[], &shifted_vps, 0b01, TEXELS, &mut casters);
        let skipped = cache.update_with_footprints(&casters, &shifted_vps, 0b01, |c, i| {
            project_aabb_to_shadow_uv(casters[i].aabb, shifted_vps[c])
        });
        assert!(skipped.cascade_full_redraw[0] && !skipped.cascade_full_redraw[1]);
        drift.after_update(&inputs, &casters, &skipped, &shifted_vps, 0b01, PAGES);
        // Restore mask 0b11: cascade 1 never redrew at -0.2, so it must redraw now.
        let mut casters = Vec::new();
        drift.casters_with_poses(&inputs, &[], &shifted_vps, 0b11, TEXELS, &mut casters);
        let resumed = cache.update_with_footprints(&casters, &shifted_vps, 0b11, |c, i| {
            project_aabb_to_shadow_uv(casters[i].aabb, shifted_vps[c])
        });
        drift.after_update(&inputs, &casters, &resumed, &shifted_vps, 0b11, PAGES);
        assert!(
            resumed.dirty.iter().any(|p| p.cascade == 1),
            "cascade 0 full redraw must not erase cascade 1's pending drift"
        );
    }

    /// Same-radius non-modal contact motion (equal q and equal radius_m) invalidates via pose_drift.
    #[test]
    fn same_radius_contact_pose_drift_invalidates_shadow() {
        use crate::foliage_dynamics::{
            ClusterGroupBounds, NO_PARENT, PlantBone, PlantCylinder, PlantDynamics, PlantRuntimeParams,
            VertexBinding,
        };
        let model = PlantDynamics {
            preset: "shrub".into(),
            params: PlantRuntimeParams {
                drag_coefficient: 0.8,
                reconfiguration_exponent: -0.6,
                leaf_width_m: 0.04,
                alpha_max_rad: 1.2,
                modulus_of_rupture_pa: 4.0e7,
                breakable: false,
            },
            bones: vec![PlantBone {
                parent: NO_PARENT,
                pivot: [0.0, 0.0, 0.0],
                tip: [0.0, 1.0, 0.0],
                axis0: [0.0, 0.0, -1.0],
                radius_m: 0.03,
                capsule_radius_m: 0.08,
                mass_kg: 1.0,
                stiffness: 100.0,
                drag_area_m2: 0.1,
                center_of_pressure: [0.0, 0.5, 0.0],
                section_modulus_m3: 1e-4,
                sample: 0,
                depth: 0,
            }],
            total_mass_kg: 1.0,
            cylinder: PlantCylinder {
                base: [0.0; 3],
                radius: 0.5,
                height: 1.0,
            },
            sample_points: vec![[0.0, 0.5, 0.0]],
            modes: Vec::new(),
            angle_shapes: Vec::new(),
            displacement_shapes: Vec::new(),
            wind_projections: Vec::new(),
            residual: vec![[[0.0; 3]; 2]],
            cluster_groups: ClusterGroupBounds::default(),
            binding: vec![
                VertexBinding {
                    bone: 0,
                    parent_weight: 0,
                };
                2
            ],
        };
        let positions = [[0.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let table = ClusterMotionTable::whole_mesh(&model, &positions).expect("table");
        let left = model.pose(&[[0.5, 0.0]], true);
        let right = model.pose(&[[-0.5, 0.0]], true);
        let r_left = table.pose_radius(0, &left) as f32;
        let r_right = table.pose_radius(0, &right) as f32;
        assert!(
            (r_left - r_right).abs() < 1e-5,
            "symmetric bends have equal radius"
        );
        let (id, rest_aabb, pose) = plant(1, 0.0, 0.0);
        let vps = vps();
        let mut drift = FoliageShadowDrift::new();
        let mut cache = SunPageCache::new(2, PAGES);
        let q = [0.0; 4];
        let mut step = |poses: &[BonePose], r: f32| {
            let inputs = [FoliageShadowInput {
                id,
                rest_aabb,
                cascades: 0b01,
                pose,
                q: &q,
                mode_bounds: &MODE_BOUNDS,
                radius_m: r,
                flutter_m: 0.0,
            }];
            let pose_checks = [Some((&table, poses))];
            let mut casters = Vec::new();
            drift.casters_with_poses(&inputs, &pose_checks, &vps, 0b01, TEXELS, &mut casters);
            let update = cache.update_with_footprints(&casters, &vps, 0b01, |c, i| {
                project_aabb_to_shadow_uv(casters[i].aabb, vps[c])
            });
            drift.after_update_poses(&[(inputs[0], Some(poses))], &casters, &update, &vps, 0b01, PAGES);
            (casters[0].dynamic, update)
        };
        step(&left, r_left);
        let (still_dyn, still_upd) = step(&left, r_left);
        assert!(!still_dyn && still_upd.dirty.is_empty());
        // Flip the contact bend to the opposite side with the exact same radius and q = 0.
        let (flipped_dyn, flipped_upd) = step(&right, r_right);
        assert!(
            flipped_dyn,
            "opposite-side contact pose with equal radius must invalidate"
        );
        assert!(!flipped_upd.dirty.is_empty());
        // Holding the new pose caches again.
        let (held_dyn, held_upd) = step(&right, r_right);
        assert!(!held_dyn && held_upd.dirty.is_empty());
    }
}
