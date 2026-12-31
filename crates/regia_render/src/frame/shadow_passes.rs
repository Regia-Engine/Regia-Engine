// SPDX-License-Identifier: MPL-2.0
//! The shadow passes of `FrameRenderer::render_into` (ADR-1552 split by pass): sun cascades
//! first, then the local-light atlas tiles, with the visibility-buffer cluster shadows and the
//! shared draw's (terrain) shadow inside each job. Moved out of `frame.rs` unchanged. The frame
//! still borrows its pipeline sets here, so the pass takes the renderer fields it touches
//! ([`ShadowFields`]) instead of `self`.

use crate::parallel_finish::pass_cuts::SegmentedEncoder as _;

use std::collections::HashMap;

use super::shadow_plan::ShadowPlan;
use super::*;
use crate::TrackedDevice;

/// The shared draw's (terrain) last shadow stamp per cascade: view-projection and content key.
pub(super) type SharedShadowKeys = [Option<([[f32; 4]; 4], u64)>; 4];

/// The shared draw's last shadow stamp per extra directional cascade (ADR-16567).
pub(super) type SharedExtraShadowKeys =
    [Option<([[f32; 4]; 4], u64)>; crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES];

/// The frame's material-graph pipeline sets, keyed by `(code key, cull-none)`.
pub(super) type GraphSets = HashMap<(u64, bool), std::sync::Arc<crate::graph_pipelines::GraphPipelineSet>>;

/// The GPU-driven instanced passes of the frame: the instance bind group, shadow batches per
/// job, depth batches, and the `[culled, cull-none]` shadow, `[pom][cull][mask]` depth and
/// `[culled, cull-none]` alpha-tested shadow pipelines. The pom axis is geometric (`0`), flat
/// silhouette POM (`1`), and curved silhouette POM (`2`, ADR-16822); unused slots clone `0`.
pub(super) type InstancedPasses = (
    wgpu::BindGroup,
    Vec<Vec<crate::gpu_driven::InstanceBatch>>,
    Vec<crate::gpu_driven::InstanceBatch>,
    Option<[wgpu::RenderPipeline; 2]>,
    Option<[[[wgpu::RenderPipeline; 2]; 2]; 3]>,
    Option<[wgpu::RenderPipeline; 2]>,
);

/// The renderer fields the shadow passes read and write.
pub(super) struct ShadowFields<'a> {
    pub(super) tile_vp_bufs: &'a mut Vec<wgpu::Buffer>,
    pub(super) shadow_report: &'a mut ShadowCacheReport,
    pub(super) tile_vp_bytes: &'a mut Vec<Vec<u8>>,
    pub(super) shared_shadow_keys: &'a mut SharedShadowKeys,
    pub(super) shared_extra_shadow_keys: &'a mut SharedExtraShadowKeys,
    pub(super) visbuffer: &'a mut crate::visbuffer::VisBufferPass,
    pub(super) tile_vp_bgs: &'a mut Vec<wgpu::BindGroup>,
    pub(super) shared_draw: &'a mut Option<Box<dyn crate::SharedPassDraw + Send + Sync>>,
    pub(super) meshes: &'a mut crate::key_hash::KeyMap<u64, MeshEntry>,
    pub(super) materials: &'a mut crate::key_hash::KeyMap<u64, MaterialEntry>,
    pub(super) entries: &'a mut lifecycle::EntryLifecycle,
    pub(super) shared_shadow_region_draws: &'a mut u64,
    pub(super) shared_shadow_draws: &'a mut u64,
    pub(super) objects: &'a mut crate::key_hash::KeyMap<ObjectUniformKey, ObjectEntry>,
    pub(super) csm_valid: &'a mut bool,
    pub(super) belt: &'a mut crate::staging::StagingBelt,
    /// Two-phase occlusion of the casters ([`FrameRenderer::set_shadow_occlusion`]).
    pub(super) occlusion: &'a mut crate::shadow_occlusion::ShadowOcclusion,
    /// The dynamic caster overlay's static layer (ADR-10118).
    pub(super) caster_overlay: &'a mut super::caster_overlay_gpu::OverlayLayer,
}

/// What the shadow passes read from the frame.
pub(super) struct ShadowInputs<'a> {
    pub(super) scene: &'a FrameScene<'a>,
    pub(super) pipes: &'a Pipes,
    pub(super) plan: &'a ShadowPlan,
    pub(super) shadow_jobs: &'a [ShadowJob],
    pub(super) job_casters: &'a [std::sync::Arc<[usize]>],
    pub(super) draws: &'a [Draw],
    pub(super) graph_sets: &'a GraphSets,
    pub(super) instanced: &'a Option<InstancedPasses>,
    pub(super) set: &'a PipelineSet,
    pub(super) set_ds: &'a PipelineSet,
    pub(super) csm_views: &'a [wgpu::TextureView],
    pub(super) atlas_view: &'a wgpu::TextureView,
    pub(super) active_cascades: u32,
    pub(super) cascade_count: usize,
    pub(super) csm_size: u32,
    pub(super) samples: u32,
    pub(super) texture_table_group: &'a Option<wgpu::BindGroup>,
    pub(super) timer: &'a Option<(FrameStamps, f32)>,
    pub(super) trims: bool,
    pub(super) vis_shadow_drawn: bool,
    /// A render-to-texture view is drawing (only the main view culls its casters).
    pub(super) view_pass: bool,
    /// [`FrameRenderer::set_alpha_tested_shadows`] (the instance lists' grouping).
    pub(super) alpha_tested_shadows: bool,
    /// The frame graph's dispatch records the `shadow_occlusion` node this frame (ADR-5178): the
    /// graph holds it (two-phase shadow occlusion is on). When `false` phase 1 records nothing.
    pub(super) shadow_phase1: bool,
}

/// The frame's counters the shadow passes add to.
pub(super) struct ShadowCounters<'a> {
    pub(super) binds: &'a mut crate::submission::BindCounts,
    pub(super) draw_counts: &'a mut crate::frame_stats::FrameDrawCounts,
    pub(super) shadow_cpu: &'a mut ShadowCpuTimings,
    /// Kinds recorded on the compute pool this frame (0 when they recorded on the frame's encoder).
    pub(super) parallel_kinds: &'a mut u32,
}

/// Records every shadow job of the frame.
pub(super) fn record_shadow_passes(
    fields: ShadowFields<'_>,
    d: &TrackedDevice,
    encoder: &mut wgpu::CommandEncoder,
    inputs: &ShadowInputs<'_>,
    counters: ShadowCounters<'_>,
    fan_out: Option<ShadowFanOut<'_>>,
) -> Result<(), RenderError> {
    let ShadowFields {
        tile_vp_bufs,
        shadow_report,
        tile_vp_bytes,
        shared_shadow_keys,
        shared_extra_shadow_keys,
        visbuffer,
        tile_vp_bgs,
        shared_draw,
        meshes,
        materials,
        entries,
        shared_shadow_region_draws,
        shared_shadow_draws,
        objects,
        csm_valid,
        belt,
        occlusion,
        caster_overlay,
    } = fields;
    let ShadowInputs {
        scene,
        pipes,
        plan,
        shadow_jobs,
        job_casters,
        draws,
        graph_sets,
        instanced,
        set,
        set_ds,
        csm_views,
        atlas_view,
        active_cascades,
        cascade_count,
        csm_size,
        samples,
        texture_table_group,
        timer,
        trims,
        vis_shadow_drawn,
        view_pass,
        alpha_tested_shadows,
        shadow_phase1,
    } = *inputs;
    let ShadowCounters {
        binds,
        draw_counts,
        shadow_cpu,
        parallel_kinds,
    } = counters;
    *parallel_kinds = 0;
    let _span = tracing::info_span!("shadow_passes").entered();
    // A skipped cascade has no job. Leave its view-projection where the
    // last redraw put it, and skip the copy when those bytes match.
    let mut vp_for_slot = vec![None; tile_vp_bufs.len()];
    if scene.directional_shadows {
        for (i, cascade) in plan.csm.cascades.iter().take(cascade_count).enumerate() {
            if i < vp_for_slot.len() {
                vp_for_slot[i] = Some(ShadowVp {
                    light_view_proj: cascade.light_view_proj,
                    clock: plan.clock,
                    clock_live: [f32::from(plan.clock_live), 0.0, 0.0, 0.0],
                });
            }
        }
    }
    for (i, tile) in plan.tiles.iter().enumerate() {
        let slot = cascade_count + i;
        if slot < vp_for_slot.len() {
            vp_for_slot[slot] = Some(ShadowVp {
                light_view_proj: tile.gpu.view_proj,
                clock: plan.clock,
                clock_live: [f32::from(plan.clock_live), 0.0, 0.0, 0.0],
            });
        }
    }
    let mut seen = vec![false; tile_vp_bufs.len()];
    for job in shadow_jobs {
        let slot = job.slot;
        if slot >= tile_vp_bufs.len() || seen[slot] {
            continue;
        }
        seen[slot] = true;
        let Some(vp) = vp_for_slot[slot] else {
            continue;
        };
        let bytes = bytemuck::bytes_of(&vp);
        if tile_vp_bytes
            .get(slot)
            .is_some_and(|cached| cached.as_slice() == bytes)
        {
            continue;
        }
        let buf = tile_vp_bufs[slot].clone();
        belt.write(d, encoder, &buf, 0, bytes);
        if tile_vp_bytes.len() <= slot {
            tile_vp_bytes.resize(slot + 1, Vec::new());
        }
        // Reuses the slot's buffer: under a live clock every slot's bytes change every frame.
        tile_vp_bytes[slot].clear();
        tile_vp_bytes[slot].extend_from_slice(bytes);
    }
    // Two-phase occlusion of the casters (ADR-2072): each culled kind's phase 1, against the
    // pyramid its last redraw left, before any shadow pass draws.
    let two_phase_inputs = shadow_two_phase::ShadowTwoPhaseInputs {
        plan,
        shadow_jobs,
        job_casters,
        draws,
        instanced,
        meshes: &*meshes,
        csm_views,
        atlas_view,
        cascade_count,
        csm_size,
        view_pass,
        alpha_tested_shadows,
    };
    // Phase 1 is the frame graph's `shadow_occlusion` node (ADR-5178): without it the frame records
    // and creates nothing for the cull, as with the switch off. A cull that cannot make its
    // resources skips (the casters draw directly), not the frame.
    if !shadow_phase1 {
        shadow_two_phase::without_shadow_phase1(occlusion, view_pass);
    } else if let Err(err) =
        shadow_two_phase::record_shadow_phase1(occlusion, d, belt, encoder, &two_phase_inputs)
    {
        tracing::warn!(target: "regia_render", %err, "shadow occlusion skipped this frame");
        occlusion.skip(crate::ShadowOcclusionSkip::Failed);
    }
    let page_clear_pipe = pipes.page_clear.clone();
    // The dynamic caster overlay (ADR-10118): while engaged, the static passes below draw into
    // the static layer, and each cascade's overlay jobs rebuild live pages from it (hardware
    // `copy_texture_to_texture` for full-cascade copies, `shadow_overlay_blit` for partial
    // sub-rect pages since WebGPU forbids partial `Depth32Float` copies).
    // Per cascade: (static texture, static view, group reading the static layer).
    let overlay = if caster_overlay.engaged {
        caster_overlay
            .statics(csm_size, active_cascades.min(csm_views.len() as u32))
            .zip(caster_overlay.blit())
            .map(|(list, blit)| {
                let cascades: Vec<(wgpu::Texture, wgpu::TextureView, wgpu::BindGroup)> = list
                    .iter()
                    .map(|c| (c.texture.clone(), c.view.clone(), c.from_static.clone()))
                    .collect();
                (cascades, blit.clone())
            })
    } else {
        None
    };
    if let Some((cascades, _)) = &overlay
        && !caster_overlay.synced
        && *csm_valid
    {
        // The static layer takes the live map's depth via hardware DMA copy: it held every
        // caster still until now, and the static jobs below redraw pages of newly moving casters.
        let _span = tracing::info_span!("shadow_overlay_sync").entered();
        let extent = wgpu::Extent3d {
            width: csm_size,
            height: csm_size,
            depth_or_array_layers: 1,
        };
        for (i, (static_tex, _, _)) in cascades.iter().enumerate() {
            let live_tex = csm_views[i.min(csm_views.len() - 1)].texture();
            encoder.copy_texture_to_texture(live_tex.as_image_copy(), static_tex.as_image_copy(), extent);
        }
    }
    let direct = DirectCasters {
        draws,
        meshes: &*meshes,
        objects: &*objects,
        materials: &*materials,
        graph_sets,
        set,
        set_ds,
        entries: &*entries,
    };
    // Every renderer field the kinds update is written here, in kind order, before any kind
    // records: the recording below only reads, so a kind can record on another thread.
    let mut plans: Vec<KindPlan<'_>> = Vec::with_capacity(5);
    for kind in 0..5u8 {
        let batch: Vec<(usize, &ShadowJob)> = shadow_jobs
            .iter()
            .enumerate()
            .filter(|(_, job)| job.kind == kind && !job.overlay)
            .collect();
        // A cascade with no mesh jobs still has to receive the terrain.
        // A clean paged cascade loads the stored depth so mesh shadows
        // stay; the heightfield is drawn on top. A new map is cleared.
        let terrain_cascade =
            kind < 4 && (kind as u32) < active_cascades && samples == 1 && shared_draw.is_some();
        let retain_cached = batch.is_empty() && *csm_valid;
        // A retained cascade already holds this terrain when the key and
        // the cascade view-projection match the last draw into it.
        let terrain_stamp = if terrain_cascade {
            let vp = plan.csm.cascades.get(kind as usize).map(|c| c.light_view_proj);
            let key = shared_draw
                .as_ref()
                .and_then(|draw| draw.cascade_shadow_key(u32::from(kind)));
            vp.zip(key)
        } else {
            None
        };
        let terrain_clean =
            retain_cached && terrain_stamp.is_some() && shared_shadow_keys[kind as usize] == terrain_stamp;
        shadow_report.jobs_per_kind[kind as usize] = batch.len() as u32;
        // The kind's static jobs (into the static layer while the overlay is engaged). A kind
        // with none still records its overlay jobs.
        let static_pass = !(batch.is_empty() && (!terrain_cascade || terrain_clean));
        let mut pages_only = false;
        if static_pass {
            shadow_report.shadow_passes += 1;
            if terrain_cascade && shared_draw.is_some() {
                // Page jobs only (a clean cascade under moved meshes): the cleared pages
                // need the shared geometry back, the rest of the cascade already holds it.
                pages_only = !batch.is_empty()
                    && batch.iter().all(|(_, job)| job.page_clear)
                    && terrain_stamp.is_some()
                    && shared_shadow_keys[kind as usize] == terrain_stamp;
                if pages_only {
                    *shared_shadow_region_draws += 1;
                    shadow_report.shared_per_cascade[(kind as usize).min(3)] = 2;
                } else {
                    *shared_shadow_draws += 1;
                    shadow_report.shared_per_cascade[(kind as usize).min(3)] = 1;
                }
                shared_shadow_keys[kind as usize] = terrain_stamp;
            }
        }
        let overlay_jobs: Vec<(usize, &ShadowJob)> = if overlay
            .as_ref()
            .is_some_and(|(cascades, _)| cascades.get(usize::from(kind)).is_some())
        {
            shadow_jobs
                .iter()
                .enumerate()
                .filter(|(_, job)| job.kind == kind && job.overlay)
                .collect()
        } else {
            Vec::new()
        };
        if !overlay_jobs.is_empty() {
            let full_copy = overlay_jobs
                .iter()
                .any(|&(_, job)| job.rect == [0, 0, csm_size, csm_size]);
            let has_casters = overlay_jobs
                .iter()
                .any(|&(idx, _)| job_casters.get(idx).is_some_and(|list| !list.is_empty()));
            if !full_copy || has_casters {
                shadow_report.shadow_passes += 1;
            }
        }
        // The shared draw's part of the atlas: each extra directional cascade with a job this
        // frame, and the local-light tiles its casters reach (ADR-16567).
        let mut shared_extra = Vec::new();
        let mut shared_local = false;
        if kind == 4
            && samples == 1
            && static_pass
            && let Some(draw) = shared_draw.as_ref()
        {
            shared_local = draw.has_local_shadow_casters();
            for (k, &(tile_index, _, _)) in plan
                .extra_tile_meta
                .iter()
                .enumerate()
                .take(crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES)
            {
                let extra_jobs: Vec<&ShadowJob> = batch
                    .iter()
                    .filter_map(|&(_, job)| (job.extra_cascade == Some(k as u8)).then_some(job))
                    .collect();
                if extra_jobs.is_empty() {
                    continue;
                }
                let tile = &plan.tiles[tile_index];
                let stamp = draw
                    .extra_cascade_shadow_key(k as u32)
                    .map(|key| (tile.gpu.view_proj, key));
                // Page jobs only over an unchanged stamp: the cleared pages need the shared
                // geometry back, the rest of the tile already holds it.
                let region = extra_jobs.iter().all(|job| job.page.is_some())
                    && stamp.is_some()
                    && shared_extra_shadow_keys[k] == stamp;
                let tile_rect = [tile.x, tile.y, tile.size, tile.size];
                let scissor = if region {
                    let (mut x0, mut y0, mut x1, mut y1) =
                        (tile.x + tile.size, tile.y + tile.size, tile.x, tile.y);
                    for job in &extra_jobs {
                        x0 = x0.min(job.rect[0]);
                        y0 = y0.min(job.rect[1]);
                        x1 = x1.max(job.rect[0] + job.rect[2]);
                        y1 = y1.max(job.rect[1] + job.rect[3]);
                    }
                    let (x1, y1) = (x1.min(tile.x + tile.size), y1.min(tile.y + tile.size));
                    *shared_shadow_region_draws += 1;
                    shadow_report.shared_per_extra_cascade[k] = 2;
                    [x0, y0, x1.saturating_sub(x0).max(1), y1.saturating_sub(y0).max(1)]
                } else {
                    *shared_shadow_draws += 1;
                    shadow_report.shared_per_extra_cascade[k] = 1;
                    tile_rect
                };
                shared_extra_shadow_keys[k] = stamp;
                shared_extra.push(SharedExtraDraw {
                    index: k as u32,
                    tile_rect,
                    scissor,
                    region,
                });
            }
        }
        plans.push(KindPlan {
            kind,
            batch,
            static_pass,
            retain_cached,
            terrain_cascade,
            pages_only,
            shared_extra,
            shared_local,
            overlay_jobs,
        });
    }
    let cx = KindContext {
        overlay: overlay.as_ref(),
        atlas_view,
        csm_views,
        csm_size,
        samples,
        cascade_count,
        texture_table_group: texture_table_group.as_ref(),
        instanced,
        draws,
        job_casters,
        meshes: &*meshes,
        materials: &*materials,
        graph_sets,
        tile_vp_bgs: tile_vp_bgs.as_slice(),
        page_clear_pipe: &page_clear_pipe,
        set,
        direct,
        visbuffer: &*visbuffer,
        shared_draw: shared_draw.as_deref(),
        plan,
        timer,
        trims,
        vis_shadow_drawn,
        alpha_tested_shadows,
    };
    let fan_out = fan_out
        .filter(|_| fan_out_pays(&plans, job_casters) && !(0..5).any(|kind| occlusion.kind_active(kind)));
    let mut merge = |tally: KindTally| {
        binds.add(tally.binds);
        draw_counts.shadow = draw_counts.shadow.plus(tally.draws);
        shadow_cpu.encode_ms[usize::from(tally.kind)] += tally.encode_ms;
    };
    match fan_out {
        Some(fan_out) => {
            // The commands recorded so far (view-projection uploads, phase 1, the overlay sync)
            // submit first; each kind's own command buffer follows in kind order, so the queue
            // runs the same commands in the same order as one encoder would.
            fan_out.workers.cut_or_finish(d, encoder, fan_out.segments);
            let device: &wgpu::Device = d;
            let (cx, plans) = (&cx, &plans);
            let recorded: Vec<(wgpu::CommandBuffer, KindTally)> = regia_core::tasks::scope(|scope| {
                for kind_plan in plans.iter().filter(|kind_plan| kind_plan.records(timer)) {
                    scope.spawn(async move {
                        let mut kind_encoder =
                            device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("shadow kind segment"),
                            });
                        let tally = record_kind(&mut kind_encoder, cx, kind_plan, None, false);
                        let _finish = tracing::info_span!("finish_segment").entered();
                        (kind_encoder.finish(), tally)
                    });
                }
            });
            *parallel_kinds = recorded.len() as u32;
            // Breadcrumbs go on the recording thread's list, which only the frame thread's
            // submit drains: the kinds' markers are written here, in the order the GPU runs them.
            for kind_plan in plans {
                if kind_plan.static_pass {
                    drop(crate::breadcrumbs::frame_pass("shadow_cascades"));
                }
                if !kind_plan.overlay_jobs.is_empty() {
                    drop(crate::breadcrumbs::frame_pass("shadow_overlay"));
                }
            }
            for (buffer, tally) in recorded {
                fan_out.segments.push_finished(buffer);
                merge(tally);
            }
        }
        None => {
            for kind_plan in &plans {
                merge(record_kind(encoder, &cx, kind_plan, Some(&mut *occlusion), true));
            }
        }
    }
    // The static layer holds the live map's static depth only while the passes draw into it.
    caster_overlay.synced = overlay.is_some();
    shadow_two_phase::note_shadow_history(occlusion, &two_phase_inputs);
    Ok(())
}

/// Whether the frame's shadow kinds are worth recording in parallel: at least two kinds draw and
/// they hold at least [`crate::PARALLEL_ENCODE_MIN_CASTERS`] casters between them.
fn fan_out_pays(plans: &[KindPlan<'_>], job_casters: &[std::sync::Arc<[usize]>]) -> bool {
    let busy = plans
        .iter()
        .filter(|kind_plan| kind_plan.static_pass || !kind_plan.overlay_jobs.is_empty())
        .count();
    if busy < 2 {
        return false;
    }
    let casters: usize = plans
        .iter()
        .flat_map(|kind_plan| kind_plan.batch.iter().chain(&kind_plan.overlay_jobs))
        .map(|(job_index, _)| job_casters.get(*job_index).map_or(0, |list| list.len()))
        .sum();
    casters >= crate::PARALLEL_ENCODE_MIN_CASTERS
}

/// The frame's encoder segments, handed to [`record_shadow_passes`] when its kinds may record
/// on the compute pool (`RenderProfile::parallel_encode`).
pub(super) struct ShadowFanOut<'a> {
    /// The frame's finish workers (they cut the frame's encoder before the kinds).
    pub(super) workers: &'a mut crate::parallel_finish::FinishWorkers,
    /// The frame's segments: each kind's command buffer is queued here in kind order.
    pub(super) segments: &'a mut crate::parallel_finish::Segments,
}

impl<'a> ShadowFanOut<'a> {
    /// The fan-out when `parallel_encode` is on, with each kind on its own encoder on the
    /// compute pool (ADR-16074). Off under a pass budget (its scope follows the frame's encoder)
    /// and while a capture logs the frame's draws (the log is per thread).
    pub(super) fn when_enabled(
        parallel_encode: bool,
        workers: &'a mut crate::parallel_finish::FinishWorkers,
        segments: &'a mut crate::parallel_finish::Segments,
    ) -> Option<Self> {
        (parallel_encode
            && !crate::parallel_finish::pass_cuts::enabled()
            && !crate::frame_stats::draw_log_open())
        .then_some(Self { workers, segments })
    }
}

/// The shared draw into one extra directional cascade's atlas tile.
struct SharedExtraDraw {
    /// Flat index of the extra cascade.
    index: u32,
    /// The cascade's whole tile (x, y, width, height): the viewport.
    tile_rect: [u32; 4],
    /// The part of the tile that redraws.
    scissor: [u32; 4],
    /// Only the region of the cleared pages redraws.
    region: bool,
}

/// One shadow kind's passes (a sun cascade, or the local-light atlas at kind 4), decided before
/// any kind records.
struct KindPlan<'b> {
    kind: u8,
    /// The kind's static jobs with their job index.
    batch: Vec<(usize, &'b ShadowJob)>,
    /// The static pass records (jobs, or a terrain cascade whose stored terrain is stale).
    static_pass: bool,
    /// The kind has no jobs and its map is valid: the static pass loads the stored depth.
    retain_cached: bool,
    /// The shared draw's terrain draws into this cascade.
    terrain_cascade: bool,
    /// The terrain redraws only the region of the cleared pages.
    pages_only: bool,
    /// The shared draw's extra directional cascades (the atlas kind only).
    shared_extra: Vec<SharedExtraDraw>,
    /// The shared draw casts into the local-light tiles (the atlas kind only).
    shared_local: bool,
    /// The kind's overlay jobs with their job index (ADR-10118).
    overlay_jobs: Vec<(usize, &'b ShadowJob)>,
}

impl KindPlan<'_> {
    /// The kind records a command: a pass, or the timer's stamp for the kind.
    fn records(&self, timer: &Option<(FrameStamps, f32)>) -> bool {
        self.static_pass || !self.overlay_jobs.is_empty() || timer.is_some()
    }
}

/// Per cascade: (static view, group reading the static layer, group reading the live map), and
/// the overlay blit pipeline.
type OverlayTargets = (
    Vec<(wgpu::Texture, wgpu::TextureView, wgpu::BindGroup)>,
    wgpu::RenderPipeline,
);

/// What a kind's passes read: shared by every kind, on whichever thread records it.
struct KindContext<'a> {
    /// Per cascade: (static texture, static view, group reading the static layer),
    /// and the overlay blit pipeline, while the dynamic caster overlay is engaged.
    overlay: Option<&'a OverlayTargets>,
    atlas_view: &'a wgpu::TextureView,
    csm_views: &'a [wgpu::TextureView],
    csm_size: u32,
    samples: u32,
    cascade_count: usize,
    texture_table_group: Option<&'a wgpu::BindGroup>,
    instanced: &'a Option<InstancedPasses>,
    draws: &'a [Draw],
    job_casters: &'a [std::sync::Arc<[usize]>],
    meshes: &'a crate::key_hash::KeyMap<u64, MeshEntry>,
    materials: &'a crate::key_hash::KeyMap<u64, MaterialEntry>,
    graph_sets: &'a GraphSets,
    tile_vp_bgs: &'a [wgpu::BindGroup],
    page_clear_pipe: &'a wgpu::RenderPipeline,
    set: &'a PipelineSet,
    direct: DirectCasters<'a>,
    visbuffer: &'a crate::visbuffer::VisBufferPass,
    shared_draw: Option<&'a (dyn crate::SharedPassDraw + Send + Sync)>,
    plan: &'a ShadowPlan,
    timer: &'a Option<(FrameStamps, f32)>,
    trims: bool,
    vis_shadow_drawn: bool,
    alpha_tested_shadows: bool,
}

/// What one kind's passes counted, added to the frame's counters in kind order.
#[derive(Clone, Copy)]
struct KindTally {
    kind: u8,
    binds: crate::submission::BindCounts,
    draws: crate::frame_stats::PassDrawCounts,
    /// CPU time of the kind's static pass (ms).
    encode_ms: f32,
}

/// Records one kind's passes into `encoder`: the kind's timer stamp, its static pass (with the
/// terrain and the precipitation tile), phase 2 of a kind culled in two phases (only with
/// `occlusion`), then its overlay jobs. `crumbs` opens the passes' breadcrumbs on this thread
/// (the frame thread writes them itself for kinds recorded on tasks).
fn record_kind(
    encoder: &mut wgpu::CommandEncoder,
    cx: &KindContext<'_>,
    kind_plan: &KindPlan<'_>,
    occlusion: Option<&mut crate::shadow_occlusion::ShadowOcclusion>,
    crumbs: bool,
) -> KindTally {
    let KindContext {
        overlay,
        atlas_view,
        csm_views,
        csm_size,
        samples,
        cascade_count,
        texture_table_group,
        instanced,
        draws,
        job_casters,
        meshes,
        materials,
        graph_sets,
        tile_vp_bgs,
        page_clear_pipe,
        set,
        ref direct,
        visbuffer,
        shared_draw,
        plan,
        timer,
        trims,
        vis_shadow_drawn,
        alpha_tested_shadows,
    } = *cx;
    let KindPlan {
        kind,
        ref batch,
        static_pass,
        retain_cached,
        terrain_cascade,
        pages_only,
        ref shared_extra,
        shared_local,
        ref overlay_jobs,
    } = *kind_plan;
    let mut out = KindTally {
        kind,
        binds: crate::submission::BindCounts::default(),
        draws: crate::frame_stats::PassDrawCounts::default(),
        encode_ms: 0.0,
    };
    // Per-cascade CPU cost in a profile (`render_into>encode>shadow_passes>…`).
    let _kind_span = match kind {
        0 => tracing::info_span!("shadow_cascade0"),
        1 => tracing::info_span!("shadow_cascade1"),
        2 => tracing::info_span!("shadow_cascade2"),
        3 => tracing::info_span!("shadow_cascade3"),
        _ => tracing::info_span!("shadow_atlas"),
    }
    .entered();
    if let Some((set, _)) = timer {
        set.write(encoder, SHADOW_KIND_QUERY_BASE + u32::from(kind));
    }
    let mut encode_ms = 0.0f32;
    if static_pass {
        // Only recorded passes count: a skipped cascade stays at 0.
        let _time = AddElapsedMs(&mut encode_ms, std::time::Instant::now());
        let partial = batch.iter().any(|(_, job)| job.page_clear);
        let static_view = overlay
            .and_then(|(cascades, _)| cascades.get(usize::from(kind)))
            .map(|(_, view, _)| view);
        let view = if kind == 4 {
            atlas_view
        } else if let Some(view) = static_view {
            view
        } else {
            &csm_views[(kind as usize).min(csm_views.len() - 1)]
        };
        let _crumb = crumbs.then(|| crate::breadcrumbs::frame_pass("shadow_cascades"));
        let mut pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("shadow"),
            color_attachments: &[],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view,
                depth_ops: Some(wgpu::Operations {
                    load: if partial || retain_cached {
                        wgpu::LoadOp::Load
                    } else {
                        wgpu::LoadOp::Clear(1.0)
                    },
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            ..Default::default()
        });
        let (shadow_target_name, shadow_targets) = shadow_target(kind, static_view.is_some());
        let mut tally = crate::frame_stats::DrawTally::with_texture_table(texture_table_group)
            .recording_targets("shadows", "shadow", shadow_target_name, shadow_targets);
        let instanced_shadow = instanced.as_ref().and_then(|inst| {
            inst.3
                .as_ref()
                .map(|pipe| (pipe, &inst.0, &inst.1, inst.5.as_ref()))
        });
        let instanced_jobs = instanced_shadow.map(|(pipe, obj_bg, job_lists, mask_pipe)| InstancedJobs {
            batch,
            job_lists,
            draws,
            job_casters,
            meshes,
            materials,
            graph_sets,
            pipe,
            obj_bg,
            mask_pipe,
            tile_vp_bgs,
            page_clear_pipe,
            csm_size,
            kind,
            trims,
            vis_shadow_drawn,
            alpha_tested_shadows,
        });
        // A kind culled in two phases (`shadow_two_phase`) draws phase 1's survivors here.
        let culled_kind = instanced_jobs.is_some()
            && occlusion
                .as_deref()
                .is_some_and(|occlusion| occlusion.kind_active(usize::from(kind)));
        if let Some(jobs) = instanced_jobs.as_ref() {
            let mut mesh_binds = crate::submission::PassBinds::new(trims);
            let mode = match occlusion
                .as_deref()
                .and_then(crate::shadow_occlusion::ShadowOcclusion::phase1_commands)
                .filter(|_| culled_kind)
            {
                Some(commands) => BatchDraw::Phase1(commands),
                None => BatchDraw::Direct,
            };
            draw_instanced_jobs(&mut pass, &mut tally, &mut mesh_binds, visbuffer, jobs, mode);
            out.binds.add(mesh_binds.counts());
        } else {
            let mut mesh_binds = crate::submission::PassBinds::new(trims);
            for &(job_index, job) in batch {
                if job.page_clear {
                    tally.set_pipeline_named(&mut pass, page_clear_pipe, "shadow_page_clear");
                    tally.identify(crate::frame_stats::DrawIdentity::default);
                    pass.set_viewport(
                        job.rect[0] as f32,
                        job.rect[1] as f32,
                        job.rect[2] as f32,
                        job.rect[3] as f32,
                        0.0,
                        1.0,
                    );
                    pass.set_scissor_rect(job.rect[0], job.rect[1], job.rect[2], job.rect[3]);
                    tally.draw(&mut pass, 0..3, 0..1);
                }
                tally.set_pipeline_named(&mut pass, &set.shadow, "shadow");
                tally.set_bind_group(&mut pass, 0, &tile_vp_bgs[job.slot], &[]);
                if kind == 4 {
                    pass.set_viewport(
                        job.tile_rect[0] as f32,
                        job.tile_rect[1] as f32,
                        job.tile_rect[2] as f32,
                        job.tile_rect[3] as f32,
                        0.0,
                        1.0,
                    );
                    pass.set_scissor_rect(job.rect[0], job.rect[1], job.rect[2], job.rect[3]);
                } else if job.page_clear {
                    // A sun page is drawn with the whole cascade's matrix: full
                    // viewport, scissored to the page. (A page-sized viewport
                    // squeezed the cascade into the page, and a moving caster's
                    // shadow vanished once the cascade stayed in place.)
                    pass.set_viewport(0.0, 0.0, csm_size as f32, csm_size as f32, 0.0, 1.0);
                    pass.set_scissor_rect(job.rect[0], job.rect[1], job.rect[2], job.rect[3]);
                }
                draw_direct_casters(
                    &mut pass,
                    &mut tally,
                    &mut mesh_binds,
                    job_casters.get(job_index).map_or(&[][..], |list| &list[..]),
                    direct,
                );
                if vis_shadow_drawn {
                    visbuffer.draw_shadow_job(&mut pass, job_index);
                    tally.forget_state();
                    mesh_binds.forget();
                }
            }
            out.binds.add(mesh_binds.counts());
        }
        out.draws = out.draws.plus(tally.finish());
        // The ground under the precipitation occlusion tile, when the tile redraws.
        let precip_job = plan
            .precip_tile
            .and_then(|tile| batch.iter().find(|(_, job)| job.slot == cascade_count + tile));
        if let (Some((_, job)), 1, Some(draw)) = (precip_job, samples, shared_draw) {
            let [x, y, w, h] = job.rect;
            pass.set_viewport(x as f32, y as f32, w as f32, h as f32, 0.0, 1.0);
            pass.set_scissor_rect(x, y, w, h);
            draw.draw_precip_occlusion(&mut pass);
        }
        // Extra directional cascades and local-light casters of the shared draw in the atlas
        // (ADR-16567).
        if let Some(draw) = shared_draw {
            for extra in shared_extra {
                let [x, y, w, h] = extra.tile_rect;
                pass.set_viewport(x as f32, y as f32, w as f32, h as f32, 0.0, 1.0);
                let [x, y, w, h] = extra.scissor;
                pass.set_scissor_rect(x, y, w, h);
                if extra.region {
                    draw.draw_extra_shadow_region(&mut pass, extra.index);
                } else {
                    draw.draw_extra_shadow(&mut pass, extra.index);
                }
            }
            if shared_local {
                for &(_, job) in batch {
                    let Some(tile_index) = job.slot.checked_sub(cascade_count) else {
                        continue;
                    };
                    if job.extra_cascade.is_some()
                        || Some(tile_index) == plan.near_tile
                        || Some(tile_index) == plan.precip_tile
                    {
                        continue;
                    }
                    let [x, y, w, h] = job.tile_rect;
                    pass.set_viewport(x as f32, y as f32, w as f32, h as f32, 0.0, 1.0);
                    pass.set_scissor_rect(job.rect[0], job.rect[1], job.rect[2], job.rect[3]);
                    draw.draw_local_shadow(&mut pass, tile_index as u32);
                }
            }
        }
        if terrain_cascade && let Some(draw) = shared_draw {
            pass.set_viewport(0.0, 0.0, csm_size as f32, csm_size as f32, 0.0, 1.0);
            if pages_only {
                let (mut x0, mut y0, mut x1, mut y1) = (csm_size, csm_size, 0u32, 0u32);
                for (_, job) in batch {
                    x0 = x0.min(job.rect[0]);
                    y0 = y0.min(job.rect[1]);
                    x1 = x1.max(job.rect[0] + job.rect[2]);
                    y1 = y1.max(job.rect[1] + job.rect[3]);
                }
                let (x1, y1) = (x1.min(csm_size), y1.min(csm_size));
                pass.set_scissor_rect(x0, y0, x1.saturating_sub(x0).max(1), y1.saturating_sub(y0).max(1));
                draw.draw_shadow_region(&mut pass, u32::from(kind));
            } else {
                pass.set_scissor_rect(0, 0, csm_size, csm_size);
                draw.draw(
                    &mut pass,
                    crate::SharedPass::Shadow {
                        index: u32::from(kind),
                    },
                );
            }
        }
        drop(pass);
        // Phase 2: the pyramid from phase 1's depth, the cull of what phase 1 skipped, and a
        // second pass over the loaded map for the casters it finds visible.
        if culled_kind
            && let Some(jobs) = instanced_jobs.as_ref()
            && let Some(occlusion) = occlusion
        {
            occlusion.rebuild_pyramid(encoder, usize::from(kind));
            // Without history phase 1 drew every caster: no phase 2.
            let phase2 = occlusion.kind_has_history(usize::from(kind));
            if phase2 {
                occlusion.record_phase2(encoder, usize::from(kind));
            }
            if let Some(commands) = occlusion.phase2_commands().filter(|_| phase2) {
                let _phase2 = tracing::info_span!("shadow_phase2").entered();
                let _crumb = crate::breadcrumbs::frame_pass("shadow_phase2");
                let mut pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("shadow phase 2"),
                    color_attachments: &[],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    timestamp_writes: None,
                    ..Default::default()
                });
                let mut tally = crate::frame_stats::DrawTally::with_texture_table(texture_table_group)
                    .recording_targets("shadows", "shadow", shadow_target_name, shadow_targets);
                let mut mesh_binds = crate::submission::PassBinds::new(trims);
                draw_instanced_jobs(
                    &mut pass,
                    &mut tally,
                    &mut mesh_binds,
                    visbuffer,
                    jobs,
                    BatchDraw::Phase2(commands),
                );
                out.binds.add(mesh_binds.counts());
                out.draws = out.draws.plus(tally.finish());
            }
        }
    }
    out.encode_ms = encode_ms;
    // The overlay jobs (ADR-10118): full-cascade rebuilds copy the static layer into the live
    // cascade via hardware DMA (`copy_texture_to_texture`) and skip opening a render pass
    // when no moving casters draw; partial sub-rect page rebuilds use `shadow_overlay_blit`
    // (WebGPU forbids partial `Depth32Float` copies).
    if let Some((cascades, blit)) = overlay
        && let Some((static_tex, _, from_static)) = cascades.get(usize::from(kind))
        && !overlay_jobs.is_empty()
    {
        let _overlay_span = tracing::info_span!("shadow_overlay").entered();
        let _crumb = crumbs.then(|| crate::breadcrumbs::frame_pass("shadow_overlay"));
        let live = &csm_views[(kind as usize).min(csm_views.len() - 1)];
        let full_copy = overlay_jobs
            .iter()
            .any(|&(_, job)| job.rect == [0, 0, csm_size, csm_size]);
        if full_copy {
            encoder.copy_texture_to_texture(
                static_tex.as_image_copy(),
                live.texture().as_image_copy(),
                wgpu::Extent3d {
                    width: csm_size,
                    height: csm_size,
                    depth_or_array_layers: 1,
                },
            );
        }
        let has_casters = overlay_jobs
            .iter()
            .any(|&(idx, _)| job_casters.get(idx).is_some_and(|list| !list.is_empty()));
        if !full_copy || has_casters {
            let mut pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("shadow overlay"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: live,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                ..Default::default()
            });
            let (overlay_target_name, overlay_targets) = shadow_target(kind, false);
            let mut tally = crate::frame_stats::DrawTally::with_texture_table(texture_table_group)
                .recording_targets("shadows", "shadow", overlay_target_name, overlay_targets);
            let mut mesh_binds = crate::submission::PassBinds::new(trims);
            for &(job_index, job) in overlay_jobs {
                let empty = job_casters.get(job_index).is_none_or(|list| list.is_empty());
                if full_copy && empty {
                    continue;
                }
                if !full_copy {
                    tally.set_pipeline_named(&mut pass, blit, "shadow_overlay_blit");
                    tally.identify(crate::frame_stats::DrawIdentity::default);
                    tally.set_bind_group(&mut pass, 0, from_static, &[]);
                }
                pass.set_viewport(0.0, 0.0, csm_size as f32, csm_size as f32, 0.0, 1.0);
                pass.set_scissor_rect(job.rect[0], job.rect[1], job.rect[2], job.rect[3]);
                if !full_copy {
                    tally.draw(&mut pass, 0..3, 0..1);
                }
                if empty {
                    continue;
                }
                let single = [(job_index, job)];
                let instanced_overlay = instanced.as_ref().and_then(|inst| {
                    inst.3.as_ref().map(|pipe| InstancedJobs {
                        batch: &single,
                        job_lists: &inst.1,
                        draws,
                        job_casters,
                        meshes,
                        materials,
                        graph_sets,
                        pipe,
                        obj_bg: &inst.0,
                        mask_pipe: inst.5.as_ref(),
                        tile_vp_bgs,
                        page_clear_pipe,
                        csm_size,
                        kind,
                        trims,
                        vis_shadow_drawn: false,
                        alpha_tested_shadows,
                    })
                });
                match instanced_overlay.as_ref() {
                    // `page_clear` is off: the job keeps this viewport and scissor.
                    Some(jobs) => draw_instanced_jobs(
                        &mut pass,
                        &mut tally,
                        &mut mesh_binds,
                        visbuffer,
                        jobs,
                        BatchDraw::Direct,
                    ),
                    None => {
                        tally.set_pipeline_named(&mut pass, &set.shadow, "shadow");
                        tally.set_bind_group(&mut pass, 0, &tile_vp_bgs[job.slot], &[]);
                        draw_direct_casters(
                            &mut pass,
                            &mut tally,
                            &mut mesh_binds,
                            job_casters.get(job_index).map_or(&[][..], |list| &list[..]),
                            direct,
                        );
                    }
                }
            }
            out.binds.add(mesh_binds.counts());
            out.draws = out.draws.plus(tally.finish());
        }
    }
    out
}

/// What a job on the CPU draw path draws its casters with.
struct DirectCasters<'a> {
    draws: &'a [Draw],
    meshes: &'a crate::key_hash::KeyMap<u64, MeshEntry>,
    objects: &'a crate::key_hash::KeyMap<ObjectUniformKey, ObjectEntry>,
    materials: &'a crate::key_hash::KeyMap<u64, MaterialEntry>,
    graph_sets: &'a GraphSets,
    set: &'a PipelineSet,
    set_ds: &'a PipelineSet,
    entries: &'a lifecycle::EntryLifecycle,
}

/// One job's casters on the CPU draw path (no GPU objects): one draw each, after the caller
/// bound the standard shadow pipeline, the job's view group, viewport and scissor.
fn draw_direct_casters(
    pass: &mut wgpu::RenderPass<'_>,
    tally: &mut crate::frame_stats::DrawTally,
    mesh_binds: &mut crate::submission::PassBinds,
    list: &[usize],
    casters: &DirectCasters<'_>,
) {
    let DirectCasters {
        draws,
        meshes,
        objects,
        materials,
        graph_sets,
        set,
        set_ds,
        entries,
    } = *casters;
    let mut graph_bound = false;
    let mut bound_cull_off = false;
    for draw_index in list {
        let draw = &draws[*draw_index];
        let Some(mesh) = meshes.get(&draw.mesh) else {
            missing_draw_entry(&entries.skips, "mesh", draw.mesh);
            continue;
        };
        let Some(object) = objects.get(&draw.uniform_key()) else {
            missing_draw_entry(&entries.skips, "object", draw.object);
            continue;
        };
        // A vertex-stage graph casts its displaced shadow.
        let graph = draw
            .graph
            .filter(|_| draw.graph_vertex)
            .and_then(|key| graph_sets.get(&(key, draw.cull_off)))
            .and_then(|graph_set| Some((graph_set, materials.get(&draw.material)?)));
        match graph {
            Some((graph_set, material)) => {
                let Some(graph_pipe) = graph_set.shadow.as_ref().map(|pipe| pipe.get()) else {
                    continue;
                };
                tally.set_pipeline_named(pass, graph_pipe, "material_graph_shadow");
                tally.set_bind_group(pass, 2, &material.bg, material.offsets());
                if graph_set.uv1 {
                    let Some(uv1) = mesh.uv1.as_ref() else {
                        continue;
                    };
                    mesh_binds.vertex(pass, 1, uv1);
                }
                graph_bound = true;
            }
            // Double-sided casters use the cull-none pipeline.
            None if graph_bound || draw.cull_off != bound_cull_off => {
                tally.set_pipeline_named(
                    pass,
                    if draw.cull_off {
                        &set_ds.shadow
                    } else {
                        &set.shadow
                    },
                    if draw.cull_off {
                        "shadow_double_sided"
                    } else {
                        "shadow"
                    },
                );
                graph_bound = false;
                bound_cull_off = draw.cull_off;
            }
            None => {}
        }
        tally.set_bind_group(pass, 1, &object.bg, &[]);
        mesh_binds.mesh(pass, &mesh.vb, &mesh.ib);
        tally.identify(|| super::forward_pass::draw_identity(draw));
        tally.draw_indexed(pass, mesh.indices(), mesh.base_vertex, 0..1);
    }
}

/// What the visibility-buffer shadow cull reads from the frame.
pub(super) struct VisShadowInputs<'a> {
    /// The frame's scene (double-sided switch).
    pub(super) scene: &'a FrameScene<'a>,
    /// The frame's shadow plan.
    pub(super) plan: &'a ShadowPlan,
    /// The frame's shadow jobs (cascades first, then atlas tiles).
    pub(super) shadow_jobs: &'a [ShadowJob],
    /// The cascade split distances.
    pub(super) csm_splits: &'a [f32],
    /// The visibility set's eye, snapped to its cell.
    pub(super) vis_set_eye: regia_core::glam::Vec3,
    /// The sun cascade resolution.
    pub(super) csm_size: u32,
    /// Shadow buffer slots taken by the cascades.
    pub(super) cascade_count: usize,
    /// The frame draws visibility-buffer casters into its shadows.
    pub(super) vis_shadows: bool,
    /// The frame is a render-to-texture view (it never drops the main view's band needs).
    pub(super) view_pass: bool,
}

/// The jobs the visibility-buffer cull serves: overlay jobs (ADR-10118) come last and draw no
/// clusters.
pub(super) fn cluster_jobs(jobs: &[ShadowJob]) -> &[ShadowJob] {
    let end = jobs.iter().position(|job| job.overlay).unwrap_or(jobs.len());
    &jobs[..end]
}

/// Records the visibility-buffer casters' cluster cull, one per shadow job (`vis_shadow.wgsl`);
/// the culled clusters are drawn inside each job's pass by [`record_shadow_passes`]. Returns
/// whether the cull ran.
pub(super) fn record_vis_shadow_cull(
    visbuffer: &mut crate::visbuffer::VisBufferPass,
    d: &TrackedDevice,
    q: &crate::device::TrackedQueue,
    encoder: &mut wgpu::CommandEncoder,
    inputs: &VisShadowInputs<'_>,
    shadow_cpu: &mut ShadowCpuTimings,
) -> Result<bool, RenderError> {
    let VisShadowInputs {
        scene,
        plan,
        shadow_jobs,
        csm_splits,
        vis_set_eye,
        csm_size,
        cascade_count,
        vis_shadows,
        view_pass,
    } = *inputs;
    let drawn = if vis_shadows && !shadow_jobs.is_empty() && visbuffer.prepare(d, q)? {
        let _span = tracing::info_span!("vis_shadow_cull").entered();
        let _crumb = crate::breadcrumbs::frame_pass("vis_shadow_cull");
        let _time = AddElapsedMs(&mut shadow_cpu.vis_cull_ms, std::time::Instant::now());
        let res = csm_size as f32;
        let vis_jobs: Vec<crate::visbuffer::VisShadowJob> = shadow_jobs
            .iter()
            .map(|job| {
                if job.kind < 4 {
                    let [x, y, w, h] = job.rect;
                    crate::visbuffer::VisShadowJob {
                        view_proj: plan.csm.cascades[usize::from(job.kind)].light_view_proj,
                        // Texel rows grow downward, NDC y upward.
                        ndc_rect: [
                            2.0 * x as f32 / res - 1.0,
                            1.0 - 2.0 * (y + h) as f32 / res,
                            2.0 * (x + w) as f32 / res - 1.0,
                            1.0 - 2.0 * y as f32 / res,
                        ],
                        resolution: res,
                        cascade: Some(u32::from(job.kind)),
                    }
                } else {
                    let tile = &plan.tiles[job.slot - cascade_count];
                    let ndc_rect = if job.page.is_some() {
                        let t_res = job.tile_rect[2].max(1) as f32;
                        let px0 = job.rect[0].saturating_sub(job.tile_rect[0]) as f32;
                        let py0 = job.rect[1].saturating_sub(job.tile_rect[1]) as f32;
                        let pw = job.rect[2] as f32;
                        let ph = job.rect[3] as f32;
                        [
                            2.0 * px0 / t_res - 1.0,
                            1.0 - 2.0 * (py0 + ph) / t_res,
                            2.0 * (px0 + pw) / t_res - 1.0,
                            1.0 - 2.0 * py0 / t_res,
                        ]
                    } else {
                        [-1.0, -1.0, 1.0, 1.0]
                    };
                    crate::visbuffer::VisShadowJob {
                        view_proj: tile.gpu.view_proj,
                        ndc_rect,
                        resolution: tile.size as f32,
                        cascade: None,
                    }
                }
            })
            .collect();
        let mut splits = [0.0f32; 4];
        for (dst, src) in splits.iter_mut().zip(csm_splits) {
            *dst = *src;
        }
        visbuffer.record_shadow_cull(
            d,
            q,
            encoder,
            &vis_jobs,
            &crate::visbuffer::VisShadowFrame {
                camera_eye: vis_set_eye.to_array(),
                // Half the cell's diagonal: the farthest the camera is from the cell centre.
                reach_slack: VIS_SET_EYE_SNAP_M * 0.5 * 3f32.sqrt(),
                splits,
                cascade_count: cascade_count as u32,
                double_sided: scene.double_sided,
            },
        )?
    } else {
        // No cull this frame. A cached map still shows the last cut, so its band needs stay
        // (ADR-7672); with no map left that shows clusters, nothing holds that cut and the needs
        // go (ADR-10182, v0.6.0 KI-RN-003: they stayed requested until cluster shadows went off).
        // Only a main view decides: a texture view without the cluster path says nothing about
        // the main view's maps.
        if !view_pass && !shadow_maps_show_clusters(vis_shadows, cascade_count, plan.tiles.len()) {
            visbuffer.residency_drop_shadow_demand();
        }
        false
    };
    Ok(drawn)
}

/// Whether any shadow map of the frame can show visibility-buffer clusters: the frame draws
/// clusters into its shadows and it has a sun cascade or a local atlas tile (cached or redrawn).
/// When false, the last shadow cull's band needs belong to no map (ADR-10182).
pub(super) fn shadow_maps_show_clusters(vis_shadows: bool, cascade_count: usize, atlas_tiles: usize) -> bool {
    vis_shadows && (cascade_count > 0 || atlas_tiles > 0)
}

/// The renderer fields the translucent shadow casters read and write.
pub(super) struct TranslucentShadowFields<'a> {
    pub(super) glass_gpu: &'a mut glass_gpu::GlassGpu,
    pub(super) glass: &'a [crate::glass::GlassInstance],
    pub(super) meshes: &'a crate::key_hash::KeyMap<u64, MeshEntry>,
    pub(super) objects: &'a crate::key_hash::KeyMap<ObjectUniformKey, ObjectEntry>,
    pub(super) materials: &'a crate::key_hash::KeyMap<u64, MaterialEntry>,
    pub(super) entries: &'a lifecycle::EntryLifecycle,
    pub(super) belt: &'a mut crate::staging::StagingBelt,
    pub(super) translucent_maps: &'a mut translucent_shadow::TranslucentMaps,
    pub(super) shadow_report: &'a mut ShadowCacheReport,
}

/// What the translucent shadow casters read from the frame.
pub(super) struct TranslucentShadowInputs<'a> {
    /// The frame's scene (double-sided switch).
    pub(super) scene: &'a FrameScene<'a>,
    /// The frame's pipeline sets (translucent shadow pipelines).
    pub(super) pipes: &'a Pipes,
    /// The frame's shadow plan.
    pub(super) plan: &'a ShadowPlan,
    /// The frame's draws.
    pub(super) draws: &'a [Draw],
    /// Indices of the translucent casters.
    pub(super) trans_ix: &'a [usize],
    /// Each translucent caster's world bounds and cascade mask.
    pub(super) trans_info: &'a [(Option<crate::paged_shadow::Aabb3>, u8)],
    /// The bindless texture table, when the frame binds one.
    pub(super) texture_table_group: &'a Option<wgpu::BindGroup>,
    /// Sun cascades that take translucent casters.
    pub(super) trans_cascades: u32,
    /// The local-light atlas tiles take translucent casters.
    pub(super) trans_local: bool,
    /// Materials bind through the texture table.
    pub(super) table_path: bool,
    /// The opaque sun maps, one view per cascade, and their edge: glass caustics follow bent light
    /// through them.
    pub(super) csm_views: &'a [wgpu::TextureView],
    pub(super) csm_size: u32,
}

/// The frame's caustic groups over `casters`, each grouped caster marked with its group; `None`
/// when no caster bends the sun. Grouped casters all cast into every cascade of their group, so a
/// cascade's straight tint and its caustic layer agree on whose light is whose.
fn group_caustics(
    casters: &mut [translucent_shadow::Caster<'_>],
    cascades: &[[[f32; 4]; 4]],
    eye: [f32; 3],
) -> Option<glass_caustics::Plan> {
    let travel = glass_caustics::light_travel(cascades.first()?);
    let members: Vec<glass_caustics::Member> = casters
        .iter()
        .enumerate()
        .filter(|(_, caster)| caster.caustic)
        .filter_map(|(index, caster)| {
            Some(glass_caustics::Member {
                caster: index,
                aabb: caster.aabb?,
                cascades: caster.cascades,
            })
        })
        .collect();
    if members.is_empty() {
        return None;
    }
    let tinting: Vec<crate::paged_shadow::Aabb3> = casters.iter().filter_map(|caster| caster.aabb).collect();
    let plan = glass_caustics::plan(
        &members,
        &tinting,
        travel,
        regia_core::glam::Vec3::from_array(eye),
    )?;
    for &(index, group) in &plan.members {
        casters[index].caustic_group = Some(group);
        casters[index].cascades = plan.groups[usize::from(group)].cascades();
    }
    Some(plan)
}

/// Records the translucent casters into the translucency maps (cascades and atlas tiles),
/// inside the shadow bucket, and counts them in the shadow report.
pub(super) fn record_translucent_shadows(
    fields: TranslucentShadowFields<'_>,
    d: &TrackedDevice,
    q: &crate::device::TrackedQueue,
    encoder: &mut wgpu::CommandEncoder,
    inputs: &TranslucentShadowInputs<'_>,
    shadow_cpu: &mut ShadowCpuTimings,
) {
    let TranslucentShadowFields {
        glass_gpu,
        glass,
        meshes,
        objects,
        materials,
        entries,
        belt,
        translucent_maps,
        shadow_report,
    } = fields;
    let TranslucentShadowInputs {
        scene,
        pipes,
        plan,
        draws,
        trans_ix,
        trans_info,
        texture_table_group,
        trans_cascades,
        trans_local,
        table_path,
        csm_views,
        csm_size,
    } = *inputs;
    if trans_cascades > 0 || trans_local {
        let _time = AddElapsedMs(&mut shadow_cpu.translucent_ms, std::time::Instant::now());
        let trans_vps: Vec<[[f32; 4]; 4]> = plan
            .csm
            .cascades
            .iter()
            .take(trans_cascades as usize)
            .map(|cascade| cascade.light_view_proj)
            .collect();
        let trans_tiles: Vec<translucent_shadow::Tile> = if trans_local {
            // The near sun tile has no translucency square: its receivers take the glass
            // tint from the cascades (`sample_csm_transmittance`).
            plan.tiles
                .iter()
                .take(plan.precip_tile.or(plan.near_tile).unwrap_or(plan.tiles.len()))
                .map(|tile| translucent_shadow::Tile {
                    view_proj: tile.gpu.view_proj,
                    rect: [tile.x, tile.y, tile.size, tile.size],
                })
                .collect()
        } else {
            Vec::new()
        };
        // Damaged and own-canopy glass casts through its crack page (holes cast nothing).
        let glass_groups = if trans_ix.iter().any(|&index| draws[index].glass.is_some()) {
            glass_gpu.caster_groups(d, q, pipes.translucent.glass_bgl(), glass)
        } else {
            Vec::new()
        };
        let mut casters: Vec<translucent_shadow::Caster<'_>> = trans_ix
            .iter()
            .zip(trans_info)
            .filter_map(|(&index, &(aabb, cascades))| {
                let draw = &draws[index];
                let Some(mesh) = meshes.get(&draw.mesh) else {
                    missing_draw_entry(&entries.skips, "mesh", draw.mesh);
                    return None;
                };
                let Some(object) = objects.get(&draw.uniform_key()) else {
                    missing_draw_entry(&entries.skips, "object", draw.object);
                    return None;
                };
                let Some(material) = materials.get(&draw.material) else {
                    missing_draw_entry(&entries.skips, "material", draw.material);
                    return None;
                };
                Some(translucent_shadow::Caster {
                    vb: &mesh.vb,
                    ib: &mesh.ib,
                    index_count: mesh.index_count,
                    first_index: mesh.first_index,
                    base_vertex: mesh.base_vertex,
                    object: &object.bg,
                    material: &material.bg,
                    material_offsets: material.offsets(),
                    // A graph material on the table path binds its own textures (ADR-863).
                    own_textures: table_path && material.table.is_none(),
                    double_sided: draw.cull_off || scene.double_sided,
                    glass: draw.glass.and_then(|glass| glass_groups.get(glass)),
                    aabb,
                    cascades,
                    caustic: draw.caustic,
                    caustic_group: None,
                })
            })
            .collect();
        let caustic_plan = if trans_cascades > 0 && translucent_maps.has_caustic_layers() {
            group_caustics(&mut casters, &trans_vps, scene.eye)
        } else {
            None
        };
        let recorded = translucent_shadow::record(
            d,
            encoder,
            belt,
            &pipes.translucent,
            translucent_maps,
            &translucent_shadow::Frame {
                cascades: &trans_vps,
                tiles: &trans_tiles,
                atlas_size: plan.atlas_size,
                casters: &casters,
                texture_table: texture_table_group.as_ref(),
                caustics: caustic_plan.as_ref().map(|plan| glass_caustics::CausticFrame {
                    plan,
                    opaque: csm_views,
                    opaque_edge: csm_size,
                }),
            },
        );
        shadow_report.caustic_groups = caustic_plan.map_or(0, |plan| plan.groups.len() as u32);
        shadow_report.translucent_casters = casters.len() as u32;
        shadow_report.translucent_passes = recorded.passes;
        shadow_report.translucent_draws = recorded.draws;
    }
}

/// Intermediate shadow target name(s) for frame-debugger draw records (ADR-11559).
fn shadow_target(kind: u8, static_layer: bool) -> (&'static str, &'static [&'static str]) {
    if kind == 4 {
        return ("shadow_atlas", &["shadow_atlas"]);
    }
    if static_layer {
        match kind {
            0 => ("shadow_cascade_0_static", &["shadow_cascade_0_static"]),
            1 => ("shadow_cascade_1_static", &["shadow_cascade_1_static"]),
            2 => ("shadow_cascade_2_static", &["shadow_cascade_2_static"]),
            _ => ("shadow_cascade_3_static", &["shadow_cascade_3_static"]),
        }
    } else {
        match kind {
            0 => ("shadow_cascade_0", &["shadow_cascade_0"]),
            1 => ("shadow_cascade_1", &["shadow_cascade_1"]),
            2 => ("shadow_cascade_2", &["shadow_cascade_2"]),
            _ => ("shadow_cascade_3", &["shadow_cascade_3"]),
        }
    }
}

/// How [`draw_instanced_jobs`] draws each instanced batch.
#[derive(Clone, Copy)]
enum BatchDraw<'b> {
    /// `draw_indexed` over the batch's instances (the unculled pass).
    Direct,
    /// Multi-draws over phase 1's commands (`crate::shadow_occlusion`), with the page clears and
    /// the visibility-buffer clusters.
    Phase1(&'b wgpu::Buffer),
    /// Multi-draws over phase 2's commands, in each job's viewport and scissor, without the
    /// page clears (the map is loaded) and without the clusters (phase 1 drew them).
    Phase2(&'b wgpu::Buffer),
}

impl<'b> BatchDraw<'b> {
    /// The cull's commands (`None`: the batches draw directly).
    fn commands(self) -> Option<&'b wgpu::Buffer> {
        match self {
            Self::Direct => None,
            Self::Phase1(commands) | Self::Phase2(commands) => Some(commands),
        }
    }
}

/// Draws the gathered `range` of a shadow cull's `commands`. Command `k` is the instance at slot
/// `k` (the shadow lists start the object buffer), so a batch is the commands
/// `start..start + count`, and batches that follow each other are one range.
fn draw_shadow_commands(
    pass: &mut wgpu::RenderPass<'_>,
    tally: &mut crate::frame_stats::DrawTally,
    commands: Option<&wgpu::Buffer>,
    range: Option<(u32, u32)>,
) {
    if let (Some(commands), Some((start, count))) = (commands, range) {
        tally.multi_draw_indexed_indirect(
            pass,
            commands,
            u64::from(start) * crate::shadow_occlusion::CMD_STRIDE,
            count,
        );
    }
}

/// What [`draw_instanced_jobs`] draws: one kind's jobs on the instanced (storage-object) path.
struct InstancedJobs<'a> {
    batch: &'a [(usize, &'a ShadowJob)],
    job_lists: &'a [Vec<crate::gpu_driven::InstanceBatch>],
    draws: &'a [Draw],
    job_casters: &'a [std::sync::Arc<[usize]>],
    meshes: &'a crate::key_hash::KeyMap<u64, MeshEntry>,
    materials: &'a crate::key_hash::KeyMap<u64, MaterialEntry>,
    graph_sets: &'a GraphSets,
    pipe: &'a [wgpu::RenderPipeline; 2],
    obj_bg: &'a wgpu::BindGroup,
    mask_pipe: Option<&'a [wgpu::RenderPipeline; 2]>,
    tile_vp_bgs: &'a [wgpu::BindGroup],
    page_clear_pipe: &'a wgpu::RenderPipeline,
    csm_size: u32,
    kind: u8,
    trims: bool,
    vis_shadow_drawn: bool,
    alpha_tested_shadows: bool,
}

/// The material key a shadow caster packs into its instanced shadow batch (`instance_lists.rs` /
/// `shadow_two_phase.rs`): the real material for vertex-stage graphs and alpha-tested masked
/// non-hair casters, `0` for every other caster.
fn shadow_packed_material(
    material: u64,
    graph_vertex: bool,
    alpha_mode: u32,
    hair: bool,
    alpha_tested_shadows: bool,
) -> u64 {
    if graph_vertex || shadow_batches_by_material(alpha_tested_shadows, alpha_mode, hair) {
        material
    } else {
        0
    }
}

/// One kind's jobs on the instanced path: per job its page clear, viewport and scissor, then its
/// batches (one draw per mesh per job; `instance_index` reads the object buffer, so 100k casters
/// are not 100k CPU draws), then its visibility-buffer clusters.
///
/// From a cull's commands, a standard batch joins the one before it in one multi-draw when their
/// commands follow each other and the pass holds its pipeline and buffers, so casters that share
/// no mesh cost a draw per arena chunk, not one each. A frame that records its draws keeps one
/// draw per batch, so each names its mesh.
fn draw_instanced_jobs(
    pass: &mut wgpu::RenderPass<'_>,
    tally: &mut crate::frame_stats::DrawTally,
    mesh_binds: &mut crate::submission::PassBinds,
    visbuffer: &crate::visbuffer::VisBufferPass,
    jobs: &InstancedJobs<'_>,
    mode: BatchDraw<'_>,
) {
    let InstancedJobs {
        batch,
        job_lists,
        draws,
        job_casters,
        meshes,
        materials,
        graph_sets,
        pipe,
        obj_bg,
        mask_pipe,
        tile_vp_bgs,
        page_clear_pipe,
        csm_size,
        kind,
        trims,
        vis_shadow_drawn,
        alpha_tested_shadows,
    } = *jobs;
    let phase2 = matches!(mode, BatchDraw::Phase2(_));
    let commands = mode.commands();
    let merge = trims && commands.is_some() && !tally.logging();
    let mut run = crate::submission::CommandRun::default();
    // Vertex and index buffers stay bound across draws and pipelines in
    // a pass: a batch whose arena chunk is already bound does not rebind it
    // (ADR-508; with the trims off, only the same mesh skips).
    let mut bound_mesh: Option<u64> = None;
    for &(job_index, job) in batch {
        let batches: &[crate::gpu_driven::InstanceBatch] =
            job_lists.get(job_index).map_or(&[], Vec::as_slice);
        if job.page_clear && !phase2 {
            tally.set_pipeline_named(pass, page_clear_pipe, "shadow_page_clear");
            tally.identify(crate::frame_stats::DrawIdentity::default);
            pass.set_viewport(
                job.rect[0] as f32,
                job.rect[1] as f32,
                job.rect[2] as f32,
                job.rect[3] as f32,
                0.0,
                1.0,
            );
            pass.set_scissor_rect(job.rect[0], job.rect[1], job.rect[2], job.rect[3]);
            tally.draw(pass, 0..3, 0..1);
        }
        tally.set_pipeline_named(pass, &pipe[0], "shadow_instanced");
        tally.set_bind_group(pass, 0, &tile_vp_bgs[job.slot], &[]);
        tally.set_bind_group(pass, 1, obj_bg, &[]);
        if kind == 4 {
            pass.set_viewport(
                job.tile_rect[0] as f32,
                job.tile_rect[1] as f32,
                job.tile_rect[2] as f32,
                job.tile_rect[3] as f32,
                0.0,
                1.0,
            );
            pass.set_scissor_rect(job.rect[0], job.rect[1], job.rect[2], job.rect[3]);
        } else if job.page_clear {
            // A sun page is drawn with the whole cascade's matrix: full
            // viewport, scissored to the page. (A page-sized viewport
            // squeezed the cascade into the page, and a moving caster's
            // shadow vanished once the cascade stayed in place.)
            pass.set_viewport(0.0, 0.0, csm_size as f32, csm_size as f32, 0.0, 1.0);
            pass.set_scissor_rect(job.rect[0], job.rect[1], job.rect[2], job.rect[3]);
        }
        let mut graph_bound = false;
        // Double-sided casters batch after the culled ones (`group_instances`):
        // one switch to the cull-none pipeline per job.
        let mut bound_ds = false;
        for group in batches {
            let Some(mesh) = meshes.get(&group.mesh) else {
                continue;
            };
            // Material 0: the standard caster. Otherwise a vertex-stage graph
            // casting its displaced shadow, or a masked standard caster under
            // alpha-tested shadows (`set_alpha_tested_shadows`).
            let material = (group.material != 0)
                .then(|| materials.get(&group.material))
                .flatten();
            let graph = group.graph.and_then(|key| {
                let material = material?;
                let set = graph_sets.get(&(key, group.double_sided))?;
                let pipe = set.shadow_instanced.as_ref()?.try_get()?;
                Some((material, pipe, set.uv1))
            });
            let masked = match (graph, group.graph, material, mask_pipe) {
                (None, None, Some(material), Some(mask_pipe)) => {
                    Some((material, &mask_pipe[usize::from(group.double_sided)]))
                }
                _ => None,
            };
            let standard = graph.is_none() && masked.is_none();
            let joins = merge
                && standard
                && !graph_bound
                && group.double_sided == bound_ds
                && mesh_binds.holds_mesh(&mesh.vb, &mesh.ib);
            if !joins {
                draw_shadow_commands(pass, tally, commands, run.take());
            }
            if let Some((material, mask_pipe)) = masked {
                tally.set_pipeline_named(
                    pass,
                    mask_pipe,
                    if group.double_sided {
                        "shadow_mask_double_sided_instanced"
                    } else {
                        "shadow_mask_instanced"
                    },
                );
                tally.set_bind_group(pass, 2, &material.bg, material.offsets());
                // The next standard batch rebinds the opaque pipeline.
                graph_bound = true;
            }
            match graph {
                _ if masked.is_some() => {}
                Some((material, graph_pipe, uv1)) => {
                    tally.set_pipeline_named(pass, graph_pipe, "material_graph_shadow_instanced");
                    tally.set_bind_group(pass, 2, &material.bg, material.offsets());
                    if uv1 {
                        let Some(uv1) = mesh.uv1.as_ref() else {
                            continue;
                        };
                        mesh_binds.vertex(pass, 1, uv1);
                    }
                    graph_bound = true;
                }
                None if graph_bound || group.double_sided != bound_ds => {
                    tally.set_pipeline_named(
                        pass,
                        &pipe[usize::from(group.double_sided)],
                        if group.double_sided {
                            "shadow_double_sided_instanced"
                        } else {
                            "shadow_instanced"
                        },
                    );
                    graph_bound = false;
                    bound_ds = group.double_sided;
                }
                None => {}
            }
            if trims || bound_mesh != Some(group.mesh) {
                mesh_binds.mesh(pass, &mesh.vb, &mesh.ib);
                bound_mesh = Some(group.mesh);
            }
            tally.identify(|| {
                let objects = job_casters
                    .get(job_index)
                    .map(|list| {
                        list.iter()
                            .filter_map(|&idx| draws.get(idx))
                            .filter(|d| {
                                let packed_material = shadow_packed_material(
                                    d.material,
                                    d.graph_vertex,
                                    d.alpha_mode,
                                    d.hair,
                                    alpha_tested_shadows,
                                );
                                d.mesh == group.mesh
                                    && d.cull_off == group.double_sided
                                    && packed_material == group.material
                            })
                            .map(|d| d.object)
                            .collect()
                    })
                    .unwrap_or_default();
                crate::frame_stats::DrawIdentity {
                    mesh: Some(group.mesh),
                    material: (group.material != 0).then_some(group.material),
                    objects,
                    instances: Some(group.count),
                }
            });
            match commands {
                None => tally.draw_indexed(
                    pass,
                    mesh.indices(),
                    mesh.base_vertex,
                    group.start..group.start + group.count,
                ),
                Some(_) if merge && standard => {
                    let before = run.push(group.start, group.count);
                    draw_shadow_commands(pass, tally, commands, before);
                }
                Some(_) => draw_shadow_commands(pass, tally, commands, Some((group.start, group.count))),
            }
        }
        // The next job sets its own view, viewport and scissor.
        draw_shadow_commands(pass, tally, commands, run.take());
        if vis_shadow_drawn && !phase2 {
            visbuffer.draw_shadow_job(pass, job_index);
            tally.forget_state();
            mesh_binds.forget();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shadow_packed_material;

    #[test]
    fn shadow_packed_material_matches_instance_list_pack_key() {
        let mat = 0x1234_5678_u64;
        // Opaque caster always packs as material 0 unless it uses a vertex-stage graph.
        assert_eq!(
            shadow_packed_material(mat, false, crate::ALPHA_OPAQUE, false, false),
            0
        );
        assert_eq!(
            shadow_packed_material(mat, false, crate::ALPHA_OPAQUE, false, true),
            0
        );
        assert_eq!(
            shadow_packed_material(mat, true, crate::ALPHA_OPAQUE, false, false),
            mat
        );
        // Masked non-hair caster packs its real material only when alpha-tested shadows are on.
        assert_eq!(
            shadow_packed_material(mat, false, crate::ALPHA_MASK, false, false),
            0
        );
        assert_eq!(
            shadow_packed_material(mat, false, crate::ALPHA_MASK, false, true),
            mat
        );
        // Hair keeps its translucency-map shadow and packs as material 0 even when masked.
        assert_eq!(
            shadow_packed_material(mat, false, crate::ALPHA_MASK, true, true),
            0
        );
        // Vertex-stage graph always packs its real material.
        assert_eq!(
            shadow_packed_material(mat, true, crate::ALPHA_MASK, true, true),
            mat
        );
    }
}
