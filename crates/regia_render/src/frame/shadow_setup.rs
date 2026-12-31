// SPDX-License-Identifier: MPL-2.0
//! The shadow plan of `FrameRenderer::render_into` after the CPU plan (ADR-1552 split, line m):
//! the cascade and atlas targets, each caster's bounds and cascades, the translucent casters,
//! the page and atlas-tile caches, then the frame's shadow jobs and each job's caster list.
//! Moved out of `frame.rs` unchanged; `&mut self` methods because they keep the shadow caches.

use super::*;

/// Page-cache id base of the shared draw's dynamic shadow boxes (ADR-2028), one id per box index.
const SHARED_DYNAMIC_CASTER_ID: u64 = 0x5A4E_D0D7_0000_0000;
/// Caster id of a swaying persistent set's box in the dynamic class (ADR-3916).
const SWAY_SET_CASTER_ID: u64 = 0x5357_4159_5345_5400;

/// One dynamic-class caster for a world box, or `None` when the box must not enter the page cache.
///
/// A non-finite corner or an inverted box is refused. [`crate::paged_shadow::CasterPose::displacement_bound`]
/// returns infinity for a non-finite pose, and the cache then counts that caster as moved on every
/// update, so the pages it covers stay dirty. Shared grass boxes and swaying persistent sets both
/// go through here.
pub(crate) fn admit_dynamic_shadow_box(
    id: u64,
    min: [f32; 3],
    max: [f32; 3],
    cascades: u8,
) -> Option<crate::paged_shadow::ShadowCaster> {
    let finite = min.iter().chain(max.iter()).all(|v| v.is_finite());
    if !finite || (0..3).any(|axis| max[axis] < min[axis]) {
        return None;
    }
    let center = [0, 1, 2].map(|axis| 0.5 * (min[axis] + max[axis]));
    let half = [0, 1, 2].map(|axis| 0.5 * (max[axis] - min[axis]));
    Some(crate::paged_shadow::ShadowCaster {
        is_static: false,
        id,
        aabb: crate::paged_shadow::Aabb3 { min, max },
        cascades,
        pose: crate::paged_shadow::CasterPose {
            model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
            center,
            radius: (half[0] * half[0] + half[1] * half[1] + half[2] * half[2]).sqrt(),
        },
        dynamic: true,
    })
}

/// What the casters' plan reads from the frame.
pub(super) struct ShadowCasterInputs<'a> {
    /// The frame's scene (shadow switches, quality, eye).
    pub(super) scene: &'a FrameScene<'a>,
    /// The CPU shadow plan; the near sun tile may be dropped and the cascade counts are set.
    pub(super) plan: &'a mut shadow_plan::ShadowPlan,
    /// The local lights uploaded this frame.
    pub(super) uploaded: &'a [crate::LabLocalLight],
    /// The frame's draws.
    pub(super) draws: &'a [Draw],
    /// Indices of the shadow casters.
    pub(super) shadow_ix: &'a [usize],
    /// Instanced (storage-object) draws are on.
    pub(super) gpu_objects: bool,
    /// The visibility-buffer sets cast cluster shadows this frame.
    pub(super) vis_shadow_state: bool,
}

/// Per-cascade redraw flags, view-projections, and extra-directional / shared local-light plan
/// passed from caster planning to job building.
pub(super) struct ShadowCascadePlan {
    /// Light view-projection per drawn sun cascade; the first `vp_count` are set.
    pub(super) cascade_vps: [[[f32; 4]; 4]; crate::forward::CASCADE_COUNT as usize],
    /// Drawn sun cascades with a matrix in `cascade_vps`.
    pub(super) vp_count: usize,
    /// Per sun cascade: whole-cascade redraw for meshes.
    pub(super) mesh_full: Vec<bool>,
    /// Per sun cascade: the UV union of the mesh pages redrawn otherwise.
    pub(super) shadow_regions: [[f32; 4]; 4],
    /// Per active extra directional cascade: whole-cascade redraw for meshes (ADR-16567).
    pub(super) extra_full: Vec<bool>,
    /// Per extra directional cascade: the UV union of dirty pages redrawn (`[0,0,1,1]` = whole).
    pub(super) extra_shadow_regions: [[f32; 4]; crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES],
    /// Dirty pages reported by `extra_pages` for kept extra directional cascades.
    pub(super) extra_dirty_pages: Vec<crate::paged_shadow::PageId>,
    /// Per shadow caster (parallel to `shadow_ix`): bitmask of extra directional cascades it casts into.
    pub(super) extra_caster_masks: Vec<u8>,
    /// Per active extra directional cascade: each caster's light-space UV footprint.
    pub(super) extra_uv: Vec<Vec<scratch::Footprint>>,
    /// The shared draw's local-light shadow casters changed since the previous frame.
    pub(super) local_shared_changed: bool,
}

impl Default for ShadowCascadePlan {
    fn default() -> Self {
        Self {
            cascade_vps: [[[0.0; 4]; 4]; crate::forward::CASCADE_COUNT as usize],
            vp_count: 0,
            mesh_full: Vec::new(),
            shadow_regions: [[0.0; 4]; 4],
            extra_full: Vec::new(),
            extra_shadow_regions: [[0.0; 4]; crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES],
            extra_dirty_pages: Vec::new(),
            extra_caster_masks: Vec::new(),
            extra_uv: Vec::new(),
            local_shared_changed: false,
        }
    }
}

/// The casters' plan: targets, caster bounds and cascades, translucent casters, cache report.
pub(super) struct ShadowCasters {
    /// Sun cascades drawn this frame (0 without directional shadows).
    pub(super) active_cascades: u32,
    /// Sun cascade map edge in texels.
    pub(super) csm_size: u32,
    /// `active_cascades` as an index bound.
    pub(super) cascade_count: usize,
    /// Paged sun shadows are on.
    pub(super) paging: bool,
    /// Sun cascade split distances.
    pub(super) csm_splits: Vec<f32>,
    /// `(world aabb, cascade mask)` per shadow caster.
    pub(super) caster_info: Vec<(Option<crate::paged_shadow::Aabb3>, u8)>,
    /// Indices of the translucent casters.
    pub(super) trans_ix: Vec<usize>,
    /// Translucent sun cascades drawn this frame.
    pub(super) trans_cascades: u32,
    /// The translucent atlas pair is live.
    pub(super) trans_local: bool,
    /// `(world aabb, cascade mask)` per translucent caster.
    pub(super) trans_info: Vec<(Option<crate::paged_shadow::Aabb3>, u8)>,
    /// Visibility-buffer casters draw as clusters this frame.
    pub(super) vis_shadows: bool,
    /// Each caster's footprint per cascade.
    pub(super) cascade_uv_lists: scratch::ListOfLists<scratch::Footprint>,
    /// Bounded casters for the page and atlas caches.
    pub(super) casters: Vec<crate::paged_shadow::ShadowCaster>,
    /// `caster_info` index of each entry of `casters`.
    pub(super) caster_slot: Vec<usize>,
    /// The shadow cache report so far.
    pub(super) report: ShadowCacheReport,
    /// MSAA sample count.
    pub(super) samples: u32,
    /// Per-cascade matrices, redraw regions, and extra/local shared plan (ADR-16567).
    pub(super) cascade_plan: ShadowCascadePlan,
}

/// What the shadow jobs and caster lists read from the frame.
pub(super) struct ShadowJobInputs<'a> {
    /// The frame's scene (shadow switches).
    pub(super) scene: &'a FrameScene<'a>,
    /// The CPU shadow plan.
    pub(super) plan: &'a shadow_plan::ShadowPlan,
    /// The frame's draws.
    pub(super) draws: &'a [Draw],
    /// Indices of the shadow casters.
    pub(super) shadow_ix: &'a [usize],
    /// `(world aabb, cascade mask)` per shadow caster.
    pub(super) caster_info: &'a [(Option<crate::paged_shadow::Aabb3>, u8)],
    /// Each caster's footprint per cascade.
    pub(super) cascade_uv: &'a [Vec<scratch::Footprint>],
    /// Sun cascade map edge in texels.
    pub(super) csm_size: u32,
    /// Sun cascades drawn this frame, as an index bound.
    pub(super) cascade_count: usize,
    /// Paged sun shadows are on.
    pub(super) paging: bool,
    /// MSAA sample count.
    pub(super) samples: u32,
    /// Visibility-buffer casters draw as clusters this frame.
    pub(super) vis_shadows: bool,
    /// `caster_info` slot of each page-cache caster (`ShadowCasters::caster_slot`).
    pub(super) caster_slot: &'a [usize],
    /// Per-cascade matrices, redraw flags, and extra/local shared shadow plan.
    pub(super) cascade_plan: &'a ShadowCascadePlan,
}

/// Cache key of the "every non-cluster caster" list. Cascades are `0..4`, so `u32::MAX`
/// does not collide with a sun page `(cascade, page)`.
const LOCAL_CASTER_KEY: (u32, Option<(u32, u32)>) = (u32::MAX, None);
/// Near-sun tile list. The page slot distinguishes it from the local-light list.
const NEAR_CASTER_KEY: (u32, Option<(u32, u32)>) = (u32::MAX, Some((0, 0)));
/// Precipitation-tile list.
const PRECIP_CASTER_KEY: (u32, Option<(u32, u32)>) = (u32::MAX, Some((0, 1)));

/// One cached caster list. `stamp_matches` is false when the filter's extra input (the near
/// rectangle, the precipitation view) changed; the entry is dropped and built again. The
/// caller still clears every list when the caster set itself is stale.
fn cached_caster_list(
    cache: &mut CasterListCache,
    key: (u32, Option<(u32, u32)>),
    stamp_matches: bool,
    rebuilt: &mut u32,
    build: impl FnOnce() -> std::sync::Arc<[usize]>,
) -> std::sync::Arc<[usize]> {
    if !stamp_matches {
        cache.lists.remove(&key);
    }
    if let Some(list) = cache.lists.get(&key) {
        return std::sync::Arc::clone(list);
    }
    *rebuilt += 1;
    let list = build();
    cache.lists.insert(key, std::sync::Arc::clone(&list));
    list
}

/// Rest-pose bounds of a static caster. A skinned draw ignores the stored rest pose (the joints
/// have moved the vertices); the caller falls back to its joint-palette bound (`Draw::skin_bound`),
/// and a caster with neither is drawn into every cascade.
fn static_caster_bounds(draw: &Draw, meshes: &crate::key_hash::KeyMap<u64, MeshEntry>) -> Option<MeshBounds> {
    if !draw.rigid {
        return None;
    }
    meshes.get(&draw.mesh).and_then(|entry| entry.bounds)
}

fn max_axis_scale(model: [[f32; 4]; 4]) -> f32 {
    let m = regia_core::glam::Mat4::from_cols_array_2d(&model);
    let s = m
        .x_axis
        .truncate()
        .length_squared()
        .max(m.y_axis.truncate().length_squared())
        .max(m.z_axis.truncate().length_squared())
        .sqrt();
    if s.is_finite() { s } else { 1.0 }
}

fn world_aabb_from_local((lo, hi): ([f32; 3], [f32; 3]), model: [[f32; 4]; 4]) -> crate::paged_shadow::Aabb3 {
    let m = regia_core::glam::Mat4::from_cols_array_2d(&model);
    let mut wmin = [f32::INFINITY; 3];
    let mut wmax = [f32::NEG_INFINITY; 3];
    for x in [lo[0], hi[0]] {
        for y in [lo[1], hi[1]] {
            for z in [lo[2], hi[2]] {
                let p = m
                    .transform_point3(regia_core::glam::Vec3::new(x, y, z))
                    .to_array();
                for ((mn, mx), c) in wmin.iter_mut().zip(wmax.iter_mut()).zip(p) {
                    *mn = mn.min(c);
                    *mx = mx.max(c);
                }
            }
        }
    }
    crate::paged_shadow::Aabb3 { min: wmin, max: wmax }
}

/// The frame's shadow jobs and each job's caster list.
pub(super) struct ShadowJobs {
    /// The shadow jobs (cascades, pages, atlas tiles).
    pub(super) shadow_jobs: Vec<ShadowJob>,
    /// Draw indices per job.
    pub(super) job_casters: Vec<std::sync::Arc<[usize]>>,
}

impl FrameRenderer {
    /// Allocates the shadow targets and builds the casters' bounds, cascades, translucent
    /// casters and the page and atlas-tile cache report.
    pub(super) fn plan_shadow_casters(
        &mut self,
        d: &crate::TrackedDevice,
        inputs: ShadowCasterInputs<'_>,
    ) -> ShadowCasters {
        let ShadowCasterInputs {
            scene,
            plan,
            uploaded,
            draws,
            shadow_ix,
            gpu_objects,
            vis_shadow_state,
        } = inputs;
        // ---- Shadow targets ----
        let active_cascades = if scene.directional_shadows {
            scene
                .quality
                .csm_cascade_count
                .clamp(1, crate::forward::CASCADE_COUNT)
        } else {
            0
        };
        let csm_size = if active_cascades > 0 {
            scene.quality.csm_resolution.max(16)
        } else {
            4
        };
        if self
            .csm
            .as_ref()
            .is_none_or(|(size, active, _)| *size != csm_size || *active != active_cascades)
        {
            // One texture per cascade: a cascade's clear must not erase its
            // sibling (one texture with several views shares storage). Inactive
            // cascade slots bind a 4² dummy.
            let mut views = Vec::with_capacity(4);
            for _ in 0..active_cascades {
                let (_, view) = depth_target(d, csm_size, csm_size, "csm");
                views.push(view);
            }
            let (_, dummy) = depth_target(d, 4, 4, "csm dummy");
            while views.len() < 4 {
                views.push(dummy.clone());
            }
            self.csm = Some((csm_size, active_cascades, views));
            self.csm_valid = false;
            self.sun_pages = crate::paged_shadow::SunPageCache::new(
                active_cascades.max(1),
                crate::paged_shadow::SUN_PAGES_PER_AXIS,
            );
            self.foliage_drift = crate::foliage_dynamics::FoliageShadowDrift::new();
        }
        if self
            .atlas
            .as_ref()
            .is_none_or(|(size, _)| *size != plan.atlas_size)
        {
            let (_, view) = depth_target(d, plan.atlas_size, plan.atlas_size, "shadow atlas");
            self.atlas = Some((plan.atlas_size, view));
            self.atlas_valid = false;
            self.atlas_tiles = crate::paged_shadow::AtlasTileCache::new();
            self.extra_pages = crate::paged_shadow::SunPageCache::new(
                self.extra_pages_count.max(1) as u32,
                crate::paged_shadow::SUN_PAGES_PER_AXIS,
            );
            self.extra_tile_rects = [None; crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES];
            self.shared_extra_shadow_keys = [None; crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES];
        }

        // Page invalidation before any pipeline borrow: a moving caster dirties
        // only the pages its old and new bounds cover. A clean cascade is omitted.
        let cascade_count = active_cascades as usize;
        let paging = scene.quality.paged_sun_shadows;
        // Per caster (parallel to `shadow_ix`): world bounds and the sun cascades it is drawn
        // into ([`ShadowCast`]). A bounded skinned caster uses its palette bound (ADR-5418);
        // unbounded casters (skins without one, compute twins) go everywhere.
        let mut csm_splits = self.scratch.csm_splits.take();
        csm_splits.extend(
            plan.csm
                .cascades
                .iter()
                .take(cascade_count)
                .map(|c| c.split_distance),
        );
        // The far planes this frame draws with (`FrameRenderer::csm_far_planes`).
        let recorded = csm_splits.len().min(4);
        self.last_csm_far_planes.1 = recorded;
        self.last_csm_far_planes.0[..recorded].copy_from_slice(&csm_splits[..recorded]);
        let eye_v = regia_core::glam::Vec3::from_array(scene.eye);
        let span = tracing::info_span!("shadow_caster_info").entered();
        let mut caster_info = self.scratch.caster_info.take();
        caster_info.extend(shadow_ix.iter().map(|&index| {
            let draw = &draws[index];
            match static_caster_bounds(draw, &self.meshes).or(draw.skin_bound) {
                Some(bounds) => {
                    // The instanced shadow path draws the caster with its shadow model.
                    let model = if gpu_objects {
                        shadow_model(draw.model, draw.shadow)
                    } else {
                        draw.model
                    };
                    let mut aabb = world_caster_aabb(bounds, model);
                    // A vertex-stage graph's offset can move the caster past its mesh bound.
                    for axis in 0..3 {
                        aabb.min[axis] -= draw.inflate;
                        aabb.max[axis] += draw.inflate;
                    }
                    let c = regia_core::glam::Vec3::from_array([
                        (aabb.min[0] + aabb.max[0]) * 0.5,
                        (aabb.min[1] + aabb.max[1]) * 0.5,
                        (aabb.min[2] + aabb.max[2]) * 0.5,
                    ]);
                    let radius = (aabb.max[0] - aabb.min[0]) * 0.5;
                    let centre = match draw.shadow {
                        ShadowCast::Local { anchor: Some(a), .. } => regia_core::glam::Vec3::from_array(a),
                        _ => c,
                    };
                    (
                        Some(aabb),
                        cascade_mask(draw.shadow, centre.distance(eye_v), radius, &csm_splits),
                    )
                }
                None => (None, u8::MAX),
            }
        }));
        drop(span);
        // The near sun tile is skipped entirely (no draw, no lookup) when no mesh lies within its
        // range of the eye (ADR-164). It is the last tile, so dropping it keeps every local
        // light's tile index.
        if let Some(near_index) = plan.near_tile {
            let range = crate::NEAR_SUN_RANGE_M;
            // The casters' world bounds are already at hand (`caster_info`): a mesh that casts
            // no sun shadow (rare on a hull) does not wake the tile on its own.
            let live = caster_info.iter().any(|&(aabb, _)| {
                aabb.is_some_and(|aabb| {
                    let d2: f32 = (0..3)
                        .map(|axis| {
                            let e = scene.eye[axis];
                            let gap = e - e.clamp(aabb.min[axis], aabb.max[axis]);
                            gap * gap
                        })
                        .sum();
                    d2 < range * range
                })
            });
            if !live {
                if near_index + 1 == plan.tiles.len() {
                    plan.tiles.truncate(near_index);
                }
                plan.near_tile = None;
                self.near_tile_vp = None;
            }
        }
        plan.csm.count[3] = plan.near_tile.map_or(0.0, |index| (index + 1) as f32);
        // Translucent casters (alpha-blended and transmissive; additive light adds, never
        // blocks): they shadow by their transmittance through the translucency maps
        // (`translucent_shadow`), off-screen ones included. Each gets its bounds and cascades
        // like an opaque caster.
        // Hair cards cast through the translucency maps' alpha test; a tier without those maps
        // (Mobile, Desktop Low) draws them shadowless rather than as opaque card outlines.
        let hair_shadows =
            scene.quality.translucent_shadow_cascades > 0 || scene.quality.translucent_local_shadows;
        let mut trans_ix = self.scratch.trans_ix.take();
        trans_ix.extend(
            draws
                .iter()
                .enumerate()
                .filter(|(_, draw)| {
                    casts_translucent_shadow(draw.alpha_mode, draw.shadow, draw.over)
                        || (draw.hair
                            && hair_shadows
                            && casts_translucent_shadow(ALPHA_BLEND, draw.shadow, draw.over))
                })
                .map(|(index, _)| index),
        );
        let trans_cascades = if scene.directional_shadows && !trans_ix.is_empty() {
            scene.quality.translucent_shadow_cascades.min(active_cascades)
        } else {
            0
        };
        let trans_local = scene.quality.translucent_local_shadows
            && !trans_ix.is_empty()
            && !plan.tiles.is_empty()
            && plan.atlas_size > 0;
        let mut trans_info = self.scratch.trans_info.take();
        trans_info.extend(trans_ix.iter().map(|&index| {
            let draw = &draws[index];
            match static_caster_bounds(draw, &self.meshes) {
                Some(bounds) => {
                    let mut aabb = world_caster_aabb(bounds, draw.model);
                    for axis in 0..3 {
                        aabb.min[axis] -= draw.inflate;
                        aabb.max[axis] += draw.inflate;
                    }
                    let c = regia_core::glam::Vec3::new(
                        (aabb.min[0] + aabb.max[0]) * 0.5,
                        (aabb.min[1] + aabb.max[1]) * 0.5,
                        (aabb.min[2] + aabb.max[2]) * 0.5,
                    );
                    let radius = (aabb.max[0] - aabb.min[0]) * 0.5;
                    let centre = match draw.shadow {
                        ShadowCast::Local { anchor: Some(a), .. } => regia_core::glam::Vec3::from_array(a),
                        _ => c,
                    };
                    (
                        Some(aabb),
                        cascade_mask(draw.shadow, centre.distance(eye_v), radius, &csm_splits),
                    )
                }
                None => (None, u8::MAX),
            }
        }));
        // Placeholders bind until the first translucent caster; the maps then stay allocated.
        if let Some(pipes) = self.pipes.as_ref() {
            self.translucent_maps.ensure_base(d, &pipes.translucent);
        }
        let caustics = super::glass_caustics::wanted(&scene.quality);
        let main_view = self.view_pass.is_none() && !self.capturing_probe;
        self.translucent_maps.caustics.request(caustics, main_view);
        if trans_cascades > 0 {
            // The caustic layers come with the first caustic caster and stay while the switch does.
            let caustics = caustics
                && (self.translucent_maps.has_caustic_layers()
                    || trans_ix.iter().any(|&index| draws[index].caustic));
            self.translucent_maps.ensure_csm(
                d,
                translucent_shadow::csm_edge(csm_size),
                trans_cascades,
                caustics,
            );
        }
        if trans_local {
            self.translucent_maps
                .ensure_atlas(d, translucent_shadow::atlas_edge(plan.atlas_size));
        }
        // The receiver's switches: y = translucent cascades, z = the atlas pair is live.
        plan.csm.count[1] = trans_cascades as f32;
        plan.csm.count[2] = if trans_local { 1.0 } else { 0.0 };
        crate::staging::defer_if_changed(
            &mut self.belt,
            d,
            &mut self.csm_bytes,
            self.csm_buf.as_ref().expect("csm buffer"),
            bytemuck::bytes_of(&plan.csm),
        );
        // Light view-projection per drawn cascade (at most `CASCADE_COUNT`, no allocation).
        let mut cascade_vps = [[[0.0f32; 4]; 4]; crate::forward::CASCADE_COUNT as usize];
        let vp_count = cascade_count.min(plan.csm.cascades.len()).min(cascade_vps.len());
        for (slot, cascade) in cascade_vps.iter_mut().zip(&plan.csm.cascades).take(vp_count) {
            *slot = cascade.light_view_proj;
        }
        let vps = &cascade_vps[..vp_count];
        // Dynamic-caster class (ADR-2028): casters whose vertex stage reads the clock move
        // inside their bounds, so their pages are refreshed in the policy's cascades.
        let dynamic_policy = self.dynamic_casters.resolve(&scene.quality);
        // Foliage dynamics shadow drift gate (spec 141 § 8.1, § 8.2, ADR-10997, ADR-11748):
        // evaluate dynamics plants before footprint projection so `caster_info` and `cascade_uv`
        // use the exact box emitted by `FoliageShadowDrift` (cached when still, grown when moving).
        let mut foliage_slots: Vec<usize> = Vec::new();
        let mut foliage_inputs: Vec<crate::foliage_dynamics::FoliageShadowInput<'_>> = Vec::new();
        let mut foliage_pose_checks = Vec::new();
        for (slot, (&index, info)) in shadow_ix.iter().zip(&caster_info).enumerate() {
            let draw = &draws[index];
            let Some(ref track) = draw.foliage else {
                continue;
            };
            let model = if gpu_objects {
                shadow_model(draw.model, draw.shadow)
            } else {
                draw.model
            };
            let scale = max_axis_scale(model);
            let rest_aabb = world_aabb_from_local(track.rest_aabb_local, model);
            let content_rev = self.meshes.get(&draw.mesh).map_or(0, |mesh| mesh.content_rev);
            let id = super::shadow_plan::caster_content_id(
                shadow_caster_id(draw.object, draw.mesh, draw.shadow),
                content_rev,
            );
            foliage_slots.push(slot);
            foliage_inputs.push(crate::foliage_dynamics::FoliageShadowInput {
                id,
                rest_aabb,
                cascades: info.1,
                pose: crate::paged_shadow::CasterPose {
                    model,
                    center: track.rest_sphere.0,
                    radius: track.rest_sphere.1,
                },
                q: &track.q,
                mode_bounds: &track.mode_bounds,
                radius_m: track.radius_m * scale + draw.inflate,
                flutter_m: track.flutter_m * scale,
            });
            foliage_pose_checks.push(track.table.as_deref().map(|t| (t, track.poses.as_slice())));
        }
        let mut foliage_casters = Vec::with_capacity(foliage_inputs.len());
        self.foliage_drift.casters_with_poses(
            &foliage_inputs,
            &foliage_pose_checks,
            vps,
            dynamic_policy.cascade_mask,
            csm_size,
            &mut foliage_casters,
        );
        for (&slot, caster) in foliage_slots.iter().zip(&foliage_casters) {
            caster_info[slot].0 = Some(caster.aabb);
        }
        // Visibility-buffer casters draw as clusters: the cull reads each one's cascade choice.
        let vis_shadows = vis_shadow_state && self.visbuffer.instance_count() > 0;
        if vis_shadows {
            for (slot, &index) in shadow_ix.iter().enumerate() {
                if let Some(instance) = draws[index].vis_instance {
                    self.visbuffer.set_shadow_mask(instance, caster_info[slot].1);
                }
            }
        }
        // Each caster's light-space footprint (shadow-map UV min and max) per cascade,
        // projected once: the page cache and the per-page caster lists both use it.
        // A caster's light-space footprint (`scratch::Footprint`): shadow-map UV min and max.
        let span = tracing::info_span!("shadow_footprints").entered();
        let mut cascade_uv_lists = self.scratch.cascade_uv.take();
        // One task per cascade instead of the loop below (ADR-2074): the same lists.
        let parallel_plan = scene.quality.frame_pipelining.effective().parallel_shadow_plan
            && crate::paged_shadow::worth_a_task_per_cascade(caster_info.len());
        if parallel_plan {
            let mut vps = [[[0.0f32; 4]; 4]; crate::forward::CASCADE_COUNT as usize];
            let count = cascade_count.min(vps.len());
            for (slot, cascade) in vps.iter_mut().zip(&plan.csm.cascades).take(count) {
                *slot = cascade.light_view_proj;
            }
            let lists = cascade_uv_lists.push_lists(count);
            crate::paged_shadow::project_footprints_parallel(lists, &vps[..count], &caster_info);
        }
        let serial_cascades = if parallel_plan { 0 } else { cascade_count };
        for (k, cascade) in plan.csm.cascades.iter().take(serial_cascades).enumerate() {
            // A caster outside this cascade's mask is never looked up here (the page cache
            // and the job lists test the mask first), so it is not projected.
            let bit = 1u8 << k.min(7);
            cascade_uv_lists
                .push_list()
                .extend(caster_info.iter().map(|&(aabb, mask)| {
                    aabb.filter(|_| mask & bit != 0).map(|aabb| {
                        crate::paged_shadow::project_aabb_to_shadow_uv(aabb, cascade.light_view_proj)
                    })
                }));
        }
        let cascade_uv = cascade_uv_lists.lists();
        drop(span);
        let span = tracing::info_span!("shadow_caster_rows").entered();
        let mut casters = self.scratch.casters.take();
        // `caster_info` index of each entry of `casters`.
        let mut caster_slot = self.scratch.caster_slot.take();
        let mut unbounded = false;
        let mut foliage_cursor = 0usize;
        // The occlusion tile's cache key reads the casters on unpaged frames too.
        if paging || plan.precip_tile.is_some() {
            for (slot, (index, info)) in shadow_ix.iter().zip(&caster_info).enumerate() {
                let draw = &draws[*index];
                if draw.foliage.is_some() {
                    if let Some(&caster) = foliage_casters.get(foliage_cursor) {
                        casters.push(caster);
                        caster_slot.push(slot);
                    }
                    foliage_cursor += 1;
                    continue;
                }
                match info.0 {
                    Some(aabb) => {
                        // The same model and bounds as `caster_info`'s box: the box misses a
                        // turn about the sphere's centre, the pose does not.
                        let model = if gpu_objects {
                            shadow_model(draw.model, draw.shadow)
                        } else {
                            draw.model
                        };
                        let bounds = static_caster_bounds(draw, &self.meshes).or(draw.skin_bound);
                        // Bytes rewritten in place make a new caster id: the old one's pages
                        // and the new one's are redrawn, as for a mesh swap (ADR-5594).
                        let content_rev = self.meshes.get(&draw.mesh).map_or(0, |mesh| mesh.content_rev);
                        casters.push(crate::paged_shadow::ShadowCaster {
                            id: super::shadow_plan::caster_content_id(
                                shadow_caster_id(draw.object, draw.mesh, draw.shadow),
                                content_rev,
                            ),
                            aabb,
                            cascades: info.1,
                            pose: crate::paged_shadow::CasterPose {
                                model,
                                center: bounds.map_or([0.0; 3], |b| b.center),
                                radius: bounds.map_or(0.0, |b| b.radius),
                            },
                            dynamic: draw.animated,
                            is_static: draw.is_static,
                        });
                        caster_slot.push(slot);
                    }
                    None => unbounded = true,
                }
            }
        }
        // Shared-draw content that sways in its shadow pass (grass) joins the class as one
        // dynamic caster per reported box, in the refreshed cascades it draws into. Its slot is
        // past `caster_info`, so its footprint is projected here rather than looked up. The
        // atlas cache stops short of these boxes: shared geometry draws into cascades only.
        let mesh_casters = casters.len();
        drop(span);
        let mut shared_dynamic = 0u32;
        if paging && let Some(shared) = self.shared_draw.as_ref() {
            let box_cascades = shared.dynamic_shadow_box_cascades() & dynamic_policy.cascade_mask;
            let boxes = if box_cascades != 0 {
                shared.dynamic_shadow_boxes()
            } else {
                &[]
            };
            for (i, &[min, max]) in boxes.iter().enumerate() {
                let Some(caster) = admit_dynamic_shadow_box(
                    SHARED_DYNAMIC_CASTER_ID ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15),
                    min,
                    max,
                    box_cascades,
                ) else {
                    continue;
                };
                casters.push(caster);
                caster_slot.push(usize::MAX);
                shared_dynamic += 1;
            }
        }
        // A persistent set that sways moves inside its pages too, and no draw names them (ADR-3916).
        // Its clusters draw in every job that covers them, so its box joins the class.
        if paging && dynamic_policy.cascade_mask != 0 {
            for (i, &[min, max]) in self.visbuffer.sway_set_boxes().iter().enumerate() {
                let Some(caster) = admit_dynamic_shadow_box(
                    SWAY_SET_CASTER_ID ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15),
                    min,
                    max,
                    dynamic_policy.cascade_mask,
                ) else {
                    continue;
                };
                casters.push(caster);
                caster_slot.push(usize::MAX);
            }
        }
        // Dynamic caster overlay (ADR-10118): a mesh caster that moves leaves the static pages,
        // and its pages are rebuilt from the static layer with only the moving casters drawn.
        let span = tracing::info_span!("shadow_overlay_classes").entered();
        let overlay_ok = paging
            && scene.directional_shadows
            && !self.caster_overlay_off
            && !self.shadow_occlusion.enabled
            && self
                .shared_draw
                .as_ref()
                .is_none_or(|draw| (0..cascade_count).all(|i| draw.cascade_shadow_key(i as u32).is_some()));
        let overlay_changes = if overlay_ok {
            let sun_pages = &self.sun_pages;
            let footprint = |k: usize, i: usize| {
                cascade_uv
                    .get(k)
                    .and_then(|uv| uv.get(caster_slot.get(i).copied()?).copied().flatten())
            };
            self.caster_overlay.cpu.classify(
                &casters[..mesh_casters],
                |i| {
                    // A mesh draw the frame draws itself: not a cluster set, not a shared box,
                    // not a caster whose vertex stage moves it every frame (ADR-2028's class).
                    let slot = caster_slot[i];
                    slot != usize::MAX
                        && !casters[i].dynamic
                        && shadow_ix.get(slot).is_some_and(|&index| {
                            let draw = &draws[index];
                            !(vis_shadows && draw.vis && !draw.vis_masked)
                        })
                },
                |i| sun_pages.reference_moved(&casters[i], vps, |k| footprint(k, i)),
            )
        } else {
            if self.caster_overlay.engaged || self.caster_overlay.cpu.active() {
                // Switched off while the live map holds overlay depth: redraw it whole.
                self.csm_valid = false;
            }
            self.caster_overlay.cpu.clear();
            crate::paged_shadow::OverlayChanges::default()
        };
        let mut engaged = overlay_ok && self.caster_overlay.cpu.active();
        if engaged {
            let live = self
                .csm
                .as_ref()
                .map(|(_, _, views)| views.clone())
                .unwrap_or_default();
            let count = (active_cascades as usize).min(live.len());
            if let Err(err) = self.caster_overlay.ensure(d, csm_size, &live[..count]) {
                tracing::warn!(target: "regia_render", %err, "shadow caster overlay off: no static layer");
                self.caster_overlay.cpu.clear();
                self.csm_valid = false;
                engaged = false;
            }
        }
        self.caster_overlay.engaged = engaged;
        // The static layer's casters: every caster but the overlay's.
        let mut static_casters = Vec::new();
        let mut static_slot = Vec::new();
        if engaged {
            let flags = self.caster_overlay.cpu.flags();
            for (i, caster) in casters.iter().enumerate() {
                if !flags.get(i).copied().unwrap_or(false) {
                    static_casters.push(*caster);
                    static_slot.push(caster_slot[i]);
                }
            }
        }
        let (update_casters, update_slot) = if engaged {
            (static_casters.as_slice(), static_slot.as_slice())
        } else {
            (casters.as_slice(), caster_slot.as_slice())
        };
        drop(span);
        let span = tracing::info_span!("shadow_sun_pages").entered();
        let mut report = ShadowCacheReport {
            caster_overlay: engaged,
            overlay_casters: self.caster_overlay.cpu.len() as u32,
            overlay_demoted: overlay_changes.demoted,
            overlay_released: overlay_changes.released,
            overlay_static_bytes: self.caster_overlay.static_bytes(),
            near_sun_tile: plan.near_tile.is_some(),
            // Static-marked casters admitted to the page caches (`specs/14` A1): the count
            // proves the marker reaches the caches; their keep test is strict (see
            // `paged_shadow::decide`).
            static_casters: casters.iter().filter(|caster| caster.is_static).count() as u32,
            dynamic: crate::foliage_wind::DynamicCasterReport {
                policy: dynamic_policy,
                animated_casters: shadow_ix.iter().filter(|&&index| draws[index].animated).count() as u32,
                skinned_casters: shadow_ix
                    .iter()
                    .filter(|&&index| draws[index].animated && draws[index].skin_bound.is_some())
                    .count() as u32,
                shared_boxes: shared_dynamic,
                ..Default::default()
            },
            sun_casters_per_cascade: sun_casters_per_cascade(
                &caster_info,
                if scene.directional_shadows {
                    cascade_count
                } else {
                    0
                },
            ),
            ..ShadowCacheReport::default()
        };
        if paging && scene.directional_shadows {
            self.sun_pages
                .set_parallel(scene.quality.frame_pipelining.effective().parallel_shadow_plan);
            let mut update = self.sun_pages.update_with_footprints(
                update_casters,
                vps,
                dynamic_policy.cascade_mask,
                |cascade, index| {
                    cascade_uv
                        .get(cascade)
                        .and_then(|uv| uv.get(update_slot.get(index).copied()?).copied().flatten())
                        .unwrap_or_else(|| {
                            crate::paged_shadow::project_aabb_to_shadow_uv(
                                update_casters[index].aabb,
                                vps[cascade],
                            )
                        })
                },
            );
            if unbounded || self.had_unbounded_caster {
                update.cascade_full_redraw = vec![true; cascade_count];
            }
            if !foliage_inputs.is_empty() {
                let inputs_and_poses: Vec<_> = foliage_inputs
                    .iter()
                    .zip(&foliage_pose_checks)
                    .map(|(input, pc)| (*input, pc.map(|(_, p)| p)))
                    .collect();
                self.foliage_drift.after_update_poses(
                    &inputs_and_poses,
                    &foliage_casters,
                    &update,
                    vps,
                    dynamic_policy.cascade_mask,
                    self.sun_pages.pages_per_axis(),
                );
            }
            report.static_dirty_pages.clone_from(&update.dirty);
            report.dirty_pages = update.dirty;
            report.cascade_full_redraw = update.cascade_full_redraw;
            report.caster_events = update.caster_events;
            report.dynamic.dynamic_pages = update.dynamic_pages;
            self.had_unbounded_caster = unbounded;
        }
        drop(span);
        let span = tracing::info_span!("shadow_atlas_tiles").entered();
        let foliage_counts = self.foliage_drift.counts();
        report.dynamic.set_foliage(foliage_counts);
        report.dynamic.animated_casters += foliage_counts.moving;
        if paging {
            let mut lights = Vec::new();
            for &index in &plan.shadowed {
                let Some(light) = uploaded.get(index) else {
                    continue;
                };
                match light {
                    crate::LabLocalLight::Point(point) => lights.push(crate::paged_shadow::AtlasLight {
                        id: index as u64,
                        center: point.position,
                        radius: point.radius,
                    }),
                    crate::LabLocalLight::Spot(spot) => lights.push(crate::paged_shadow::AtlasLight {
                        id: index as u64,
                        center: spot.position,
                        radius: spot.range,
                    }),
                }
            }
            let (tiles, dynamic_tiles) = self.atlas_tiles.update_refreshing(
                &lights,
                &casters[..mesh_casters],
                dynamic_policy.local_lights,
            );
            report.dirty_atlas_tiles = tiles;
            report.dynamic.dynamic_atlas_tiles = dynamic_tiles;
        }
        drop(span);
        // Extra directional shadow cascade page cache (ADR-16567): each extra cascade gets its own
        // page cache grid (independent of the sun cascades' splits) and reuses atlas depth across
        // frames until its matrix, atlas rectangle, casters or shared terrain/grass key change.
        let extra_count = plan
            .extra_tile_meta
            .len()
            .min(crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES);
        let mut extra_caster_masks = Vec::new();
        let mut extra_uv: Vec<Vec<scratch::Footprint>> = Vec::new();
        let mut extra_full = vec![true; extra_count];
        let mut extra_shadow_regions = [[0.0f32; 4]; crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES];
        let mut extra_dirty_pages = Vec::new();
        if extra_count > 0 {
            // Split distances of one extra directional light (same across every extra light).
            let mut per_light_splits = [0.0f32; crate::EXTRA_DIRECTIONAL_SHADOW_CASCADES];
            let mut splits_len = 0usize;
            for &(_, c_in_light, split) in plan.extra_tile_meta.iter().take(extra_count) {
                let c = c_in_light as usize;
                if c < per_light_splits.len() {
                    per_light_splits[c] = split;
                    splits_len = splits_len.max(c + 1);
                }
            }
            let light_splits = &per_light_splits[..splits_len];
            extra_caster_masks.reserve(shadow_ix.len());
            for (&index, &(aabb, _)) in shadow_ix.iter().zip(&caster_info) {
                let draw = &draws[index];
                let light_mask = match aabb {
                    Some(aabb) => {
                        let c = regia_core::glam::Vec3::new(
                            (aabb.min[0] + aabb.max[0]) * 0.5,
                            (aabb.min[1] + aabb.max[1]) * 0.5,
                            (aabb.min[2] + aabb.max[2]) * 0.5,
                        );
                        let radius = (aabb.max[0] - aabb.min[0]) * 0.5;
                        let centre = match draw.shadow {
                            ShadowCast::Local { anchor: Some(a), .. } => {
                                regia_core::glam::Vec3::from_array(a)
                            }
                            _ => c,
                        };
                        cascade_mask(draw.shadow, centre.distance(eye_v), radius, light_splits)
                    }
                    None => u8::MAX,
                };
                let mut flat_mask = 0u8;
                for (k, &(_, c_in_light, _)) in plan.extra_tile_meta.iter().enumerate().take(extra_count) {
                    if light_mask & (1u8 << c_in_light.min(7)) != 0 {
                        flat_mask |= 1u8 << k.min(7);
                    }
                }
                extra_caster_masks.push(flat_mask);
            }
            let mut extra_vps = Vec::with_capacity(extra_count);
            for (k, &(tile_index, _, _)) in plan.extra_tile_meta.iter().enumerate().take(extra_count) {
                let vp = plan.tiles[tile_index].gpu.view_proj;
                extra_vps.push(vp);
                let bit = 1u8 << k.min(7);
                let footprints: Vec<scratch::Footprint> = caster_info
                    .iter()
                    .zip(&extra_caster_masks)
                    .map(|(&(aabb, _), &mask)| {
                        aabb.filter(|_| mask & bit != 0)
                            .map(|aabb| crate::paged_shadow::project_aabb_to_shadow_uv(aabb, vp))
                    })
                    .collect();
                extra_uv.push(footprints);
            }
            if paging {
                if self.extra_pages_count != extra_count {
                    self.extra_pages = crate::paged_shadow::SunPageCache::new(
                        extra_count as u32,
                        crate::paged_shadow::SUN_PAGES_PER_AXIS,
                    );
                    self.extra_pages_count = extra_count;
                    self.extra_tile_rects = [None; crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES];
                    self.shared_extra_shadow_keys = [None; crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES];
                }
                let mut extra_dynamic_mask = 0u8;
                for (k, &(_, c_in_light, _)) in plan.extra_tile_meta.iter().enumerate().take(extra_count) {
                    if dynamic_policy.cascade_mask & (1u8 << c_in_light.min(7)) != 0 {
                        extra_dynamic_mask |= 1u8 << k.min(7);
                    }
                }
                let mut extra_casters: Vec<crate::paged_shadow::ShadowCaster> =
                    Vec::with_capacity(casters.len());
                let mut extra_slots: Vec<usize> = Vec::with_capacity(casters.len());
                for (i, caster) in casters.iter().enumerate() {
                    let slot = caster_slot[i];
                    if slot < extra_caster_masks.len() {
                        let mut c = *caster;
                        c.cascades = extra_caster_masks[slot];
                        extra_casters.push(c);
                        extra_slots.push(slot);
                    } else if caster.dynamic && extra_dynamic_mask != 0 {
                        let mut c = *caster;
                        c.cascades = extra_dynamic_mask;
                        extra_casters.push(c);
                        extra_slots.push(usize::MAX);
                    }
                }
                self.extra_pages
                    .set_parallel(scene.quality.frame_pipelining.effective().parallel_shadow_plan);
                let mut extra_update = self.extra_pages.update_with_footprints(
                    &extra_casters,
                    &extra_vps,
                    extra_dynamic_mask,
                    |cascade, index| {
                        extra_uv
                            .get(cascade)
                            .and_then(|uv| uv.get(extra_slots.get(index).copied()?).copied().flatten())
                            .unwrap_or_else(|| {
                                crate::paged_shadow::project_aabb_to_shadow_uv(
                                    extra_casters[index].aabb,
                                    extra_vps[cascade],
                                )
                            })
                    },
                );
                if unbounded || self.had_unbounded_caster {
                    extra_update.cascade_full_redraw = vec![true; extra_count];
                }
                let extra_page_n = self.extra_pages.pages_per_axis().max(1) as f32;
                for (k, &(tile_index, _, _)) in plan.extra_tile_meta.iter().enumerate().take(extra_count) {
                    let tile = &plan.tiles[tile_index];
                    let rect = [tile.x, tile.y, tile.size, tile.size];
                    let moved_rect = self.extra_tile_rects[k] != Some(rect);
                    let full = !self.atlas_valid
                        || moved_rect
                        || extra_update.cascade_full_redraw.get(k).copied().unwrap_or(true);
                    extra_full[k] = full;
                    if full {
                        extra_shadow_regions[k] = [0.0, 0.0, 1.0, 1.0];
                    } else {
                        let mut r = [1.0f32, 1.0, 0.0, 0.0];
                        for page in extra_update.dirty.iter().filter(|page| page.cascade == k as u32) {
                            r[0] = r[0].min(page.x as f32 / extra_page_n);
                            r[1] = r[1].min(page.y as f32 / extra_page_n);
                            r[2] = r[2].max((page.x + 1) as f32 / extra_page_n);
                            r[3] = r[3].max((page.y + 1) as f32 / extra_page_n);
                        }
                        extra_shadow_regions[k] = if r[2] > r[0] { r } else { [0.0; 4] };
                    }
                }
                extra_dirty_pages = extra_update.dirty;
            } else {
                for region in extra_shadow_regions.iter_mut().take(extra_count) {
                    *region = [0.0, 0.0, 1.0, 1.0];
                }
            }
        }
        // Shared local-light shadow casters (terrain underside over caves, ADR-16567): if the
        // underside mask or heights changed, dirty every shadowed local light overlapping the
        // old or new underside bounds so its atlas tiles redraw.
        let local_stamp = self
            .shared_draw
            .as_ref()
            .filter(|d| d.has_local_shadow_casters())
            .map(|d| (d.local_shadow_key(), d.local_shadow_bounds()));
        let local_shared_changed = local_stamp != self.shared_local_shadow_stamp;
        if local_shared_changed && paging {
            let old_bounds = self.shared_local_shadow_stamp.and_then(|(_, b)| b);
            let new_bounds = local_stamp.and_then(|(_, b)| b);
            let offset = self.origin_offset;
            let overlaps = |center: [f32; 3], radius: f32, bounds: Option<([f32; 3], [f32; 3])>| {
                let Some((lo, hi)) = bounds else {
                    return true;
                };
                let lo_l: [f32; 3] = std::array::from_fn(|a| lo[a] - offset[a]);
                let hi_l: [f32; 3] = std::array::from_fn(|a| hi[a] - offset[a]);
                let mut d2 = 0.0f32;
                for a in 0..3 {
                    let c = center[a].clamp(lo_l[a], hi_l[a]);
                    let d = center[a] - c;
                    d2 += d * d;
                }
                let reach = radius * (1.0 + super::shadow_plan::FACE_CULL_MARGIN) + 0.25;
                d2.is_nan() || d2 <= reach * reach
            };
            for (light_idx, faces) in plan.light_faces.iter().enumerate() {
                if overlaps(faces.center, faces.radius, old_bounds)
                    || overlaps(faces.center, faces.radius, new_bounds)
                {
                    let idx = light_idx as u32;
                    if !report.dirty_atlas_tiles.contains(&idx) {
                        report.dirty_atlas_tiles.push(idx);
                    }
                }
            }
        }
        self.shared_local_shadow_stamp = local_stamp;
        self.weather.dirty = self.precip_tile_dirty(plan, &casters, unbounded, paging, |caster| {
            caster_slot
                .get(caster)
                .and_then(|&slot| shadow_ix.get(slot))
                .and_then(|&index| scene.meshes.get(draws[index].src))
                .map_or(0, |mesh| super::weather::palette_words(mesh.joints))
        });
        self.bind_shared_precip_atlas();
        let samples = if scene.quality.msaa_samples >= 4 { 4 } else { 1 };
        // Per cascade: whole-cascade redraw for meshes, and the UV union of the mesh pages
        // that will be redrawn otherwise (what the shared draw may limit itself to).
        let mesh_full: Vec<bool> = (0..cascade_count)
            .map(|i| !paging || !self.csm_valid || report.cascade_full_redraw.get(i).copied().unwrap_or(true))
            .collect();
        let mut shadow_regions = [[0.0f32; 4]; 4];
        let page_n = self.sun_pages.pages_per_axis().max(1) as f32;
        for (i, region) in shadow_regions.iter_mut().enumerate().take(cascade_count) {
            if mesh_full[i] {
                *region = [0.0, 0.0, 1.0, 1.0];
                continue;
            }
            let mut r = [1.0f32, 1.0, 0.0, 0.0];
            for page in report.dirty_pages.iter().filter(|page| page.cascade == i as u32) {
                r[0] = r[0].min(page.x as f32 / page_n);
                r[1] = r[1].min(page.y as f32 / page_n);
                r[2] = r[2].max((page.x + 1) as f32 / page_n);
                r[3] = r[3].max((page.y + 1) as f32 / page_n);
            }
            *region = if r[2] > r[0] { r } else { [0.0; 4] };
        }
        ShadowCasters {
            active_cascades,
            csm_size,
            cascade_count,
            paging,
            csm_splits,
            caster_info,
            trans_ix,
            trans_cascades,
            trans_local,
            trans_info,
            vis_shadows,
            cascade_uv_lists,
            casters,
            caster_slot,
            report,
            samples,
            cascade_plan: ShadowCascadePlan {
                cascade_vps,
                vp_count,
                mesh_full,
                shadow_regions,
                extra_full,
                extra_shadow_regions,
                extra_dirty_pages,
                extra_caster_masks,
                extra_uv,
                local_shared_changed,
            },
        }
    }

    /// Builds the frame's shadow jobs (whole cascades, dirty pages, atlas tiles) and each job's
    /// caster list (cached per page), and adds to the cache report.
    pub(super) fn build_shadow_jobs(
        &mut self,
        inputs: ShadowJobInputs<'_>,
        report: &mut ShadowCacheReport,
        shadow_cpu: &mut ShadowCpuTimings,
    ) -> ShadowJobs {
        let ShadowJobInputs {
            scene,
            plan,
            draws,
            shadow_ix,
            caster_info,
            cascade_uv,
            csm_size,
            cascade_count,
            paging,
            samples,
            vis_shadows,
            caster_slot,
            cascade_plan,
        } = inputs;
        let vps = &cascade_plan.cascade_vps[..cascade_plan.vp_count];
        let mesh_full = cascade_plan.mesh_full.as_slice();
        let extra_full = cascade_plan.extra_full.as_slice();
        let extra_dirty_pages = cascade_plan.extra_dirty_pages.as_slice();
        let extra_caster_masks = cascade_plan.extra_caster_masks.as_slice();
        let extra_uv = cascade_plan.extra_uv.as_slice();
        let local_shared_changed = cascade_plan.local_shared_changed;
        // A retained cascade whose shared geometry changed (terrain LOD under it, a new
        // node in its box) is cleared and redrawn with its meshes, so no stale depth stays.
        let shared_changed: Vec<bool> = (0..cascade_count)
            .map(|i| {
                samples == 1
                    && self.shared_draw.as_ref().is_some_and(|draw| {
                        draw.cascade_shadow_key(i as u32).is_some_and(|key| {
                            self.shared_shadow_keys[i] != Some((plan.csm.cascades[i].light_view_proj, key))
                        })
                    })
            })
            .collect();
        let span = tracing::info_span!("shadow_jobs").entered();
        let mut shadow_jobs = self.scratch.shadow_jobs.take();
        // Overlay jobs (ADR-10118), appended after every other job.
        let mut overlay_jobs = Vec::new();
        let overlay = self.caster_overlay.engaged;
        // Under a traced sun, cascades nothing reads are not drawn (ADR-2310; all kept otherwise).
        let keep_sun = self.sun_map_keep_mask(scene, &plan.csm, draws);
        // The live map's pages to rebuild per drawn cascade: the static layer's redrawn pages and
        // the overlay casters' old and new footprints. Each cascade's round touches only its own
        // state, so under the parallel shadow plan (ADR-2074) they are one pool task each.
        let mut rounds = std::mem::take(&mut self.caster_overlay.rounds);
        let mut round_count = 0;
        if overlay && scene.directional_shadows {
            for i in (0..cascade_count).filter(|&i| keep_sun & (1 << i) != 0) {
                if rounds.len() == round_count {
                    rounds.push(crate::paged_shadow::CascadeRound::default());
                }
                rounds[round_count].cascade = i;
                rounds[round_count].full = mesh_full[i] || shared_changed[i];
                round_count += 1;
            }
            let parallel = scene.quality.frame_pipelining.effective().parallel_shadow_plan
                && crate::paged_shadow::worth_a_task_per_cascade(self.caster_overlay.cpu.len());
            self.caster_overlay.cpu.set_light_vps(vps);
            self.caster_overlay.cpu.cascades_pages(
                &mut rounds[..round_count],
                &report.static_dirty_pages,
                self.sun_pages.pages_per_axis(),
                parallel,
                |cascade, caster| {
                    cascade_uv
                        .get(cascade)
                        .and_then(|uv| uv.get(caster_slot.get(caster).copied()?).copied().flatten())
                },
            );
        }
        if scene.directional_shadows {
            for i in 0..cascade_count {
                if keep_sun & (1 << i) == 0 {
                    continue;
                }
                let full = mesh_full[i] || shared_changed[i];
                if full {
                    shadow_jobs.push(ShadowJob {
                        slot: i,
                        kind: i as u8,
                        rect: [0, 0, csm_size, csm_size],
                        tile_rect: [0, 0, csm_size, csm_size],
                        page: None,
                        page_clear: false,
                        overlay: false,
                        extra_cascade: None,
                    });
                } else {
                    let jobs_before = shadow_jobs.len();
                    for page in report
                        .static_dirty_pages
                        .iter()
                        .filter(|page| page.cascade == i as u32)
                    {
                        shadow_jobs.push(ShadowJob {
                            slot: i,
                            kind: i as u8,
                            rect: crate::paged_shadow::page_texel_rect(
                                page.x,
                                page.y,
                                self.sun_pages.pages_per_axis(),
                                csm_size,
                            ),
                            tile_rect: [0, 0, csm_size, csm_size],
                            page: Some((page.x, page.y)),
                            page_clear: true,
                            overlay: false,
                            extra_cascade: None,
                        });
                    }
                    if shadow_jobs.len() == jobs_before {
                        report.cascades_skipped += 1;
                    }
                }
                if let Some(round) = rounds[..round_count].iter().find(|round| round.cascade == i) {
                    let pages_per_axis = self.sun_pages.pages_per_axis();
                    let (whole, overlay_pages) = (round.whole, &round.pages);
                    if whole {
                        overlay_jobs.push(ShadowJob {
                            slot: i,
                            kind: i as u8,
                            rect: [0, 0, csm_size, csm_size],
                            tile_rect: [0, 0, csm_size, csm_size],
                            page: None,
                            page_clear: false,
                            overlay: true,
                            extra_cascade: None,
                        });
                    }
                    for &(x, y) in overlay_pages {
                        overlay_jobs.push(ShadowJob {
                            slot: i,
                            kind: i as u8,
                            rect: crate::paged_shadow::page_texel_rect(x, y, pages_per_axis, csm_size),
                            tile_rect: [0, 0, csm_size, csm_size],
                            page: Some((x, y)),
                            page_clear: false,
                            overlay: true,
                            extra_cascade: None,
                        });
                        report.overlay_pages.push(crate::paged_shadow::PageId {
                            cascade: i as u32,
                            x,
                            y,
                        });
                    }
                    report.overlay_jobs[i.min(3)] = u32::from(whole) + overlay_pages.len() as u32;
                }
            }
        }
        self.caster_overlay.rounds = rounds;
        // The live map's changed pages: the static layer's and the overlay's.
        if !report.overlay_pages.is_empty() {
            report.dirty_pages.extend_from_slice(&report.overlay_pages);
            report.dirty_pages.sort();
            report.dirty_pages.dedup();
        }
        // Paging off, or a cache that was just created, clears the whole atlas.
        // A warm cache redraws only the tiles the CPU report marked dirty.
        let atlas_full = !plan.tiles.is_empty() && (!paging || !self.atlas_valid);
        if atlas_full {
            // The occlusion tile keeps its depth between frames on unpaged frames too: it stays
            // out of the job list while its key holds, and the other tiles clear only themselves.
            let keep_precip = plan.precip_tile.filter(|_| !self.weather.dirty);
            for (i, tile) in plan.tiles.iter().enumerate() {
                if Some(i) == keep_precip {
                    continue;
                }
                let extra_cascade = plan
                    .extra_tile_meta
                    .iter()
                    .position(|&(tile_idx, _, _)| tile_idx == i)
                    .map(|k| k as u8);
                let tile_rect = [tile.x, tile.y, tile.size, tile.size];
                if let Some(k) = extra_cascade {
                    report.extra_cascades_drawn += 1;
                    if let Some(slot) = self.extra_tile_rects.get_mut(usize::from(k)) {
                        *slot = Some(tile_rect);
                    }
                }
                shadow_jobs.push(ShadowJob {
                    slot: cascade_count + i,
                    kind: 4,
                    rect: tile_rect,
                    tile_rect,
                    page: None,
                    page_clear: plan.precip_tile.is_some(),
                    overlay: false,
                    extra_cascade,
                });
            }
            report.atlas_tiles_drawn = (plan.tiles.len() - usize::from(keep_precip.is_some())) as u32;
            report.near_sun_tile_drawn = plan.near_tile.is_some();
        } else if paging && !plan.tiles.is_empty() {
            if let Some(index) = plan.precip_tile.filter(|_| self.weather.dirty) {
                let tile = &plan.tiles[index];
                let tile_rect = [tile.x, tile.y, tile.size, tile.size];
                shadow_jobs.push(ShadowJob {
                    slot: cascade_count + index,
                    kind: 4,
                    rect: tile_rect,
                    tile_rect,
                    page: None,
                    page_clear: true,
                    overlay: false,
                    extra_cascade: None,
                });
                report.atlas_tiles_drawn += 1;
            }
            // The near sun tile follows cascade 0: redrawn when its matrix moved (a camera step
            // over one of its texels), when cascade 0 has a dirty page (a caster moved, which
            // covers every caster over the near receivers), or when it held nothing valid.
            if let Some(near_index) = plan.near_tile.filter(|_| keep_sun & 1 != 0) {
                let tile = &plan.tiles[near_index];
                let cascade0_dirty = mesh_full.first().copied().unwrap_or(true)
                    || shared_changed.first().copied().unwrap_or(false)
                    || report.dirty_pages.iter().any(|page| page.cascade == 0);
                if cascade0_dirty || self.near_tile_vp != Some(tile.gpu.view_proj) {
                    report.near_sun_tile_drawn = true;
                    let tile_rect = [tile.x, tile.y, tile.size, tile.size];
                    shadow_jobs.push(ShadowJob {
                        slot: cascade_count + near_index,
                        kind: 4,
                        rect: tile_rect,
                        tile_rect,
                        page: None,
                        page_clear: true,
                        overlay: false,
                        extra_cascade: None,
                    });
                    report.atlas_tiles_drawn += 1;
                }
            }
            // Extra directional light cascades (ADR-10214, ADR-16567): cached per page in the
            // atlas. Unchanged cascades skip redraw; a moving caster redraws only its dirty pages.
            let extra_pages_axis = self.extra_pages.pages_per_axis().max(1);
            for (k, &(tile_index, _, _)) in plan
                .extra_tile_meta
                .iter()
                .enumerate()
                .take(crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES)
            {
                let tile = &plan.tiles[tile_index];
                let tile_rect = [tile.x, tile.y, tile.size, tile.size];
                let shared_changed_k = samples == 1
                    && self.shared_draw.as_ref().is_some_and(|draw| {
                        draw.extra_cascade_shadow_key(k as u32).is_some_and(|key| {
                            self.shared_extra_shadow_keys[k] != Some((tile.gpu.view_proj, key))
                        })
                    });
                let full_k = extra_full.get(k).copied().unwrap_or(true) || shared_changed_k;
                if full_k {
                    shadow_jobs.push(ShadowJob {
                        slot: cascade_count + tile_index,
                        kind: 4,
                        rect: tile_rect,
                        tile_rect,
                        page: None,
                        page_clear: true,
                        overlay: false,
                        extra_cascade: Some(k as u8),
                    });
                    report.extra_cascades_drawn += 1;
                    report.atlas_tiles_drawn += 1;
                } else {
                    let jobs_before = shadow_jobs.len();
                    for page in extra_dirty_pages.iter().filter(|page| page.cascade == k as u32) {
                        let [px0, py0, pw, ph] =
                            crate::paged_shadow::page_texel_rect(page.x, page.y, extra_pages_axis, tile.size);
                        shadow_jobs.push(ShadowJob {
                            slot: cascade_count + tile_index,
                            kind: 4,
                            rect: [tile.x + px0, tile.y + py0, pw, ph],
                            tile_rect,
                            page: Some((page.x, page.y)),
                            page_clear: true,
                            overlay: false,
                            extra_cascade: Some(k as u8),
                        });
                        report.extra_dirty_pages.push(*page);
                    }
                    if shadow_jobs.len() == jobs_before {
                        report.extra_cascades_skipped += 1;
                    } else {
                        report.extra_cascades_drawn += 1;
                        report.atlas_tiles_drawn += 1;
                    }
                }
                self.extra_tile_rects[k] = Some(tile_rect);
            }
            if report.dirty_atlas_tiles.is_empty() {
                report.atlas_skipped = true;
            } else {
                for &index in &report.dirty_atlas_tiles {
                    // The cache names dirty lights; a light is its tiles (a point light's six
                    // faces). Only the faces a moved box reaches are redrawn (ADR-7986). A plan
                    // that names no light tiles keeps the index as a tile index.
                    let tiles = match plan.light_faces.get(index as usize) {
                        Some(faces) => faces.tiles.clone(),
                        None => index as usize..index as usize + 1,
                    };
                    let named = plan.light_faces.get(index as usize).is_some();
                    for tile_index in tiles {
                        let Some(tile) = plan.tiles.get(tile_index) else {
                            continue;
                        };
                        let view_proj = tile.gpu.view_proj;
                        if named
                            && !local_shared_changed
                            && !self
                                .atlas_tiles
                                .face_dirty(index as usize, |aabb, center, radius| {
                                    super::shadow_plan::face_sees_caster(
                                        Some(aabb),
                                        center,
                                        radius,
                                        &view_proj,
                                    )
                                })
                        {
                            report.atlas_faces_kept += 1;
                            continue;
                        }
                        let tile_rect = [tile.x, tile.y, tile.size, tile.size];
                        shadow_jobs.push(ShadowJob {
                            slot: cascade_count + tile_index,
                            kind: 4,
                            rect: tile_rect,
                            tile_rect,
                            page: None,
                            page_clear: true,
                            overlay: false,
                            extra_cascade: None,
                        });
                        report.atlas_tiles_drawn += 1;
                    }
                }
            }
        }
        // Caster list per shadow job: a sun job draws the casters whose cascade mask includes
        // its cascade and whose light-space footprint touches the job's page (or the cascade);
        // a local-light tile that is not the near sun tile or the precipitation tile draws every
        // non-clustered caster, and those tiles share one list. Geometry outside a page is
        // scissored anyway, so the lists change cost, not pixels. Lists are cached until the
        // caster set, the cluster flags or a cascade matrix changes — a held camera rebuilds none.
        if let Some(near_index) = plan.near_tile {
            self.near_tile_vp = Some(plan.tiles[near_index].gpu.view_proj);
        }
        let near_slot = plan.near_tile.map(|index| cascade_count + index);
        let precip_slot = plan.precip_tile.map(|index| cascade_count + index);
        // The near tile's square in cascade 0's shadow UV (`plan.near_sphere` through cascade 0's
        // matrix, half-size = tile radius / cascade-0 radius / 2), for its caster list.
        let near_rect_c0 = match (plan.near_sphere, plan.csm.cascades.first()) {
            (Some((centre, radius)), Some(c0)) => {
                let m = regia_core::glam::Mat4::from_cols_array_2d(&c0.light_view_proj);
                let clip = m * regia_core::glam::Vec3::from_array(centre).extend(1.0);
                let uv = [clip.x * 0.5 + 0.5, 0.5 - clip.y * 0.5];
                let c0_radius = (c0.bias[0] * csm_size as f32 * 0.5).max(1e-3);
                let half = radius / c0_radius * 0.5 + 1e-3;
                ([uv[0] - half, uv[1] - half], [uv[0] + half, uv[1] + half])
            }
            _ => ([0.0, 0.0], [1.0, 1.0]),
        };
        drop(span);
        let caster_span = tracing::info_span!("shadow_caster_lists").entered();
        let caster_lists_started = std::time::Instant::now();
        let pages_per_axis = self.sun_pages.pages_per_axis().max(1) as f32;
        // Light view-projection per cascade, for the cache key. The eager `cascade_uv` built
        // above already holds each caster's footprint per cascade, so the per-page lists only
        // filter it against the page (they are cached and rebuilt when the caster set or a
        // cascade matrix changes — a held camera rebuilds none).
        // A caster drawn as clusters this frame stays out of the lists. Masked draws keep their
        // forward shadow draws, which alpha-test (ADR-3915).
        let clustered = |index: usize| vis_shadows && draws[index].vis && !draws[index].vis_masked;
        // The overlay's casters (by `caster_info` slot, and by draw) stay out of the static
        // layer's page lists and draw only in the overlay jobs (ADR-10118).
        let mut overlay_slots = Vec::new();
        let mut overlay_draw = Vec::new();
        if overlay {
            overlay_draw.resize(draws.len(), false);
            for (i, &flag) in self.caster_overlay.cpu.flags().iter().enumerate() {
                if let Some(&slot) = caster_slot.get(i).filter(|_| flag)
                    && let Some(&index) = shadow_ix.get(slot)
                {
                    overlay_slots.push(slot);
                    overlay_draw[index] = true;
                }
            }
        }
        let static_only =
            |index: usize| clustered(index) || overlay_draw.get(index).copied().unwrap_or(false);
        if self
            .caster_list_cache
            .stale(shadow_ix, caster_info, vps, static_only)
        {
            self.caster_list_cache
                .reset(shadow_ix, caster_info, vps, static_only);
        }
        let mut rebuilt = 0u32;
        // Shared lists: a cached page's list is handed out without a copy.
        shadow_jobs.append(&mut overlay_jobs);
        let mut overlay_bins = self.scratch.overlay_bins.take();
        let job_casters: Vec<std::sync::Arc<[usize]>> = shadow_jobs
            .iter()
            .map(|job| -> std::sync::Arc<[usize]> {
                if job.overlay {
                    // The overlay casters over the rebuilt page (or the whole cascade). Few, and
                    // they move: built every frame, not cached.
                    let k = usize::from(job.kind);
                    let mut casters = overlay_slots
                        .iter()
                        .filter(|&&slot| caster_info[slot].1 & (1u8 << k.min(7)) != 0)
                        .map(|&slot| (shadow_ix[slot], cascade_uv.get(k).and_then(|uv| uv[slot])));
                    let Some((x, y)) = job.page else {
                        return casters
                            .filter(|(_, uv)| {
                                uv.is_none_or(|(min, max)| {
                                    max[0] >= 0.0 && min[0] <= 1.0 && max[1] >= 0.0 && min[1] <= 1.0
                                })
                            })
                            .map(|(index, _)| index)
                            .collect();
                    };
                    // A cascade's page jobs follow each other: one walk over its casters
                    // serves them all.
                    if overlay_bins.cascade() != Some(k) {
                        overlay_bins.fill(k, pages_per_axis as u32, &mut casters);
                    }
                    return overlay_bins.page(x, y).into();
                }
                if job.kind >= 4 && Some(job.slot) == near_slot {
                    // The near sun tile draws the sun casters that reach cascade 0 and whose
                    // cascade-0 footprint (already projected, `cascade_uv`) touches the tile's
                    // square there: both views share the sun's basis, so the tile is a square of
                    // cascade 0's map around its centre. One list for the rectangle; a moved
                    // rectangle builds it again.
                    let (lo, hi) = near_rect_c0;
                    let same = self.caster_list_cache.near_rect == Some(near_rect_c0);
                    self.caster_list_cache.near_rect = Some(near_rect_c0);
                    return cached_caster_list(
                        &mut self.caster_list_cache,
                        NEAR_CASTER_KEY,
                        same,
                        &mut rebuilt,
                        || {
                            shadow_ix
                                .iter()
                                .enumerate()
                                .filter(|&(i, &index)| {
                                    if clustered(index) {
                                        return false;
                                    }
                                    if caster_info[i].1 & 1 == 0 {
                                        return false;
                                    }
                                    match cascade_uv.first().and_then(|uv| uv[i]) {
                                        Some((min, max)) => {
                                            max[0] >= lo[0]
                                                && min[0] <= hi[0]
                                                && max[1] >= lo[1]
                                                && min[1] <= hi[1]
                                        }
                                        None => true,
                                    }
                                })
                                .map(|(_, &index)| index)
                                .collect()
                        },
                    );
                }
                if job.kind >= 4 && Some(job.slot) == precip_slot {
                    // The occlusion tile draws the casters over its square. One list for this
                    // precipitation view.
                    let same = self.caster_list_cache.precip_plan == plan.precip_plan;
                    self.caster_list_cache.precip_plan = plan.precip_plan;
                    return cached_caster_list(
                        &mut self.caster_list_cache,
                        PRECIP_CASTER_KEY,
                        same,
                        &mut rebuilt,
                        || {
                            shadow_ix
                                .iter()
                                .enumerate()
                                .filter(|&(i, &index)| {
                                    !clustered(index)
                                        && match (caster_info[i].0, plan.precip_plan) {
                                            (Some(aabb), Some(view)) => {
                                                weather::caster_touches_tile(&aabb, &view)
                                            }
                                            _ => true,
                                        }
                                })
                                .map(|(_, &index)| index)
                                .collect()
                        },
                    );
                }
                if job.kind >= 4
                    && let Some(tile_index) = job.slot.checked_sub(cascade_count)
                    && let Some(faces) = plan
                        .light_faces
                        .iter()
                        .find(|faces| faces.tiles.contains(&tile_index))
                    && let Some(tile) = plan.tiles.get(tile_index)
                {
                    // A light's face draws the non-cluster casters that reach the light's sphere
                    // and are not wholly outside the face's side planes (ADR-7986): the others
                    // are clipped by the rasteriser in that face anyway. Cached per tile until
                    // the caster set or the face changes.
                    let stamp = super::shadow_plan::FaceStamp {
                        view_proj: tile.gpu.view_proj,
                        center: faces.center,
                        radius: faces.radius,
                    };
                    if let Some((kept, list)) = self.caster_list_cache.faces.get(&tile_index)
                        && *kept == stamp
                    {
                        return std::sync::Arc::clone(list);
                    }
                    rebuilt += 1;
                    let list: std::sync::Arc<[usize]> = shadow_ix
                        .iter()
                        .enumerate()
                        .filter(|&(i, &index)| {
                            !clustered(index)
                                && super::shadow_plan::face_sees_caster(
                                    caster_info.get(i).and_then(|info| info.0),
                                    faces.center,
                                    faces.radius,
                                    &tile.gpu.view_proj,
                                )
                        })
                        .map(|(_, &index)| index)
                        .collect();
                    self.caster_list_cache
                        .faces
                        .insert(tile_index, (stamp, std::sync::Arc::clone(&list)));
                    return list;
                }
                if job.kind >= 4
                    && let Some(extra_k) = job.extra_cascade
                {
                    let k = usize::from(extra_k);
                    let extra_pages_f = self.extra_pages.pages_per_axis().max(1) as f32;
                    let (u0, v0, u1, v1) = match job.page {
                        Some((x, y)) => (
                            x as f32 / extra_pages_f,
                            y as f32 / extra_pages_f,
                            (x + 1) as f32 / extra_pages_f,
                            (y + 1) as f32 / extra_pages_f,
                        ),
                        None => (0.0, 0.0, 1.0, 1.0),
                    };
                    rebuilt += 1;
                    return shadow_ix
                        .iter()
                        .enumerate()
                        .filter(|&(i, &index)| {
                            if clustered(index) {
                                return false;
                            }
                            if extra_caster_masks
                                .get(i)
                                .is_some_and(|&mask| mask & (1u8 << k.min(7)) == 0)
                            {
                                return false;
                            }
                            match extra_uv.get(k).and_then(|uv| uv.get(i).copied().flatten()) {
                                Some((min, max)) => {
                                    max[0] >= u0 && min[0] <= u1 && max[1] >= v0 && min[1] <= v1
                                }
                                None => true,
                            }
                        })
                        .map(|(_, &index)| index)
                        .collect();
                }
                if job.kind >= 4 {
                    // Every local-light tile the plan names no light for draws the same
                    // non-cluster casters. One `Arc` is handed to all of them.
                    return cached_caster_list(
                        &mut self.caster_list_cache,
                        LOCAL_CASTER_KEY,
                        true,
                        &mut rebuilt,
                        || {
                            shadow_ix
                                .iter()
                                .copied()
                                .filter(|&index| !clustered(index))
                                .collect()
                        },
                    );
                }
                let k = usize::from(job.kind);
                let key = (k as u32, job.page);
                if let Some(list) = self.caster_list_cache.lists.get(&key) {
                    return std::sync::Arc::clone(list);
                }
                rebuilt += 1;
                let (u0, v0, u1, v1) = match job.page {
                    Some((x, y)) => (
                        x as f32 / pages_per_axis,
                        y as f32 / pages_per_axis,
                        (x + 1) as f32 / pages_per_axis,
                        (y + 1) as f32 / pages_per_axis,
                    ),
                    None => (0.0, 0.0, 1.0, 1.0),
                };
                let list: std::sync::Arc<[usize]> = shadow_ix
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| {
                        if static_only(shadow_ix[*i]) {
                            return false;
                        }
                        let (_, mask) = caster_info[*i];
                        if mask & (1u8 << k.min(7)) == 0 {
                            return false;
                        }
                        match cascade_uv.get(k).and_then(|uv| uv[*i]) {
                            Some((min, max)) => max[0] >= u0 && min[0] <= u1 && max[1] >= v0 && min[1] <= v1,
                            None => true,
                        }
                    })
                    .map(|(_, &index)| index)
                    .collect();
                self.caster_list_cache
                    .lists
                    .insert(key, std::sync::Arc::clone(&list));
                list
            })
            .collect();
        self.scratch.overlay_bins.give(overlay_bins);
        report.caster_lists_rebuilt = rebuilt;
        for (job, list) in shadow_jobs.iter().zip(&job_casters) {
            let kind = usize::from(job.kind);
            if let Some(draws) = report.sun_caster_draws.get_mut(kind) {
                *draws += list.len() as u32;
            }
            let split = if job.overlay {
                &mut report.sun_overlay_caster_draws
            } else {
                &mut report.sun_static_caster_draws
            };
            if let Some(draws) = split.get_mut(kind) {
                *draws += list.len() as u32;
            }
        }
        report.atlas_caster_draws = shadow_jobs
            .iter()
            .zip(&job_casters)
            .filter(|(job, _)| job.kind >= 4)
            .map(|(_, list)| list.len() as u32)
            .sum();
        // Exit the caster span here: left to the end of the function it stays entered, and
        // every later phase and pass (and `submit`) nests under `shadow_plan` in a profile.
        drop(caster_span);
        shadow_cpu.caster_lists_ms = caster_lists_started.elapsed().as_secs_f32() * 1000.0;
        ShadowJobs {
            shadow_jobs,
            job_casters,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LOCAL_CASTER_KEY, NEAR_CASTER_KEY, PRECIP_CASTER_KEY, cached_caster_list};
    use crate::frame::shadow_plan::CasterListCache;

    /// Six local-light tiles (one point light) share one caster list. A second pass with the
    /// same casters builds none. A changed near-tile rectangle builds that list again.
    #[test]
    fn local_tiles_share_one_caster_list() {
        let casters: std::sync::Arc<[usize]> = std::sync::Arc::from([3usize, 1, 4]);
        let mut cache = CasterListCache::default();
        let mut rebuilt = 0u32;
        let mut tiles = Vec::new();
        for _ in 0..6 {
            tiles.push(cached_caster_list(
                &mut cache,
                LOCAL_CASTER_KEY,
                true,
                &mut rebuilt,
                || std::sync::Arc::clone(&casters),
            ));
        }
        assert_eq!(rebuilt, 1, "six tiles built {rebuilt} lists");
        for tile in &tiles {
            assert!(std::sync::Arc::ptr_eq(&tiles[0], tile));
            assert_eq!(&tile[..], &[3, 1, 4]);
        }
        let mut second = 0u32;
        let again = cached_caster_list(&mut cache, LOCAL_CASTER_KEY, true, &mut second, || {
            panic!("a second pass built the local list");
        });
        assert_eq!(second, 0);
        assert!(std::sync::Arc::ptr_eq(&tiles[0], &again));

        let mut near_builds = 0u32;
        let near = cached_caster_list(&mut cache, NEAR_CASTER_KEY, true, &mut near_builds, || {
            std::sync::Arc::from([9usize])
        });
        let near_again = cached_caster_list(&mut cache, NEAR_CASTER_KEY, true, &mut near_builds, || {
            panic!("the same near rectangle built the list");
        });
        assert!(std::sync::Arc::ptr_eq(&near, &near_again));
        assert_eq!(near_builds, 1);
        let moved = cached_caster_list(&mut cache, NEAR_CASTER_KEY, false, &mut near_builds, || {
            std::sync::Arc::from([8usize])
        });
        assert_eq!(near_builds, 2, "a moved near rectangle must build once more");
        assert!(!std::sync::Arc::ptr_eq(&near, &moved));
        assert_eq!(&moved[..], &[8]);

        assert_ne!(LOCAL_CASTER_KEY, NEAR_CASTER_KEY);
        assert_ne!(LOCAL_CASTER_KEY, PRECIP_CASTER_KEY);
        assert_ne!(NEAR_CASTER_KEY, PRECIP_CASTER_KEY);
        for cascade in 0..4u32 {
            assert_ne!(LOCAL_CASTER_KEY.0, cascade);
            assert_ne!(NEAR_CASTER_KEY.0, cascade);
            assert_ne!(PRECIP_CASTER_KEY.0, cascade);
        }
    }
}

#[cfg(test)]
mod audfix_tests {
    use super::admit_dynamic_shadow_box;

    #[test]
    fn audfix_non_finite_sway_box_is_not_admitted() {
        assert!(
            admit_dynamic_shadow_box(1, [f32::NAN; 3], [1.0; 3], 0b1).is_none(),
            "a NaN sway box joined the dynamic class"
        );
        assert!(
            admit_dynamic_shadow_box(1, [-1.0; 3], [f32::INFINITY; 3], 0b1).is_none(),
            "an infinite sway box joined the dynamic class"
        );
        assert!(
            admit_dynamic_shadow_box(1, [1.0; 3], [-1.0; 3], 0b1).is_none(),
            "an inverted sway box joined the dynamic class"
        );
        let finite = admit_dynamic_shadow_box(7, [-2.0, 0.0, 0.0], [2.0, 4.0, 0.0], 0b11)
            .expect("a finite box is a dynamic caster");
        assert!(finite.dynamic);
        assert_eq!(finite.cascades, 0b11);
        assert_eq!(finite.pose.center, [0.0, 2.0, 0.0]);
        let radius = (4.0f32 + 4.0).sqrt();
        assert!((finite.pose.radius - radius).abs() < 1.0e-5);
    }
}

/// Shared atlas caster list, end to end through `build_shadow_jobs` (perfaud-render-1).
#[cfg(test)]
mod perfaud_tests {
    use super::super::gpu_types::ShadowTileGpu;
    use super::super::shadow_plan::{PlannedTile, ShadowPlan};
    use super::super::{FrameRenderer, FrameScene, ShadowCacheReport, ShadowCpuTimings};
    use super::ShadowJobInputs;

    /// Mobile High leaves sun paging off, so every local-light face is an atlas tile and each
    /// tile's caster list is the same non-clustered set. One frame builds that list once;
    /// the next frame with the same casters builds none.
    #[test]
    fn unpaged_atlas_tiles_share_one_caster_list() {
        const TILES: usize = 24;
        const CASTERS: usize = 64;
        let mut renderer = FrameRenderer::new();
        renderer.atlas_valid = false;
        let shadow_ix: Vec<usize> = (0..CASTERS).collect();
        let tiles: Vec<PlannedTile> = (0..TILES)
            .map(|i| PlannedTile {
                gpu: <ShadowTileGpu as bytemuck::Zeroable>::zeroed(),
                x: (i as u32) * 64,
                y: 0,
                size: 64,
            })
            .collect();
        let plan = ShadowPlan {
            tiles,
            light_tile: vec![-1; TILES],
            shadowed: (0..TILES).collect(),
            light_faces: Vec::new(),
            atlas_size: 2048,
            csm: bytemuck::Zeroable::zeroed(),
            near_tile: None,
            near_sphere: None,
            precip_tile: None,
            precip_plan: None,
            clock: [0.0; 4],
            clock_live: false,
            extra_dir_tiles: [None; crate::MAX_EXTRA_DIRECTIONAL],
            extra_tile_meta: Vec::new(),
        };
        let scene = FrameScene {
            width: 64,
            height: 64,
            eye: [0.0, 2.0, 8.0],
            target: [0.0, 0.0, 0.0],
            fov_y: 1.0,
            near: 0.1,
            far: 200.0,
            depth_prepass: false,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 0.0,
            ambient_lux: 0.0,
            double_sided: false,
            post: None,
            fog: crate::FogSettings::default(),
            directional: crate::DirectionalLightUniform::new([0.2, -1.0, 0.1], [1.0, 1.0, 1.0], 1.0),
            local_lights: &[],
            quality: crate::FrameQuality::default(),
            meshes: Vec::new(),
        };
        let draws: &[super::super::Draw] = &[];
        let caster_info: &[(Option<crate::paged_shadow::Aabb3>, u8)] = &[];
        let cascade_uv: &[Vec<crate::frame::scratch::Footprint>] = &[];
        let run = |renderer: &mut FrameRenderer| {
            let mut report = ShadowCacheReport::default();
            let mut shadow_cpu = ShadowCpuTimings::default();
            let jobs = renderer.build_shadow_jobs(
                ShadowJobInputs {
                    scene: &scene,
                    plan: &plan,
                    draws,
                    shadow_ix: &shadow_ix,
                    caster_info,
                    cascade_uv,
                    csm_size: 4,
                    cascade_count: 0,
                    paging: false,
                    samples: 1,
                    vis_shadows: false,
                    caster_slot: &[],
                    cascade_plan: &super::ShadowCascadePlan::default(),
                },
                &mut report,
                &mut shadow_cpu,
            );
            (jobs, report.caster_lists_rebuilt)
        };
        let (first, rebuilt) = run(&mut renderer);
        assert_eq!(first.job_casters.len(), TILES, "one job per atlas tile");
        assert_eq!(
            first.job_casters[0].as_ref(),
            shadow_ix.as_slice(),
            "an atlas tile draws every non-clustered caster"
        );
        let shared = std::sync::Arc::clone(&first.job_casters[0]);
        let distinct = first
            .job_casters
            .iter()
            .filter(|list| !std::sync::Arc::ptr_eq(list, &shared))
            .count();
        assert_eq!(
            distinct, 0,
            "built {} extra caster lists for {TILES} identical atlas tiles ({CASTERS} casters); one shared list",
            distinct
        );
        assert_eq!(rebuilt, 1, "the shared atlas list is one build");
        let (second, rebuilt_again) = run(&mut renderer);
        assert_eq!(rebuilt_again, 0, "an unchanged caster set rebuilds no atlas list");
        assert!(
            std::sync::Arc::ptr_eq(&second.job_casters[0], &shared),
            "the next frame must reuse the cached atlas list"
        );
    }
}

/// Mesh casters whose cascade mask includes each of the first `cascades` sun cascades (the
/// candidates of that cascade's caster lists; ADR-8414).
fn sun_casters_per_cascade<T>(caster_info: &[(T, u8)], cascades: usize) -> [u32; 4] {
    let mut counts = [0u32; 4];
    for (_, mask) in caster_info {
        for (c, count) in counts.iter_mut().enumerate().take(cascades) {
            *count += u32::from(mask & (1 << c) != 0);
        }
    }
    counts
}
