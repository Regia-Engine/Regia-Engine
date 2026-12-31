// SPDX-License-Identifier: MPL-2.0
//! GPU timestamp queries and the per-pass CPU and GPU timing reports (moved out of
//! `frame.rs` unchanged, ADR-1552).

use super::frame_graph::BuiltinNode;
use super::*;
use crate::restir_gi::stamps as gi_stamps;

/// One mappable copy of the resolved timestamps.
pub(super) struct TimerSlot {
    pub(super) staging: wgpu::Buffer,
    pub(super) state: std::sync::Arc<std::sync::atomic::AtomicU8>,
    pub(super) submitted_frame: u64,
    /// Number of queries resolved into `staging` for `submitted_frame` (`>= TIMESTAMP_QUERIES`).
    pub(super) used_queries: u32,
    /// Which node recorded each stamp of the frame copied into this slot (ADR-5386).
    pub(super) nodes: GpuStampNodes,
    /// Extra interleaved water passes timed past `TIMESTAMP_QUERIES` (ADR-16620).
    pub(super) extra_water: Vec<ExtraWaterRun>,
}

/// One extra interleaved water render pass timed beyond the fixed `WATER_HDR_QUERY_BASE`
/// or `WATER_LDR_QUERY_BASE` pair (ADR-16620).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ExtraWaterRun {
    /// Begin timestamp query index (`>= TIMESTAMP_QUERIES`).
    pub(super) begin: u32,
    /// End timestamp query index (`begin + 1`).
    pub(super) end: u32,
    /// Frame-graph node that owns this pass (`TranslucentHdr` or `TranslucentLayers`).
    pub(super) owner: BuiltinNode,
    /// Open-node tag when `begin` was written (`0` if unwritten).
    pub(super) begin_tag: u8,
    /// Open-node tag when `end` was written (`0` if unwritten).
    pub(super) end_tag: u8,
}

/// Which frame-graph pass records a water render pass (`translucent_hdr` vs `translucent_layers`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::frame) enum WaterPassKind {
    /// Water drawn in the HDR translucent pass (`BuiltinNode::TranslucentHdr`).
    Hdr,
    /// Water drawn in the display-referred translucent pass (`BuiltinNode::TranslucentLayers`).
    Ldr,
}

impl WaterPassKind {
    const fn base_query(self) -> u32 {
        match self {
            Self::Hdr => WATER_HDR_QUERY_BASE,
            Self::Ldr => WATER_LDR_QUERY_BASE,
        }
    }

    const fn owner(self) -> BuiltinNode {
        match self {
            Self::Hdr => BuiltinNode::TranslucentHdr,
            Self::Ldr => BuiltinNode::TranslucentLayers,
        }
    }
}

/// Handle for an in-progress water pass's GPU timestamp interval (ADR-16620).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::frame) enum WaterStampToken {
    /// First water run of its pass kind: closes at `end_query` in the fixed range.
    Fixed {
        /// Fixed closing query index (`WATER_HDR_QUERY_BASE + 1` or `WATER_LDR_QUERY_BASE + 1`).
        end_query: u32,
    },
    /// Additional interleaved water run: closes at `extra_index` in `StampLog::extra_water`.
    Extra {
        /// Index into `StampLog::extra_water`.
        extra_index: usize,
        /// Closing query index (`begin + 1`, `>= TIMESTAMP_QUERIES`).
        end_query: u32,
    },
}

/// Per query: the tag of the node whose record site was open when the frame wrote it (ADR-5386;
/// `0` never written, `STAMP_OUTSIDE`, or `STAMP_NODE_TAG` + node). Cleared when a frame starts
/// recording, read into the timer slot at submit. Allocated once with the timer.
pub(super) struct StampLog {
    tags: [std::sync::atomic::AtomicU8; TIMESTAMP_QUERIES as usize],
    /// Count of extra interleaved water pairs allocated this frame (0 on single-run frames, so
    /// common frames never lock `extra_water`).
    extra_water_count: std::sync::atomic::AtomicU32,
    /// Extra interleaved water run records for the frame being encoded (ADR-16620).
    extra_water: std::sync::Mutex<Vec<ExtraWaterRun>>,
}

impl StampLog {
    fn new() -> Self {
        Self {
            tags: std::array::from_fn(|_| std::sync::atomic::AtomicU8::new(0)),
            extra_water_count: std::sync::atomic::AtomicU32::new(0),
            extra_water: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Forgets the previous frame's stamps.
    pub(super) fn clear(&self) {
        for tag in &self.tags {
            tag.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        if self
            .extra_water_count
            .swap(0, std::sync::atomic::Ordering::Relaxed)
            != 0
        {
            self.extra_water
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
    }

    fn note(&self, first: u32, count: u32, tag: u8) {
        for query in first..first.saturating_add(count) {
            if let Some(slot) = self.tags.get(query as usize) {
                slot.store(tag, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Allocates a sequential `(begin, begin + 1)` query pair past `TIMESTAMP_QUERIES` for an
    /// extra interleaved water run when `query_capacity` has room; returns `None` at capacity.
    fn alloc_extra_water(
        &self,
        query_capacity: u32,
        owner: BuiltinNode,
        begin_tag: u8,
    ) -> Option<(usize, u32)> {
        let mut guard = self
            .extra_water
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let offset = u32::try_from(guard.len()).ok()?.checked_mul(2)?;
        let begin = TIMESTAMP_QUERIES.checked_add(offset)?;
        let end = begin.checked_add(1)?;
        if end >= query_capacity {
            return None;
        }
        let index = guard.len();
        guard.push(ExtraWaterRun {
            begin,
            end,
            owner,
            begin_tag,
            end_tag: 0,
        });
        self.extra_water_count
            .store(guard.len() as u32, std::sync::atomic::Ordering::Relaxed);
        Some((index, begin))
    }

    /// Records the open-node tag for an extra water run's closing stamp.
    fn finish_extra_water(&self, extra_index: usize, end_tag: u8) {
        let mut guard = self
            .extra_water
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(run) = guard.get_mut(extra_index) {
            run.end_tag = end_tag;
        }
    }

    /// Total number of queries used by the frame being recorded (`TIMESTAMP_QUERIES` plus any
    /// extra interleaved water pairs).
    pub(super) fn used_queries(&self) -> u32 {
        TIMESTAMP_QUERIES.saturating_add(
            self.extra_water_count
                .load(std::sync::atomic::Ordering::Relaxed)
                .saturating_mul(2),
        )
    }

    /// Copies the extra interleaved water run records for the frame being submitted.
    pub(super) fn copy_extra_water(&self, runs: &mut Vec<ExtraWaterRun>) {
        runs.clear();
        if self.extra_water_count.load(std::sync::atomic::Ordering::Relaxed) != 0 {
            let records = self
                .extra_water
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            runs.extend_from_slice(&records);
        }
    }

    /// The frame's tags, with the nodes it recorded (`FrameDispatch::frame_recorded_mask`)
    /// and the retained extra interleaved water runs copied into the timer slot.
    pub(super) fn snapshot_with_extra(&self, recorded: u32, extra_water: &[ExtraWaterRun]) -> GpuStampNodes {
        let (extra_hdr_water, extra_ldr_water) = if extra_water.is_empty() {
            (ExtraWaterStampSpan::default(), ExtraWaterStampSpan::default())
        } else {
            summarize_extra_water_spans(extra_water)
        };
        GpuStampNodes {
            tags: std::array::from_fn(|q| self.tags[q].load(std::sync::atomic::Ordering::Relaxed)),
            recorded,
            extra_hdr_water,
            extra_ldr_water,
        }
    }

    /// The frame's tags, with the nodes it recorded (`FrameDispatch::frame_recorded_mask`).
    #[cfg(test)]
    pub(super) fn snapshot(&self, recorded: u32) -> GpuStampNodes {
        let mut extra_water = Vec::new();
        self.copy_extra_water(&mut extra_water);
        self.snapshot_with_extra(recorded, &extra_water)
    }
}

/// The frame's handle on the GPU timer's query set (ADR-5386): every timestamp the frame writes
/// goes through it, so the stamp log knows which graph node's record site wrote it. It does not
/// deref to the query set: a raw `write_timestamp` on the frame's set does not compile.
#[derive(Clone)]
pub(in crate::frame) struct FrameStamps {
    set: wgpu::QuerySet,
    query_capacity: u32,
    log: std::sync::Arc<StampLog>,
    node: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// How the stamps are written (ADR-8828): between passes, or by marker passes.
    mode: crate::GpuTimestampMode,
}

impl FrameStamps {
    /// The handle of `timer` for one frame. Clears the stamp log.
    pub(in crate::frame) fn begin(timer: &GpuTimer) -> Self {
        timer.log.clear();
        Self {
            set: timer.set.clone(),
            query_capacity: timer.query_capacity,
            log: std::sync::Arc::clone(&timer.log),
            node: std::sync::Arc::clone(&timer.node),
            mode: timer.mode,
        }
    }

    fn note(&self, first: u32, count: u32) {
        self.log
            .note(first, count, self.node.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// Writes stamp `query` at this point of the encoder: on the encoder between passes, or as a
    /// marker pass's end-of-pass stamp on a pass-boundary device (ADR-8828).
    pub(in crate::frame) fn write(&self, encoder: &mut wgpu::CommandEncoder, query: u32) {
        self.mode.write(encoder, &self.set, query);
        self.note(query, 1);
    }

    /// Starts timing one water render pass (`run_index == 0` uses the fixed
    /// `WATER_HDR_QUERY_BASE`/`WATER_LDR_QUERY_BASE` pair; subsequent interleaved runs allocate
    /// sequential pairs past `TIMESTAMP_QUERIES`, ADR-16620). Returns `None` if the query set
    /// reached its capacity so no out-of-bounds query is written.
    pub(in crate::frame) fn begin_water_run(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        kind: WaterPassKind,
        run_index: usize,
    ) -> Option<WaterStampToken> {
        if run_index == 0 {
            let begin = kind.base_query();
            self.write(encoder, begin);
            return Some(WaterStampToken::Fixed { end_query: begin + 1 });
        }
        let tag = self.node.load(std::sync::atomic::Ordering::Relaxed);
        let (extra_index, begin) = self
            .log
            .alloc_extra_water(self.query_capacity, kind.owner(), tag)?;
        self.mode.write(encoder, &self.set, begin);
        Some(WaterStampToken::Extra {
            extra_index,
            end_query: begin + 1,
        })
    }

    /// Closes a water render pass started with [`Self::begin_water_run`].
    pub(in crate::frame) fn end_water_run(&self, encoder: &mut wgpu::CommandEncoder, token: WaterStampToken) {
        match token {
            WaterStampToken::Fixed { end_query } => self.write(encoder, end_query),
            WaterStampToken::Extra {
                extra_index,
                end_query,
            } => {
                self.mode.write(encoder, &self.set, end_query);
                let tag = self.node.load(std::sync::atomic::Ordering::Relaxed);
                self.log.finish_extra_water(extra_index, tag);
            }
        }
    }

    /// Writes stamp `query` inside a render pass (`TIMESTAMP_QUERY_INSIDE_PASSES`).
    pub(in crate::frame) fn write_in_pass(&self, pass: &mut wgpu::RenderPass<'_>, query: u32) {
        pass.write_timestamp(&self.set, query);
        self.note(query, 1);
    }

    /// The raw query set for a module that writes stamps `first..first + count` itself (the probe
    /// update's stages, stochastic SSR's split): they are logged as written by the open node now.
    /// A module that writes outside its passes writes in [`Self::mode`].
    pub(in crate::frame) fn lend(&self, first: u32, count: u32) -> &wgpu::QuerySet {
        self.note(first, count);
        &self.set
    }

    /// How this frame's stamps are written (ADR-8828).
    pub(in crate::frame) fn mode(&self) -> crate::GpuTimestampMode {
        self.mode
    }
}

/// Raw timestamp readback retained by `GpuTimer` under `#[cfg(test)]` so GPU tests can verify
/// that resolved `GpuTimings::water_ms` matches the exact sum of actual GPU timestamp intervals.
#[cfg(test)]
pub(super) struct ResolvedTimestampsForTest {
    pub(super) stamps: Vec<u64>,
    pub(super) period: f32,
    pub(super) nodes: GpuStampNodes,
    pub(super) extra_water: Vec<ExtraWaterRun>,
}

/// Persistent per-frame GPU-timing state (`specs/13` § 11).
///
/// The query set and resolve buffer are reused every frame (submits on one
/// queue stay ordered) and grow on demand when interleaved water runs need
/// query pairs beyond `TIMESTAMP_QUERIES` (ADR-16620). The staging ring is
/// what the CPU maps, two frames late.
pub(super) struct GpuTimer {
    pub(super) set: wgpu::QuerySet,
    pub(super) resolve: wgpu::Buffer,
    /// Current query capacity of `set` and `resolve` (`>= TIMESTAMP_QUERIES`).
    pub(super) query_capacity: u32,
    pub(super) slots: [TimerSlot; crate::readback::READBACK_SLOTS],
    /// Which node wrote each stamp of the frame being recorded (ADR-5386).
    pub(super) log: std::sync::Arc<StampLog>,
    /// The frame dispatch's open-node tag (`FrameDispatch::stamp_node`) the stamps are tagged with.
    pub(super) node: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// How the stamps are written (ADR-8828); never `None` while the timer exists.
    pub(super) mode: crate::GpuTimestampMode,
    /// Last resolved raw timestamp readback for exact interval checks in tests.
    #[cfg(test)]
    pub(super) last_resolved: Option<ResolvedTimestampsForTest>,
}

impl GpuTimer {
    /// Writes the frame's last stamp ([`END_QUERY`]) after the frame closed its dispatch.
    pub(super) fn write_end(&self, encoder: &mut wgpu::CommandEncoder) {
        self.mode.write(encoder, &self.set, END_QUERY);
        self.log.note(END_QUERY, 1, super::frame_graph::STAMP_OUTSIDE);
    }
}

/// What [`FrameRenderer::last_extent`] reports: the last view's output and internal size and
/// how the internal image reached the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameExtent {
    /// Output (target) size, px.
    pub output: (u32, u32),
    /// Internal render size, px.
    pub internal: (u32, u32),
    /// `"native"`, `"TAAU"`, `"TSR"`, `"FSR 3"`, `"SGSR"` or `"bilinear"`.
    pub upscaler: &'static str,
    /// Why the internal size was chosen: `native`, `profile`, `user`, `agent` or `backing_scale`.
    pub resolution_reason: &'static str,
}

/// Named GPU pass timings of the last frame (milliseconds), when the device
/// supports `TIMESTAMP_QUERY` and timing was enabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct GpuTimings {
    /// Renderer frame index described by this sample; `None` before a sample exists.
    pub frame_id: Option<u64>,
    /// Process-wide publication identity; 0 before a sample exists. Readers consume it once.
    pub sample_id: u64,
    /// Shadow passes (cascades + atlas).
    pub shadows_ms: f32,
    /// Froxel cluster build.
    pub clusters_ms: f32,
    /// GPU irradiance probe update: trace, relocate, blend (0 when the probes are off or
    /// settled), plus the half-resolution screen lookup (DDGI's, or the baked volume's on a
    /// baked map: then this is the whole GI cost).
    pub gi_ms: f32,
    /// The probe update's stages: trace, relocate, irradiance blend, visibility blend, then
    /// the screen lookup (0 when the probes are off or settled).
    pub gi_stages_ms: [f32; 5],
    /// ReSTIR GI's history-confidence dispatches in ms: the retrace, the cell init, then up to six
    /// filter passes. Unused stages and devices without in-pass timestamps read zero.
    pub gi_confidence_stages_ms: [f32; 8],
    /// ReSTIR GI's temporal blend in ms, including any history shortening. Zero when untimed.
    pub gi_temporal_ms: f32,
    /// Depth prepass.
    pub prepass_ms: f32,
    /// Forward color pass, including the sky background before transparent meshes.
    pub forward_ms: f32,
    /// Guide interpolation, opacity shadow, fiber shading and resolve within the forward pass.
    pub hair_strands_ms: f32,
    /// Hi-Z build plus GPU frustum/occlusion cull (0 when the CPU path draws).
    pub cull_ms: f32,
    /// Screen-space ambient occlusion (0 when off).
    pub ssao_ms: f32,
    /// Screen-space contact shadows (0 when off).
    pub contact_shadows_ms: f32,
    /// Screen-space GI (0 when the pass is skipped).
    pub ssgi_ms: f32,
    /// Screen-space reflections and probe specular (0 when the pass is skipped).
    pub ssr_ms: f32,
    /// Stochastic SSR's trace inside [`Self::ssr_ms`]: the depth pyramid, the tile
    /// classification and the ray march (0 when the pass is skipped).
    pub sssr_trace_ms: f32,
    /// The part of [`Self::sssr_trace_ms`] before the ray march: the depth pyramid and the tile
    /// classification.
    pub sssr_classify_ms: f32,
    /// Stochastic SSR's denoiser inside [`Self::ssr_ms`]: reproject, prefilter and temporal
    /// resolve (0 when the pass is skipped). The rest of `ssr_ms` is the composite.
    pub sssr_denoise_ms: f32,
    /// Temporal upscale (0 when the frame is native resolution).
    pub taau_ms: f32,
    /// [`Self::taau_ms`] split at the temporal step's own stamps (ADR-10792): `[entry, velocity,
    /// resolve]`. `entry` runs from the outdoor composite's last stamp to the temporal step's
    /// first command (the command-buffer cut between them); `velocity` is the motion-vector pass
    /// (0 without TAA); `resolve` is the upscaler (TAAU, TSR, FSR 3, a vendor upscaler or the
    /// plain upsample). An SGSR frame upscales in the post stack and records no upscaler command
    /// here, yet `resolve` is not 0: it holds GPU work between two back-to-back stamps (0.35 ms at
    /// 1280x800 on RADV, not yet identified). All 0 on a frame that skips the temporal step.
    pub temporal_stages_ms: [f32; 3],
    /// Aerial perspective and atmosphere weather veil (0 when the LUT sky is off).
    /// The sky background is included in `forward_ms` (ADR-7963).
    pub atmosphere_ms: f32,
    /// Volumetric cloud march and composite (0 when clouds are off).
    pub clouds_ms: f32,
    /// Froxel volumetric fog (0 when off).
    pub fog_ms: f32,
    /// Whole scene section (shadows through the outdoor composite, before upscale).
    pub scene_ms: f32,
    /// After the upscale to the end of the frame encoder: translucent layers (VFX, water), the
    /// post stack (bloom, exposure, tonemap, grade) and the display-pass effects.
    pub post_ms: f32,
    /// Sum of every water render pass inside the frame's translucent steps (HDR and/or display
    /// pass, including interleaved runs separated by non-water layers; 0 when no active water
    /// layer draws; ADR-11579, ADR-16620). Inside [`Self::post_ms`].
    pub water_ms: f32,
    /// The whole frame encoder, first stamp to last (`scene + taau + post`).
    pub frame_ms: f32,
    /// The shared draw (terrain) inside the depth prepass (0 without in-pass timestamps).
    pub shared_prepass_ms: f32,
    /// The shared draw (terrain) inside the forward pass: the terrain's own colour cost,
    /// apart from the meshes drawn in the same pass (0 without in-pass timestamps).
    pub shared_forward_ms: f32,
    /// The shadow section per kind: sun cascades 0..3, then the local-light atlas.
    pub shadow_kind_ms: [f32; 5],
    /// The forward pass's translucent section: every glass pane (the own canopy included) and
    /// the other blended draws, after the opaque, terrain and sky draws and the refraction copy
    /// (0 without in-pass timestamps or blended draws; v0.1.17).
    pub forward_glass_ms: f32,
    /// The refraction copy of the opaque frame that glass reads (before
    /// [`Self::forward_glass_ms`], inside [`Self::forward_ms`]): one per frame, and none on a
    /// frame without a visible refracting draw (0 then; ADR-7986).
    pub refraction_copy_ms: f32,
    /// The glass front-layer pass (the nearest transmissive layer's depth and transmittance,
    /// after the refraction copy and before [`Self::forward_glass_ms`], inside
    /// [`Self::forward_ms`]; 0 on a frame without it; ADR-7986).
    pub glass_front_layer_ms: f32,
    /// Far-field canopy density clipmap fill pass (`canopy_medium.fill`, ADR-16450; 0 when off
    /// or no slabs were filled).
    pub canopy_medium_fill_ms: f32,
    /// Far-field canopy density clipmap derive and column pass (`canopy_medium.derive`,
    /// ADR-16450; 0 when off or no slabs were derived).
    pub canopy_medium_derive_ms: f32,
    /// Which frame-graph node's record site wrote each stamp of this sample, and the nodes the
    /// frame recorded (ADR-5386): read through [`Self::node_passes`] and [`Self::stamps`].
    pub stamp_nodes: GpuStampNodes,
}

/// Compact summary of contiguous extra water timestamp queries for one pass kind, kept inside
/// [`GpuStampNodes`] so `GpuTimings` stays `Copy` (ADR-16620).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ExtraWaterStampSpan {
    /// First query index (`>= TIMESTAMP_QUERIES`), or `0` when `queries == 0`.
    first_query: u16,
    /// Count of written extra queries in this span.
    queries: u16,
    /// Open-node tag recorded when these stamps were written; prefers any offending (non-owner)
    /// tag if mixed so site violations are never masked.
    tag: u8,
}

fn decode_node_tag(tag: u8) -> Option<BuiltinNode> {
    tag.checked_sub(super::frame_graph::STAMP_NODE_TAG)
        .and_then(|node| BuiltinNode::from_index(usize::from(node)))
}

fn merge_site_tag(current: u8, incoming: u8, owner: BuiltinNode) -> u8 {
    if incoming == 0 {
        return current;
    }
    if current == 0 {
        return incoming;
    }
    let current_ok = decode_node_tag(current).is_some_and(|node| node.site() == owner.site());
    let incoming_ok = decode_node_tag(incoming).is_some_and(|node| node.site() == owner.site());
    if current_ok && !incoming_ok {
        incoming
    } else {
        current
    }
}

fn summarize_extra_water_spans(runs: &[ExtraWaterRun]) -> (ExtraWaterStampSpan, ExtraWaterStampSpan) {
    let mut hdr = ExtraWaterStampSpan::default();
    let mut ldr = ExtraWaterStampSpan::default();
    for run in runs {
        let span = match run.owner {
            BuiltinNode::TranslucentHdr => &mut hdr,
            BuiltinNode::TranslucentLayers => &mut ldr,
            _ => continue,
        };
        let written_count = u16::from(run.begin_tag != 0) + u16::from(run.end_tag != 0);
        if written_count == 0 {
            continue;
        }
        if span.queries == 0 {
            span.first_query = u16::try_from(run.begin).unwrap_or(u16::MAX);
        }
        span.queries = span.queries.saturating_add(written_count);
        span.tag = merge_site_tag(span.tag, run.begin_tag, run.owner);
        span.tag = merge_site_tag(span.tag, run.end_tag, run.owner);
    }
    (hdr, ldr)
}

/// Which frame-graph node wrote each GPU timestamp of one [`GpuTimings`] sample, and which nodes
/// that frame recorded (ADR-5386). Empty (nothing written) without timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuStampNodes {
    tags: [u8; TIMESTAMP_QUERIES as usize],
    recorded: u32,
    extra_hdr_water: ExtraWaterStampSpan,
    extra_ldr_water: ExtraWaterStampSpan,
}

impl Default for GpuStampNodes {
    fn default() -> Self {
        Self {
            tags: [0; TIMESTAMP_QUERIES as usize],
            recorded: 0,
            extra_hdr_water: ExtraWaterStampSpan::default(),
            extra_ldr_water: ExtraWaterStampSpan::default(),
        }
    }
}

impl GpuStampNodes {
    /// No stamp was written (timing off, or no sample yet).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tags.iter().all(|&tag| tag == 0)
            && self.extra_hdr_water.queries == 0
            && self.extra_ldr_water.queries == 0
    }

    fn written(&self, query: u32) -> bool {
        self.tags.get(query as usize).is_some_and(|&tag| tag != 0)
    }

    fn recorded(&self, node: BuiltinNode) -> bool {
        self.recorded & (1 << node as u32) != 0
    }

    /// The node whose record site wrote `query`; `None` when it was written outside every node
    /// or never.
    fn written_in(&self, query: u32) -> Option<BuiltinNode> {
        let tag = *self.tags.get(query as usize)?;
        decode_node_tag(tag)
    }
}

/// One GPU-timed pass of the frame, named after the frame-graph node that records it
/// ([`GpuTimings::node_passes`], ADR-5386).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuNodePass {
    /// The built-in node ([`FrameStep::Builtin`] name) the interval is named after: the first of
    /// its nodes the frame recorded.
    pub node: &'static str,
    /// The timed interval: its [`GpuTimings::passes`] label, or `gi lookup` (the probe or baked
    /// irradiance screen lookup, which records in the `ssao` site).
    pub pass: &'static str,
    /// GPU time, ms.
    pub ms: f32,
}

/// One timestamp the frame wrote ([`GpuTimings::stamps`], ADR-5386).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuStamp {
    /// Query index in the frame's timestamp set.
    pub query: u32,
    /// The node whose interval the stamp bounds, or `frame` for the frame's first and last stamp.
    pub owner: &'static str,
    /// The node whose record site was open when the stamp was written (`None`: outside every node).
    pub written_in: Option<&'static str>,
    /// The stamp was written where it belongs: inside its owner's record site, or, for the
    /// frame's first and last stamp, outside every node.
    pub in_owner: bool,
}

/// The node whose interval each stamp bounds, by ranges of queries (ADR-5386). The frame's first
/// stamp (0) and [`END_QUERY`] are not listed: they bound the frame.
const STAMP_OWNERS: [(u32, u32, BuiltinNode); 28] = [
    (1, 1, BuiltinNode::Shadows),
    (SHADOW_KIND_QUERY_BASE, 5, BuiltinNode::Shadows),
    (CANOPY_QUERY_BASE, 3, BuiltinNode::Shadows),
    (2, 1, BuiltinNode::ClusterLights),
    (DDGI_QUERY_BASE, 2, BuiltinNode::GiProbes),
    (DDGI_STAGE_QUERY_BASE, 8, BuiltinNode::GiProbes),
    (3, 1, BuiltinNode::DepthPrepass),
    (SHARED_QUERY_BASE, 2, BuiltinNode::DepthPrepass),
    (4, 1, BuiltinNode::GpuCull),
    (CONTACT_QUERY, 1, BuiltinNode::Ssao),
    (DDGI_QUERY_BASE + 2, 2, BuiltinNode::Ssao),
    (GI_CONFIDENCE_QUERY_BASE, gi_stamps::COUNT, BuiltinNode::Ssao),
    (5, 1, BuiltinNode::ContactShadows),
    (6, 1, BuiltinNode::Forward),
    (SHARED_QUERY_BASE + 2, 2, BuiltinNode::Forward),
    (FORWARD_GLASS_QUERY_BASE, 2, BuiltinNode::Forward),
    (GLASS_SPLIT_QUERY_BASE, 4, BuiltinNode::Forward),
    (HAIR_QUERY_BASE, 2, BuiltinNode::OitAccum),
    (7, 1, BuiltinNode::Ssgi),
    (8, 1, BuiltinNode::Ssr),
    (SSSR_QUERY_BASE, 3, BuiltinNode::Ssr),
    (OUTDOOR_QUERY_BASE, 2, BuiltinNode::Atmosphere),
    (OUTDOOR_QUERY_BASE + 2, 2, BuiltinNode::Clouds),
    (OUTDOOR_QUERY_BASE + 4, 3, BuiltinNode::Fog),
    (9, 1, BuiltinNode::Taau),
    (TEMPORAL_QUERY_BASE, 2, BuiltinNode::Taau),
    (WATER_HDR_QUERY_BASE, 2, BuiltinNode::TranslucentHdr),
    (WATER_LDR_QUERY_BASE, 2, BuiltinNode::TranslucentLayers),
];

fn stamp_owner(query: u32) -> Option<BuiltinNode> {
    STAMP_OWNERS
        .iter()
        .find(|(first, count, _)| (*first..first + count).contains(&query))
        .map(|row| row.2)
}

/// The GPU-timed passes in frame order (ADR-5386): label, the nodes it may be named after (the
/// first one the frame recorded names it), and the stamp that closes it (a pass whose closing
/// stamp was not written is not reported).
const NODE_PASSES: [(&str, &[BuiltinNode], u32); 17] = [
    ("shadows", &[BuiltinNode::Shadows], 1),
    ("clusters", &[BuiltinNode::ClusterLights], 2),
    ("gi probes", &[BuiltinNode::GiProbes], DDGI_QUERY_BASE + 1),
    ("prepass", &[BuiltinNode::DepthPrepass], 3),
    ("cull", &[BuiltinNode::GpuCull], 4),
    ("ssao", &[BuiltinNode::Ssao], CONTACT_QUERY),
    ("gi lookup", &[BuiltinNode::Ssao], DDGI_QUERY_BASE + 3),
    (
        "contact shadows",
        &[BuiltinNode::ContactShadows, BuiltinNode::SunShadowTrace],
        5,
    ),
    ("forward", &[BuiltinNode::Forward], 6),
    ("ssgi", &[BuiltinNode::Ssgi], 7),
    ("ssr", &[BuiltinNode::Ssr], 8),
    ("atmosphere", &[BuiltinNode::Atmosphere], OUTDOOR_QUERY_BASE + 1),
    ("clouds", &[BuiltinNode::Clouds], OUTDOOR_QUERY_BASE + 3),
    ("fog", &[BuiltinNode::Fog], OUTDOOR_QUERY_BASE + 5),
    ("taau", &[BuiltinNode::Taau, BuiltinNode::Velocity], 9),
    (
        "water",
        &[BuiltinNode::TranslucentHdr, BuiltinNode::TranslucentLayers],
        WATER_HDR_QUERY_BASE + 1,
    ),
    (
        "post",
        &[
            BuiltinNode::PostStack,
            BuiltinNode::TranslucentHdr,
            BuiltinNode::TranslucentLayers,
            BuiltinNode::ScalarOverlays,
            BuiltinNode::Gizmos,
        ],
        END_QUERY,
    ),
];

impl GpuTimings {
    /// Sum of the history-confidence dispatches, without the temporal blend they share with every
    /// other frame. `None` without a timed retrace, the first frame after a history reset included.
    #[must_use]
    pub fn gi_confidence_ms(&self) -> Option<f32> {
        self.stamp_nodes
            .written(GI_CONFIDENCE_QUERY_BASE + gi_stamps::RETRACE + 1)
            .then(|| self.gi_confidence_stages_ms.iter().sum())
    }

    /// The major passes by name, in frame order (the totals `scene_ms`/`frame_ms` and the
    /// sub-stage breakdowns are left out): the performance overlay's per-pass table and its
    /// agent method read this list.
    #[must_use]
    pub fn passes(self) -> [(&'static str, f32); 16] {
        [
            ("shadows", self.shadows_ms),
            ("clusters", self.clusters_ms),
            ("gi probes", self.gi_ms),
            ("prepass", self.prepass_ms),
            ("cull", self.cull_ms),
            ("ssao", self.ssao_ms),
            ("contact shadows", self.contact_shadows_ms),
            ("forward", self.forward_ms),
            ("ssgi", self.ssgi_ms),
            ("ssr", self.ssr_ms),
            ("atmosphere", self.atmosphere_ms),
            ("clouds", self.clouds_ms),
            ("fog", self.fog_ms),
            ("taau", self.taau_ms),
            ("water", self.water_ms),
            ("post", self.post_ms),
        ]
    }

    /// The GPU-timed passes named after the frame-graph nodes that record them, in frame (graph)
    /// order (ADR-5386). A pass is listed when the frame wrote its closing stamp and recorded one
    /// of its nodes; empty without timing. `gi probes` here is the probe update alone: the
    /// screen lookup that [`Self::gi_ms`] adds records in the `ssao` site and is listed there as
    /// `gi lookup`. `water` is placed at `translucent_hdr` (before `post`) on an HDR frame and at
    /// `translucent_layers` (after `post`) on a display-pass frame (ADR-11579).
    #[must_use]
    pub fn node_passes(&self) -> Vec<GpuNodePass> {
        let passes = self.passes();
        let lookup_ms = self.gi_stages_ms[4];
        let hdr_water = (self.stamp_nodes.written(WATER_HDR_QUERY_BASE + 1)
            || self.stamp_nodes.extra_hdr_water.queries >= 2)
            && self.stamp_nodes.recorded(BuiltinNode::TranslucentHdr);
        let ldr_water = !hdr_water
            && (self.stamp_nodes.written(WATER_LDR_QUERY_BASE + 1)
                || self.stamp_nodes.extra_ldr_water.queries >= 2)
            && self.stamp_nodes.recorded(BuiltinNode::TranslucentLayers);
        let mut out: Vec<GpuNodePass> = NODE_PASSES
            .iter()
            .filter_map(|&(pass, nodes, end)| {
                if pass == "water" {
                    return hdr_water.then_some(GpuNodePass {
                        node: BuiltinNode::TranslucentHdr.name(),
                        pass: "water",
                        ms: self.water_ms,
                    });
                }
                if !self.stamp_nodes.written(end) {
                    return None;
                }
                let node = nodes.iter().find(|node| self.stamp_nodes.recorded(**node))?;
                let ms = match pass {
                    "gi probes" => (self.gi_ms - lookup_ms).max(0.0),
                    "gi lookup" => lookup_ms,
                    label => passes
                        .iter()
                        .find(|(name, _)| *name == label)
                        .map_or(0.0, |p| p.1),
                };
                Some(GpuNodePass {
                    node: node.name(),
                    pass,
                    ms,
                })
            })
            .collect();
        if ldr_water {
            out.push(GpuNodePass {
                node: BuiltinNode::TranslucentLayers.name(),
                pass: "water",
                ms: self.water_ms,
            });
        }
        out
    }

    /// Every timestamp the sample's frame wrote, by query, with the node whose interval it bounds
    /// and the node whose record site wrote it (ADR-5386). A stamp with `in_owner: false` was
    /// written outside its node: its pass time mixes in another node's work.
    #[must_use]
    pub fn stamps(&self) -> Vec<GpuStamp> {
        let mut out: Vec<GpuStamp> = (0..TIMESTAMP_QUERIES)
            .filter(|&query| self.stamp_nodes.written(query))
            .map(|query| {
                let owner = stamp_owner(query);
                let written_in = self.stamp_nodes.written_in(query);
                let in_owner = match owner {
                    Some(owner) => written_in.is_some_and(|node| node.site() == owner.site()),
                    None => written_in.is_none(),
                };
                GpuStamp {
                    query,
                    owner: owner.map_or("frame", BuiltinNode::name),
                    written_in: written_in.map(BuiltinNode::name),
                    in_owner,
                }
            })
            .collect();
        let mut extras = [
            (self.stamp_nodes.extra_hdr_water, BuiltinNode::TranslucentHdr),
            (self.stamp_nodes.extra_ldr_water, BuiltinNode::TranslucentLayers),
        ];
        extras.sort_by_key(|(span, _)| span.first_query);
        for (span, owner) in extras {
            if span.queries == 0 {
                continue;
            }
            let written_in = decode_node_tag(span.tag);
            let in_owner = written_in.is_some_and(|node| node.site() == owner.site());
            let first = u32::from(span.first_query);
            let end = first.saturating_add(u32::from(span.queries));
            for query in first..end {
                out.push(GpuStamp {
                    query,
                    owner: owner.name(),
                    written_in: written_in.map(BuiltinNode::name),
                    in_owner,
                });
            }
        }
        out
    }

    /// `name 0.00 ms` for every timed pass, then the scene total.
    #[must_use]
    pub fn report(self) -> String {
        format!(
            "shadows {:.2} ms, clusters {:.2} ms, gi probes {:.2} ms, prepass {:.2} ms, cull {:.2} ms, ssao {:.2} ms, \
             contact shadows {:.2} ms, forward {:.2} ms, ssgi {:.2} ms, ssr {:.2} ms, atmosphere {:.2} ms, clouds {:.2} ms, \
             fog {:.2} ms, taau {:.2} ms, scene total {:.2} ms, water {:.2} ms, post {:.2} ms, frame {:.2} ms",
            self.shadows_ms,
            self.clusters_ms,
            self.gi_ms,
            self.prepass_ms,
            self.cull_ms,
            self.ssao_ms,
            self.contact_shadows_ms,
            self.forward_ms,
            self.ssgi_ms,
            self.ssr_ms,
            self.atmosphere_ms,
            self.clouds_ms,
            self.fog_ms,
            self.taau_ms,
            self.scene_ms,
            self.water_ms,
            self.post_ms,
            self.frame_ms
        )
    }
}

/// Fixed timestamp queries per frame: ten pass boundaries (ADR-027), three outdoor
/// begin/end pairs (atmosphere, clouds, fog), one stamp after the outdoor
/// composite that starts the upscale interval, and one at the end of the encoder; the
/// sub-stage stamps follow (canopy medium fill/derive stamps at 49..52, ADR-16450;
/// temporal split at 52..54, ADR-10792; first water pass HDR/LDR pairs at 54..58, ADR-11579;
/// strand OIT at 58..60, ADR-15941; ReSTIR GI at 60..72, ADR-17127).
/// Additional interleaved water passes allocate sequential pairs starting at
/// `TIMESTAMP_QUERIES` up to `MAX_FRAME_TIMESTAMP_QUERIES` (ADR-16620).
pub(super) const TIMESTAMP_QUERIES: u32 = GI_CONFIDENCE_QUERY_BASE + gi_stamps::COUNT;

/// In-pass ReSTIR GI stamps, at the offsets of `restir_gi::stamps` (ADR-17127).
pub(super) const GI_CONFIDENCE_QUERY_BASE: u32 = HAIR_QUERY_BASE + 2;

/// Optional bracket around desktop strand GPU work.
pub(super) const HAIR_QUERY_BASE: u32 = 58;

/// Upper bound on timestamp queries in one frame's query set (matches WebGPU's 4096-query limit
/// on `GPUQuerySet`).
pub(super) const MAX_FRAME_TIMESTAMP_QUERIES: u32 = 4096;

/// Maximum number of extra interleaved water passes (beyond one fixed HDR pair and one fixed
/// LDR pair) that `layer_count` translucent layers can produce in one frame, clamped to the
/// query-set limit.
pub(super) fn max_extra_water_runs(layer_count: usize) -> u32 {
    let max_pairs = ((MAX_FRAME_TIMESTAMP_QUERIES - TIMESTAMP_QUERIES) / 2) as usize;
    layer_count.saturating_sub(2).min(max_pairs) as u32
}

/// Computes the total water GPU duration (ms) across the fixed HDR/LDR water timestamp pairs
/// and any additional interleaved water runs recorded in the same frame (ADR-16620).
///
/// Tick deltas are accumulated in `u64` before converting with `period` (ns/tick) so summing
/// multiple runs avoids per-run float rounding drift. Unwritten or incomplete pairs and
/// out-of-range query indices contribute 0; reversed timestamps saturate to 0.
pub(super) fn resolve_water_ms(
    stamps: &[u64],
    period: f32,
    nodes: &GpuStampNodes,
    extra_water: &[ExtraWaterRun],
) -> f32 {
    let mut total_ticks = 0u64;
    let mut add_pair = |a: u32, b: u32| {
        if let (Some(&start), Some(&end)) = (stamps.get(a as usize), stamps.get(b as usize)) {
            total_ticks = total_ticks.saturating_add(end.saturating_sub(start));
        }
    };
    if nodes.written(WATER_HDR_QUERY_BASE) && nodes.written(WATER_HDR_QUERY_BASE + 1) {
        add_pair(WATER_HDR_QUERY_BASE, WATER_HDR_QUERY_BASE + 1);
    }
    if nodes.written(WATER_LDR_QUERY_BASE) && nodes.written(WATER_LDR_QUERY_BASE + 1) {
        add_pair(WATER_LDR_QUERY_BASE, WATER_LDR_QUERY_BASE + 1);
    }
    for run in extra_water {
        if run.begin_tag != 0 && run.end_tag != 0 {
            add_pair(run.begin, run.end);
        }
    }
    total_ticks as f32 * period / 1_000_000.0
}

/// Stamps around the dedicated water render pass inside `translucent_hdr` (`[before, after]`,
/// ADR-11579). Written only when an active water layer draws in the HDR pass.
pub(super) const WATER_HDR_QUERY_BASE: u32 = 54;

/// Stamps around the dedicated water render pass inside `translucent_layers` (`[before, after]`,
/// ADR-11579). Written only when an active water layer draws in the display pass.
pub(super) const WATER_LDR_QUERY_BASE: u32 = 56;

/// Stamps inside the upscale interval (16 to 9, ADR-10792): `[the temporal step's first command,
/// after the velocity pass (or right after the first when the step draws no velocity)]`. Written
/// on every timed frame that reaches the temporal step; an unwritten pair reads 0 in
/// [`GpuTimings::temporal_stages_ms`].
pub(super) const TEMPORAL_QUERY_BASE: u32 = 52;

/// Stamps around the far-field canopy density clipmap compute passes (`[before fill, between
/// fill and derive, after derive]`, ADR-16450). Written inside `FrameSite::Shadows`.
pub(super) const CANOPY_QUERY_BASE: u32 = 49;

/// Stamps around the refraction copy and the glass front-layer pass, between the forward pass's
/// opaque part and its translucent section: `[before copy, after copy, before front layer, after
/// front layer]` (ADR-7986). Written on the encoder, only on frames that refract.
pub(super) const GLASS_SPLIT_QUERY_BASE: u32 = 45;

/// In-pass stamps around the forward pass's translucent section (every glass pane, the own
/// canopy included, and the other blended draws; `forward_glass`): `[before, after]`. Written
/// only when the device has `TIMESTAMP_QUERY_INSIDE_PASSES`, else both after the pass (0 ms).
pub(super) const FORWARD_GLASS_QUERY_BASE: u32 = 43;

/// Probe update stages: trace, relocate, irradiance blend, visibility blend (2 each).
pub(super) const DDGI_STAGE_QUERY_BASE: u32 = 32;

/// Stamps around the GPU irradiance probe update (inside the cluster interval; after the contact-shadow stamp, 27).
pub(super) const DDGI_QUERY_BASE: u32 = 28;

/// Stochastic SSR's split of the reflection slot: after the classification, after the trace,
/// after the denoiser (40-42, after the probe stamps 28-39). Written next to slot 7 when the
/// pass does not run.
pub(super) const SSSR_QUERY_BASE: u32 = 40;

/// The stamp recorded last in the frame encoder.
pub(super) const END_QUERY: u32 = 17;

/// In-pass stamps around the shared draw (terrain) in the depth prepass and the
/// forward pass: `[before depth, after depth, before colour, after colour]`. Written only
/// when the device has `TIMESTAMP_QUERY_INSIDE_PASSES`.
pub(super) const SHARED_QUERY_BASE: u32 = 18;

/// One stamp at the start of each shadow kind (cascades 0..3, then the local atlas); the
/// shadow section's end stamp (slot 1) closes the last.
pub(super) const SHADOW_KIND_QUERY_BASE: u32 = 22;

/// First outdoor query slot.
pub(super) const OUTDOOR_QUERY_BASE: u32 = 10;

/// Stamp between the SSAO and the contact-shadow dispatches (the interval up to slot 5 is
/// the contact-shadow pass).
pub(super) const CONTACT_QUERY: u32 = 27;

/// Begin slot for an outdoor pass name; the end slot is the next one.
pub(super) fn outdoor_query_slot(name: &str) -> u32 {
    OUTDOOR_QUERY_BASE
        + match name {
            "atmosphere" => 0,
            "clouds" => 2,
            _ => 4,
        }
}

/// CPU phase times for the last [`FrameRenderer::render_into`].
///
/// `total_ms` is the wall time of that call. It does not include a caller's
/// `wait_idle` (benchmarks add that so the wall number includes the GPU) and
/// it does not include present (headless targets do not present; the window
/// path times present separately).
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameCpuTimings {
    /// Renderer frame index described by this sample; `None` before a sample exists.
    pub frame_id: Option<u64>,
    /// Process-wide publication identity; 0 before a sample exists. Readers consume it once.
    pub sample_id: u64,
    /// Recording command buffers. `total_ms - submit_ms - readback_ms`.
    pub encode_ms: f32,
    /// Time to finish the last command-buffer segment, wait for the encode workers'
    /// segments, and `queue.submit` them.
    pub submit_ms: f32,
    /// Non-blocking map pump (`poll(Poll)` and copying a ready slot).
    pub readback_ms: f32,
    /// Present is not part of `render_into`. Always 0.
    pub present_ms: f32,
    /// Wall time of `render_into`.
    pub total_ms: f32,
    /// `queue.submit` calls inside `render_into`. A steady frame is 1.
    pub submits: u32,
}

/// CPU time (ms) of the last [`FrameRenderer::render_into`]'s sun- and local-shadow work on
/// the frame thread, timed with [`std::time::Instant`] (no tracing subscriber needed), for
/// frame summaries and benches. Recording only: the command buffers are finished on the
/// encode workers ([`FrameCpuTimings::submit_ms`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShadowCpuTimings {
    /// The whole shadow plan phase: caster bounds, cascade masks and footprints, the page and
    /// atlas caches, the shared draw's prepare and the per-page caster lists.
    pub plan_ms: f32,
    /// Of [`Self::plan_ms`]: the shared draw's (terrain's) prepare, which also stages its
    /// camera passes (selection, per-cascade node lists, hole cut, uploads).
    pub shared_prepare_ms: f32,
    /// Of [`Self::plan_ms`]: the per-page caster lists.
    pub caster_lists_ms: f32,
    /// The instanced caster and depth-prepass lists, grouped and staged.
    pub instance_lists_ms: f32,
    /// The visibility-buffer casters' per-job cluster cull.
    pub vis_cull_ms: f32,
    /// Recording each shadow pass: sun cascades 0..3, then the local-light atlas (with the
    /// near sun tile).
    pub encode_ms: [f32; 5],
    /// The translucent (tinted) shadow maps.
    pub translucent_ms: f32,
}

impl ShadowCpuTimings {
    /// Everything above except the instance lists (shared with the depth prepass).
    #[must_use]
    pub fn total_ms(&self) -> f32 {
        self.plan_ms + self.vis_cull_ms + self.encode_ms.iter().sum::<f32>() + self.translucent_ms
    }
}

/// Adds the time since `1` to `0` (ms) when dropped: times a scope with early exits.
pub(super) struct AddElapsedMs<'a>(pub(super) &'a mut f32, pub(super) std::time::Instant);

impl Drop for AddElapsedMs<'_> {
    fn drop(&mut self) {
        *self.0 += self.1.elapsed().as_secs_f32() * 1000.0;
    }
}

/// What the cached shadow maps redrew on the last frame.
///
/// Paging is off on the lab baseline, so every cascade is a full redraw and
/// `cascades_skipped` stays 0. Desktop High records per-page invalidation.
#[derive(Clone, Debug, Default)]
pub struct ShadowCacheReport {
    /// Pages whose casters moved, or every page of a cascade whose matrix changed.
    pub dirty_pages: Vec<crate::paged_shadow::PageId>,
    /// `true` when that cascade was cleared and redrawn as a whole.
    pub cascade_full_redraw: Vec<bool>,
    /// Local-light tiles whose caster volume changed.
    pub dirty_atlas_tiles: Vec<u32>,
    /// Atlas tiles whose depth was redrawn. Once the cache is warm this matches
    /// [`Self::dirty_atlas_tiles`]; the first frame draws every allocated tile.
    pub atlas_tiles_drawn: u32,
    /// Cascades left untouched because nothing in them moved.
    pub cascades_skipped: u32,
    /// The local atlas was reused from the previous frame.
    pub atlas_skipped: bool,
    /// Per-page caster lists rebuilt on the CPU this frame (0 for a held camera whose lists
    /// are cached; every drawn page on the first frame or after a caster moved).
    pub caster_lists_rebuilt: u32,
    /// Per sun cascade (kept, not redrawn whole): mesh casters that moved, appeared and
    /// disappeared this frame — what dirtied its pages.
    pub caster_events: Vec<[u32; 3]>,
    /// Shadow jobs recorded per kind (cascades 0..3, then the local atlas): a whole
    /// cascade or tile is one job, a redrawn page one each.
    pub jobs_per_kind: [u32; 5],
    /// What the shared draw (terrain) did per cascade: 0 nothing, 1 the whole cascade,
    /// 2 only the region under redrawn mesh pages.
    pub shared_per_cascade: [u8; 4],
    /// Alpha-blended and transmissive draws casting a translucent (tinted) shadow this frame.
    pub translucent_casters: u32,
    /// Translucency map passes recorded (one per translucent cascade, one for the atlas).
    pub translucent_passes: u32,
    /// Translucent caster draws over those passes (depth and transmittance sweeps).
    pub translucent_draws: u32,
    /// Groups of thick glass whose bent sunlight was traced this frame
    /// ([`crate::FrameQuality::glass_caustics`]).
    pub caustic_groups: u32,
    /// Shadow render passes recorded this frame (one per cascade or atlas that drew
    /// anything). 0 on a held frame whose cascades and atlas are all retained.
    pub shadow_passes: u32,
    /// The near sun tile (ADR-164) is live this frame: the profile has one and a mesh lies
    /// within its range, so mesh receivers there sample it.
    pub near_sun_tile: bool,
    /// The near sun tile was redrawn this frame (`false` when its last draw still holds).
    pub near_sun_tile_drawn: bool,
    /// What the dynamic-caster shadow class did this frame (ADR-2028).
    pub dynamic: crate::foliage_wind::DynamicCasterReport,
    /// Casters admitted to the page caches whose entities carry
    /// `regia_scene::components::Static` and whose draws are static-eligible
    /// ([`crate::static_batch_eligible`]: rigid and drawn whole; `specs/14` A1). A diagnostic:
    /// they cache exactly like other casters (ADR-5906).
    pub static_casters: u32,
    /// Caster draws over this frame's local-light atlas jobs (the sum of their caster lists'
    /// lengths). A light's face draws only the casters that reach the light's sphere and the
    /// face's frustum (ADR-7986); tiles the plan names no light for draw every caster.
    pub atlas_caster_draws: u32,
    /// Tiles of dirty lights kept this frame because no moved caster reaches them (a mover
    /// under a point light redraws the faces it is in, not all six; ADR-7986).
    pub atlas_faces_kept: u32,
    /// Caster draws per sun cascade this frame (the sum of its jobs' caster lists): a caster
    /// over several redrawn pages is drawn once per page (ADR-7986).
    pub sun_caster_draws: [u32; 4],
    /// Mesh casters drawn into each sun cascade's caster lists this frame (those whose cascade
    /// mask includes it; 0 past the active cascades or without a sun shadow). A caster in a
    /// sun-sealed cell (ADR-8414) counts in none.
    pub sun_casters_per_cascade: [u32; 4],
    /// The dynamic caster overlay is engaged this frame (ADR-10118): the sun cascades' static
    /// casters drew into the static depth layer, and the live map's pages under the moving casters
    /// were rebuilt from it with only those casters drawn. `false` while no caster moves.
    pub caster_overlay: bool,
    /// Sun pages the cached static layer redrew this frame. With the overlay idle they are the
    /// pages drawn into the live map, the same list as [`Self::dirty_pages`]; with it engaged a
    /// moving caster adds none after the frame it starts to move.
    pub static_dirty_pages: Vec<crate::paged_shadow::PageId>,
    /// Live-map sun pages rebuilt from the static layer with the overlay casters drawn over them
    /// (a cascade rebuilt whole lists no page here; see [`Self::overlay_jobs`]).
    pub overlay_pages: Vec<crate::paged_shadow::PageId>,
    /// Overlay jobs per sun cascade: one per rebuilt page, or one for a cascade rebuilt whole.
    pub overlay_jobs: [u32; 4],
    /// Casters in the overlay this frame (they moved, and have not held still for 60 updates).
    pub overlay_casters: u32,
    /// Casters that started to move and left the static layer this frame.
    pub overlay_demoted: u32,
    /// Casters that left the overlay this frame (held still, left the scene or became
    /// ineligible): their pages are rebuilt and they rejoin the static layer.
    pub overlay_released: u32,
    /// Caster draws per sun cascade into the static layer (or the live map while the overlay is
    /// idle): [`Self::sun_caster_draws`] without the overlay draws.
    pub sun_static_caster_draws: [u32; 4],
    /// Caster draws per sun cascade in the overlay jobs (each overlay caster once per rebuilt
    /// page it touches).
    pub sun_overlay_caster_draws: [u32; 4],
    /// Bytes of the static depth layer (one depth texture per active cascade); 0 until a caster
    /// first moves.
    pub overlay_static_bytes: u64,
    /// Extra directional shadow cascades redrawn whole this frame (ADR-16567).
    pub extra_cascades_drawn: u32,
    /// Extra directional shadow cascades kept untouched from the page cache this frame.
    pub extra_cascades_skipped: u32,
    /// Dirty pages redrawn in kept extra directional cascades (`cascade` is the flat extra
    /// cascade index `0..MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES`).
    pub extra_dirty_pages: Vec<crate::paged_shadow::PageId>,
    /// What the shared draw (terrain/grass) did per extra directional cascade: 0 nothing, 1 whole
    /// cascade, 2 only the region under redrawn mesh pages.
    pub shared_per_extra_cascade: [u8; crate::MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES],
}

/// Which screen-space passes the last frame recorded into its encoder.
///
/// Set where each pass is encoded, so a test can tell a skipped pass from a cheap
/// one without reading GPU timestamps (single stamps move by more than a skip on a
/// shared or loaded device).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScreenPassReport {
    /// The SSAO / GTAO pass was dispatched (a held view reuses last frame's AO).
    pub ssao: bool,
    /// The SSGI bounce was gathered (a held Desktop High view reuses its gather).
    pub ssgi_gather: bool,
    /// The SSGI bounce was composited onto this frame's colour (half-resolution
    /// upsample, or the full-resolution pass that gathers and composites in one).
    pub ssgi_composite: bool,
    /// The full-resolution SSR march was recorded.
    pub ssr: bool,
    /// Stochastic SSR was recorded.
    pub sssr: bool,
    /// The previous SSGI/SSR composite was served from the static-screen cache.
    pub screen_cache_hit: bool,
}

impl FrameRenderer {
    /// Publishes `timings` as if a timestamp readback had resolved them (unit tests of the
    /// timing consumers, which run without a device).
    #[cfg(test)]
    pub(crate) fn publish_gpu_timings_for_test(&mut self, frame_ms: f32) -> u64 {
        let sample_id = next_timing_sample_id();
        self.last_timings = GpuTimings {
            frame_id: Some(self.frame_index),
            sample_id,
            frame_ms,
            ..GpuTimings::default()
        };
        sample_id
    }

    /// Enables or disables per-pass GPU timing (requires `TIMESTAMP_QUERY`). The timer writes its
    /// stamps in the device's [`RenderCapabilities::timestamp_mode`](crate::RenderCapabilities::timestamp_mode)
    /// (ADR-8828): between passes where the encoder feature exists, at pass boundaries on a
    /// device with `TIMESTAMP_QUERY` alone. On Metal with `TIMESTAMP_QUERY` alone (Apple GPUs) the
    /// mode is `None` and timing stays off (ADR-10943).
    pub fn set_gpu_timing(&mut self, device: &RenderDevice, enabled: bool) {
        // A running timer stays as it is (a forced mode included).
        if enabled && self.gpu_timer.is_some() {
            return;
        }
        let mode = if enabled {
            device.capabilities.timestamp_mode
        } else {
            crate::GpuTimestampMode::None
        };
        self.start_gpu_timer(device, mode);
    }

    /// Per-pass GPU timing in a chosen [`GpuTimestampMode`](crate::GpuTimestampMode) (ADR-8828): a test
    /// or diagnostic override that times a device that writes between passes at pass boundaries
    /// instead, the way a device with `TIMESTAMP_QUERY` alone is timed. A running timer in another
    /// mode is released first; `GpuTimestampMode::None` turns timing off. A mode the device cannot
    /// run ([`GpuTimestampMode::supported_on`](crate::GpuTimestampMode::supported_on): its features,
    /// and no pass boundaries on Metal, ADR-10943) is refused: timing is left off and `false` is
    /// returned. Returns whether timing is on in `mode`.
    pub fn set_gpu_timing_mode(&mut self, device: &RenderDevice, mode: crate::GpuTimestampMode) -> bool {
        if !mode.supported_on(device.capabilities.backend, device.device.features()) {
            self.release_timer(device);
            return false;
        }
        self.start_gpu_timer(device, mode);
        mode.is_timed() && self.gpu_timestamp_mode() == mode
    }

    /// The mode the running GPU timer writes its stamps in; `GpuTimestampMode::None` when timing is
    /// off (ADR-8828).
    #[must_use]
    pub fn gpu_timestamp_mode(&self) -> crate::GpuTimestampMode {
        self.gpu_timer
            .as_ref()
            .map_or(crate::GpuTimestampMode::None, |timer| timer.mode)
    }

    fn required_timer_queries(&self) -> u32 {
        TIMESTAMP_QUERIES + max_extra_water_runs(self.translucent.len()) * 2
    }

    /// Grows the GPU timer's query set, resolve buffer, and any idle staging slots when the
    /// installed translucent layers could produce more interleaved water passes than the current
    /// capacity holds (ADR-16620).
    pub(super) fn ensure_water_query_capacity(&mut self, device: &wgpu::Device) {
        let needed = self.required_timer_queries();
        let Some(timer) = self.gpu_timer.as_mut() else {
            return;
        };
        if timer.query_capacity < needed {
            let new_cap = needed.min(MAX_FRAME_TIMESTAMP_QUERIES);
            timer.set = device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("frame timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: new_cap,
            });
            timer.resolve = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("timestamp resolve"),
                size: u64::from(new_cap) * 8,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            timer.query_capacity = new_cap;
        }
        let required_bytes = u64::from(timer.query_capacity) * 8;
        for (index, slot) in timer.slots.iter_mut().enumerate() {
            if slot.state.load(std::sync::atomic::Ordering::Acquire) == crate::readback::ST_IDLE
                && slot.staging.size() < required_bytes
            {
                slot.staging = create_timer_staging(device, index, timer.query_capacity);
            }
        }
    }

    /// Creates the timer in `mode` (replacing one in another mode), or releases it for `None`.
    pub(super) fn start_gpu_timer(&mut self, device: &RenderDevice, mode: crate::GpuTimestampMode) {
        if self.gpu_timer.as_ref().is_some_and(|timer| timer.mode != mode) {
            self.release_timer(device);
            // The copied slot belonged to the released timer.
            self.pending_timer_slot = None;
        }
        if mode.is_timed() && self.gpu_timer.is_none() {
            let capacity = self.required_timer_queries().min(MAX_FRAME_TIMESTAMP_QUERIES);
            let set = device.device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("frame timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: capacity,
            });
            let resolve = device.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("timestamp resolve"),
                size: u64::from(capacity) * 8,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let slot = |index: usize| TimerSlot {
                staging: create_timer_staging(&device.device, index, capacity),
                state: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(crate::readback::ST_IDLE)),
                submitted_frame: 0,
                used_queries: TIMESTAMP_QUERIES,
                nodes: GpuStampNodes::default(),
                extra_water: Vec::new(),
            };
            self.gpu_timer = Some(GpuTimer {
                set,
                resolve,
                query_capacity: capacity,
                slots: [slot(0), slot(1), slot(2)],
                log: std::sync::Arc::new(StampLog::new()),
                node: self.extension_passes.dispatch.stamp_node(),
                mode,
                #[cfg(test)]
                last_resolved: None,
            });
        }
        if !mode.is_timed() {
            self.release_timer(device);
        }
    }

    /// Takes over another renderer's GPU timer (a shader rebuild, ADR-1552): its stamps are tagged
    /// by this renderer's frame dispatch from now on (ADR-5386).
    pub(super) fn adopt_timer(&mut self, timer: Option<GpuTimer>) {
        self.gpu_timer = timer;
        if let Some(timer) = self.gpu_timer.as_mut() {
            timer.node = self.extension_passes.dispatch.stamp_node();
        }
    }

    /// Unmaps any ready timestamp slot and drops the query state.
    pub(super) fn release_timer(&mut self, device: &RenderDevice) {
        let Some(timer) = self.gpu_timer.take() else {
            return;
        };
        // Disable is not the frame path. A slot still in flight has to finish
        // before its buffer can be unmapped; count that wait.
        if timer.slots.iter().any(|slot| {
            let state = slot.state.load(std::sync::atomic::Ordering::Acquire);
            state == crate::readback::ST_INFLIGHT || state == crate::readback::ST_READY
        }) {
            let _ = device.tracked().poll(wgpu::PollType::wait_indefinitely());
        }
        for slot in &timer.slots {
            if slot.state.load(std::sync::atomic::Ordering::Acquire) == crate::readback::ST_READY {
                slot.staging.unmap();
            }
        }
    }

    /// Index of an idle timestamp slot, stamped with the current frame.
    pub(super) fn acquire_timer_slot(&mut self) -> Option<usize> {
        let frame = self.frame_index;
        let timer = self.gpu_timer.as_mut()?;
        let index = timer.slots.iter().position(|slot| {
            slot.state.load(std::sync::atomic::Ordering::Acquire) == crate::readback::ST_IDLE
        })?;
        timer.slots[index].submitted_frame = frame;
        Some(index)
    }

    /// Maps the timestamp slot copied by the scene submit.
    ///
    /// Does nothing unless GPU timing is on. The frame path reads the slot in
    /// [`Self::collect_timings`] with [`crate::readback::READBACK_LATENCY`]
    /// (two frames). A pixel read that already waited passes latency 0.
    pub(super) fn map_timer_slot(&mut self) {
        let Some(index) = self.pending_timer_slot.take() else {
            return;
        };
        if self.gpu_timer.is_none() {
            return;
        }
        let Some(slot) = self.gpu_timer.as_ref().and_then(|timer| timer.slots.get(index)) else {
            return;
        };
        let state = std::sync::Arc::clone(&slot.state);
        state.store(crate::readback::ST_INFLIGHT, std::sync::atomic::Ordering::Release);
        crate::frame_stats::note_map_async();
        slot.staging
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                crate::readback::store_map_result(&state, result.is_ok());
            });
    }

    /// Copies timestamp slots that are mapped and at least `latency` frames old.
    ///
    /// `render_into` passes [`crate::readback::READBACK_LATENCY`]. A pixel read
    /// that already called `poll(Wait)` passes `0`: the map callback has run,
    /// and holding the sample for two more frames would report zeros to a
    /// one-frame capture.
    pub(super) fn collect_timings(&mut self, device: &RenderDevice, latency: u64) {
        let _span = tracing::info_span!("collect_gpu_timings").entered();
        let frame = self.frame_index;
        let newest = {
            let Some(timer) = self.gpu_timer.as_mut() else {
                return;
            };
            let mut ready = Vec::new();
            for (index, slot) in timer.slots.iter().enumerate() {
                let state = slot.state.load(std::sync::atomic::Ordering::Acquire);
                if state == crate::readback::ST_FAILED {
                    slot.state
                        .store(crate::readback::ST_IDLE, std::sync::atomic::Ordering::Release);
                    continue;
                }
                if crate::readback::slot_is_consumable(state, slot.submitted_frame, frame, latency) {
                    ready.push((slot.submitted_frame, index));
                }
            }
            ready.sort_by_key(|pair| pair.0);
            let mut newest = None;
            #[cfg(test)]
            let mut last_resolved = None;
            for (_, index) in ready {
                let slot = &timer.slots[index];
                let byte_len =
                    (u64::from(slot.used_queries.max(TIMESTAMP_QUERIES)) * 8).min(slot.staging.size());
                let Ok(mapped) = slot.staging.slice(..byte_len).get_mapped_range() else {
                    slot.state
                        .store(crate::readback::ST_IDLE, std::sync::atomic::Ordering::Release);
                    continue;
                };
                let stamps: Vec<u64> = mapped
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|c| u64::from_le_bytes(*c))
                    .collect();
                drop(mapped);
                slot.staging.unmap();
                slot.state
                    .store(crate::readback::ST_IDLE, std::sync::atomic::Ordering::Release);
                if stamps.len() < TIMESTAMP_QUERIES as usize {
                    continue;
                }
                // Spec 54 § 2.3 (ADR-2307): the end stamp resolved, so every pass of that frame
                // finished on the GPU; the breadcrumbs reuse this query set.
                if stamps[END_QUERY as usize] != 0 {
                    crate::breadcrumbs::global().note_resolved_frame(slot.submitted_frame);
                }
                let period = device.queue.get_timestamp_period();
                let ms =
                    |a: usize, b: usize| stamps[b].saturating_sub(stamps[a]) as f32 * period / 1_000_000.0;
                let written_ms = |a: u32, b: u32| {
                    if slot.nodes.written(a) && slot.nodes.written(b) {
                        ms(a as usize, b as usize)
                    } else {
                        0.0
                    }
                };
                let water_ms = resolve_water_ms(&stamps, period, &slot.nodes, &slot.extra_water);
                #[cfg(test)]
                {
                    last_resolved = Some(ResolvedTimestampsForTest {
                        stamps: stamps.clone(),
                        period,
                        nodes: slot.nodes,
                        extra_water: slot.extra_water.clone(),
                    });
                }
                let gi_stage = |offset| {
                    let start = GI_CONFIDENCE_QUERY_BASE + offset;
                    written_ms(start, start + 1)
                };
                newest = Some(GpuTimings {
                    gi_confidence_stages_ms: std::array::from_fn(|index| match index {
                        0 => gi_stage(gi_stamps::RETRACE),
                        1 => gi_stage(gi_stamps::INIT),
                        _ => gi_stage(gi_stamps::FILTER + index as u32 - 2),
                    }),
                    gi_temporal_ms: gi_stage(gi_stamps::TEMPORAL),
                    frame_id: Some(slot.submitted_frame),
                    sample_id: next_timing_sample_id(),
                    shadows_ms: ms(0, 1),
                    clusters_ms: (ms(1, 2) - ms(DDGI_QUERY_BASE as usize, DDGI_QUERY_BASE as usize + 1))
                        .max(0.0),
                    gi_stages_ms: {
                        let b = DDGI_STAGE_QUERY_BASE as usize;
                        let stage = |k: usize| ms(b + 2 * k, b + 2 * k + 1);
                        [
                            stage(0),
                            stage(1),
                            stage(2),
                            stage(3),
                            ms(DDGI_QUERY_BASE as usize + 2, DDGI_QUERY_BASE as usize + 3),
                        ]
                    },
                    gi_ms: ms(DDGI_QUERY_BASE as usize, DDGI_QUERY_BASE as usize + 1)
                        + ms(DDGI_QUERY_BASE as usize + 2, DDGI_QUERY_BASE as usize + 3),
                    prepass_ms: ms(2, 3),
                    cull_ms: ms(3, 4),
                    ssao_ms: (ms(4, CONTACT_QUERY as usize)
                        - ms(DDGI_QUERY_BASE as usize + 2, DDGI_QUERY_BASE as usize + 3))
                    .max(0.0),
                    contact_shadows_ms: ms(CONTACT_QUERY as usize, 5),
                    forward_ms: ms(5, 6),
                    ssgi_ms: ms(6, 7),
                    ssr_ms: ms(7, 8),
                    sssr_trace_ms: ms(7, SSSR_QUERY_BASE as usize + 1),
                    sssr_classify_ms: ms(7, SSSR_QUERY_BASE as usize),
                    sssr_denoise_ms: ms(SSSR_QUERY_BASE as usize + 1, SSSR_QUERY_BASE as usize + 2),
                    atmosphere_ms: ms(10, 11),
                    clouds_ms: ms(12, 13),
                    fog_ms: ms(14, 15),
                    taau_ms: ms(16, 9),
                    temporal_stages_ms: if slot.nodes.written(TEMPORAL_QUERY_BASE)
                        && slot.nodes.written(TEMPORAL_QUERY_BASE + 1)
                    {
                        [
                            ms(16, TEMPORAL_QUERY_BASE as usize),
                            ms(TEMPORAL_QUERY_BASE as usize, TEMPORAL_QUERY_BASE as usize + 1),
                            ms(TEMPORAL_QUERY_BASE as usize + 1, 9),
                        ]
                    } else {
                        [0.0; 3]
                    },
                    scene_ms: ms(0, 16),
                    post_ms: ms(9, END_QUERY as usize),
                    hair_strands_ms: written_ms(HAIR_QUERY_BASE, HAIR_QUERY_BASE + 1),
                    water_ms,
                    frame_ms: ms(0, END_QUERY as usize),
                    shared_prepass_ms: ms(SHARED_QUERY_BASE as usize, SHARED_QUERY_BASE as usize + 1),
                    shared_forward_ms: ms(SHARED_QUERY_BASE as usize + 2, SHARED_QUERY_BASE as usize + 3),
                    shadow_kind_ms: std::array::from_fn(|k| {
                        let start = SHADOW_KIND_QUERY_BASE as usize + k;
                        let end = if k < 4 { start + 1 } else { 1 };
                        ms(start, end)
                    }),
                    forward_glass_ms: ms(
                        FORWARD_GLASS_QUERY_BASE as usize,
                        FORWARD_GLASS_QUERY_BASE as usize + 1,
                    ),
                    // Written only on frames that refract: an unwritten pair reads 0.
                    refraction_copy_ms: written_ms(GLASS_SPLIT_QUERY_BASE, GLASS_SPLIT_QUERY_BASE + 1),
                    glass_front_layer_ms: written_ms(GLASS_SPLIT_QUERY_BASE + 2, GLASS_SPLIT_QUERY_BASE + 3),
                    canopy_medium_fill_ms: written_ms(CANOPY_QUERY_BASE, CANOPY_QUERY_BASE + 1),
                    canopy_medium_derive_ms: written_ms(CANOPY_QUERY_BASE + 1, CANOPY_QUERY_BASE + 2),
                    stamp_nodes: slot.nodes,
                });
            }
            #[cfg(test)]
            if last_resolved.is_some() {
                timer.last_resolved = last_resolved;
            }
            newest
        };
        if let Some(timings) = newest {
            self.canopy_medium
                .note_gpu_timings(timings.canopy_medium_fill_ms, timings.canopy_medium_derive_ms);
            self.last_timings = timings;
        }
    }
}

fn create_timer_staging(device: &wgpu::Device, index: usize, capacity: u32) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(match index {
            0 => "timestamp staging 0",
            1 => "timestamp staging 1",
            _ => "timestamp staging 2",
        }),
        size: u64::from(capacity) * 8,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    })
}

/// A renderer's process-unique identity: every `FrameRenderer` built (`new` or `Default`) takes
/// the next value, so a reader can tell a replaced renderer from the one it sampled before
/// (KI-RN-026, ADR-10193).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RendererInstance(u64);

impl Default for RendererInstance {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl FrameRenderer {
    /// This renderer's process-unique identity (never 0). Two renderers built in one process
    /// never share it; a shader-epoch rebuild keeps it, since the rebuilt renderer adopts the
    /// timestamp readbacks in flight. Pair a delayed reading (the GPU timings of a frame two
    /// renders back) with the renderer that drew that frame (KI-RN-026, ADR-10193).
    #[must_use]
    pub fn instance_id(&self) -> u64 {
        self.instance.0
    }
}

/// Unique timing publications also distinguish renderer replacements with equal frame indices.
pub(super) fn next_timing_sample_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Content identity and decisions for the last frame's static-screen reuse.
///
/// Pass dispatches remain in [`ScreenPassReport`]; a frozen resolve records no screen pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScreenReuseReport {
    /// Content identity of the submitted skin palettes associated with the frame's draws.
    /// Includes joint order, matrix bits, capped palette lengths and object keys; ignores
    /// allocation addresses. Zero when no draw has a palette. Diagnostic only, not a stable
    /// asset identifier. Folded and compute-skinned draws retain their submitted palettes.
    pub skin_content_key: u64,
    /// Consecutive frames whose complete screen key matched an available cached view.
    /// A changed palette resets this to zero even with a fixed camera and object transform.
    pub held_frames: u32,
    /// The half-resolution SSGI gather was reused while compositing the new frame.
    pub gather_reuse: bool,
    /// The converged temporal resolve served its previous output without resolving again.
    pub resolve_frozen: bool,
}

impl FrameRenderer {
    /// Content identity, held-frame age and reuse decisions for the last main-view frame.
    /// Texture views retain their own report and restore the main view's report afterward.
    #[must_use]
    pub fn screen_reuse_report(&self) -> ScreenReuseReport {
        self.screen_reuse_report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::frame_graph::{STAMP_NODE_TAG, STAMP_OUTSIDE};

    fn tag(node: BuiltinNode) -> u8 {
        STAMP_NODE_TAG + node as u8
    }

    /// A sample whose every stamp was written inside its owner's site, with every node recorded.
    fn clean() -> GpuTimings {
        let mut nodes = GpuStampNodes {
            recorded: u32::MAX >> 2,
            ..GpuStampNodes::default()
        };
        for query in 0..TIMESTAMP_QUERIES {
            nodes.tags[query as usize] = stamp_owner(query).map_or(STAMP_OUTSIDE, tag);
        }
        GpuTimings {
            stamp_nodes: nodes,
            ..GpuTimings::default()
        }
    }

    #[test]
    fn confidence_counts_only_dedicated_dispatches_of_a_timed_frame() {
        let mut gpu = clean();
        gpu.gi_temporal_ms = 5.0;
        gpu.gi_confidence_stages_ms = [0.125, 0.0625, 0.0625, 0.125, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(gpu.gi_confidence_ms(), Some(0.375));
        gpu.stamp_nodes.tags[(GI_CONFIDENCE_QUERY_BASE + gi_stamps::RETRACE + 1) as usize] = 0;
        assert_eq!(gpu.gi_confidence_ms(), None);
        assert_eq!(GpuTimings::default().gi_confidence_ms(), None);
    }

    #[test]
    fn every_stamp_but_the_frame_bounds_has_one_owner() {
        for query in 0..TIMESTAMP_QUERIES {
            let owners = STAMP_OWNERS
                .iter()
                .filter(|(first, count, _)| (*first..first + count).contains(&query))
                .count();
            let bound = query == 0 || query == END_QUERY;
            assert_eq!(owners, usize::from(!bound), "stamp {query}");
        }
    }

    #[test]
    fn every_timed_pass_label_has_a_node_pass_and_frame_step_labels_match() {
        let labels: Vec<&str> = NODE_PASSES.iter().map(|row| row.0).collect();
        for (label, _) in GpuTimings::default().passes() {
            assert!(labels.contains(&label), "{label}");
        }
        // A node a pass may be named after is timed under that label in FRAME_STEPS (or is a
        // node the label's interval also covers).
        for (label, nodes, _) in NODE_PASSES {
            let first = nodes[0].name();
            let timed = FRAME_STEPS.iter().any(|step| {
                matches!(step, FrameStep::Builtin { name, timing, .. }
                    if *name == first && (*timing == Some(label) || label == "gi lookup" || label == "water"))
            });
            assert!(timed, "{label}: {first}");
        }
    }

    #[test]
    fn a_clean_sample_names_its_passes_after_nodes_in_graph_order() {
        let gpu = clean();
        let passes = gpu.node_passes();
        assert_eq!(passes.len(), NODE_PASSES.len());
        let ranks: Vec<usize> = passes
            .iter()
            .map(|p| BuiltinNode::from_name_index(p.node).expect("a node"))
            .collect();
        assert!(ranks.windows(2).all(|w| w[0] <= w[1]), "{passes:?}");
        assert!(gpu.stamps().iter().all(|s| s.in_owner), "{:?}", gpu.stamps());
        assert_eq!(gpu.stamps().len(), TIMESTAMP_QUERIES as usize);
    }

    #[test]
    fn a_dropped_closing_stamp_drops_its_pass() {
        let mut gpu = clean();
        gpu.stamp_nodes.tags[7] = 0;
        assert!(!gpu.node_passes().iter().any(|p| p.pass == "ssgi"));
        assert!(gpu.node_passes().iter().any(|p| p.pass == "ssr"));
    }

    #[test]
    fn a_stamp_written_in_another_site_is_outside_its_node() {
        let mut gpu = clean();
        // The SSGI stamp written by the forward site.
        gpu.stamp_nodes.tags[7] = tag(BuiltinNode::Forward);
        let outside: Vec<GpuStamp> = gpu.stamps().into_iter().filter(|s| !s.in_owner).collect();
        assert_eq!(outside.len(), 1, "{outside:?}");
        assert_eq!(
            (outside[0].query, outside[0].owner, outside[0].written_in),
            (7, "ssgi", Some("forward"))
        );
        // Another node of the same site is still inside: the site records them together.
        let mut gpu = clean();
        gpu.stamp_nodes.tags[7] = tag(BuiltinNode::Ssr);
        assert!(gpu.stamps().iter().all(|s| s.in_owner));
        // A pass stamp written outside every node, and a frame bound written inside one.
        let mut gpu = clean();
        gpu.stamp_nodes.tags[1] = STAMP_OUTSIDE;
        gpu.stamp_nodes.tags[0] = tag(BuiltinNode::Shadows);
        let outside: Vec<u32> = gpu
            .stamps()
            .iter()
            .filter(|s| !s.in_owner)
            .map(|s| s.query)
            .collect();
        assert_eq!(outside, [0, 1]);
    }

    #[test]
    fn a_pass_takes_the_first_recorded_of_its_nodes() {
        let mut gpu = clean();
        gpu.stamp_nodes.recorded &= !(1 << BuiltinNode::ContactShadows as u32);
        gpu.stamp_nodes.recorded &= !(1 << BuiltinNode::PostStack as u32);
        let passes = gpu.node_passes();
        let node = |label: &str| passes.iter().find(|p| p.pass == label).map(|p| p.node);
        assert_eq!(node("contact shadows"), Some("sun_shadow_trace"));
        assert_eq!(node("post"), Some("translucent_hdr"));
        // A pass none of whose nodes recorded is not listed.
        gpu.stamp_nodes.recorded &= !(1 << BuiltinNode::Ssgi as u32);
        assert!(!gpu.node_passes().iter().any(|p| p.pass == "ssgi"));
    }

    #[test]
    fn gi_probes_is_the_update_and_the_lookup_is_its_own_pass() {
        let mut gpu = clean();
        gpu.gi_ms = 3.0;
        gpu.gi_stages_ms[4] = 1.0;
        let passes = gpu.node_passes();
        let ms = |label: &str| passes.iter().find(|p| p.pass == label).map(|p| (p.node, p.ms));
        assert_eq!(ms("gi probes"), Some(("gi_probes", 2.0)));
        assert_eq!(ms("gi lookup"), Some(("ssao", 1.0)));
    }

    #[test]
    fn the_temporal_split_stamps_belong_to_the_temporal_site_after_the_frame_stamps() {
        // The split adds stamps past every older slot, so no existing pass interval moves.
        const {
            assert!(TEMPORAL_QUERY_BASE >= GLASS_SPLIT_QUERY_BASE + 4);
            assert!(WATER_HDR_QUERY_BASE == TEMPORAL_QUERY_BASE + 2);
            assert!(WATER_LDR_QUERY_BASE == WATER_HDR_QUERY_BASE + 2);
            assert!(WATER_LDR_QUERY_BASE + 2 == HAIR_QUERY_BASE);
            assert!(HAIR_QUERY_BASE + 2 == GI_CONFIDENCE_QUERY_BASE);
            assert!(GI_CONFIDENCE_QUERY_BASE + 12 == TIMESTAMP_QUERIES);
        }
        // Owned by the node that owns stamp 9 too: whenever the temporal step runs, that node is
        // recorded (`pass_timestamps_graph` checks every stamp's owner was).
        for query in [TEMPORAL_QUERY_BASE, TEMPORAL_QUERY_BASE + 1] {
            assert_eq!(stamp_owner(query), Some(BuiltinNode::Taau), "stamp {query}");
        }
        // Unwritten (a frame without the temporal step) is not a pass of its own.
        let gpu = GpuTimings::default();
        assert_eq!(gpu.temporal_stages_ms, [0.0; 3]);
    }

    #[test]
    fn the_stamp_log_tags_with_the_open_node_and_clears() {
        let log = StampLog::new();
        log.note(3, 2, tag(BuiltinNode::DepthPrepass));
        log.note(END_QUERY, 1, STAMP_OUTSIDE);
        let nodes = log.snapshot(0b11);
        assert_eq!(nodes.written_in(3), Some(BuiltinNode::DepthPrepass));
        assert_eq!(nodes.written_in(4), Some(BuiltinNode::DepthPrepass));
        assert!(nodes.written(END_QUERY) && nodes.written_in(END_QUERY).is_none());
        assert!(!nodes.written(5));
        // Out of range is ignored, not a panic.
        log.note(TIMESTAMP_QUERIES, 4, STAMP_OUTSIDE);
        log.clear();
        assert!(log.snapshot(0).is_empty());
    }

    fn flat(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn an_sgsr_frame_is_not_documented_as_a_zero_resolve() {
        // Desktop Low (SGSR) writes stamps 50 and 9 back to back. The whole `taau` interval
        // (0.18 ms at 640x400, 0.35 ms at 1280x800, 0.80 ms at 1920x1200 on the Deck) lands in
        // `taau_resolve`. That is the unidentified per-pixel gap, not an upscaler draw, and it
        // does not read 0. The field docs, the bench page and the release fragment say it does.
        let timing = include_str!("timing.rs");
        let false_resolve = ["nothing on an SGSR ", "frame"].concat();
        assert!(
            !timing.contains(&false_resolve),
            "GpuTimings::temporal_stages_ms must not say an SGSR frame's resolve is nothing"
        );
        // The release fragment is an internal record the public export leaves out (ADR-11157).
        if let Some(fragment) =
            regia_test_utils::internal_files::internal_text("docs/releases/v0.1.28-v08-perf-linux-gpu.md")
        {
            let fragment = flat(&fragment);
            let new_section = fragment.split("## Changed").next().expect("the New section");
            assert!(
                !new_section
                    .contains("On an SGSR frame, which upscales in the post stack, all three read about 0"),
                "the fragment's New section says the SGSR split reads about 0; taau_resolve is the gap"
            );
        }
        let book = flat(include_str!("../../../../book/agents/bench.md"));
        assert!(
            book.contains("taau_resolve") && book.contains("SGSR"),
            "book/agents/bench.md calls taau_resolve the upscaler and never says an SGSR frame has no upscaler draw in that slot"
        );
    }

    #[test]
    fn water_pass_stamps_own_translucent_hdr_and_ldr_in_graph_order() {
        for q in WATER_HDR_QUERY_BASE..WATER_HDR_QUERY_BASE + 2 {
            assert_eq!(stamp_owner(q), Some(BuiltinNode::TranslucentHdr));
        }
        for q in WATER_LDR_QUERY_BASE..WATER_LDR_QUERY_BASE + 2 {
            assert_eq!(stamp_owner(q), Some(BuiltinNode::TranslucentLayers));
        }
        // HDR water sits before post in node_passes.
        let mut hdr = clean();
        hdr.water_ms = 0.42;
        hdr.stamp_nodes.tags[WATER_LDR_QUERY_BASE as usize] = 0;
        hdr.stamp_nodes.tags[WATER_LDR_QUERY_BASE as usize + 1] = 0;
        let hdr_passes = hdr.node_passes();
        let w_hdr = hdr_passes
            .iter()
            .position(|p| p.pass == "water")
            .expect("hdr water pass");
        let p_hdr = hdr_passes
            .iter()
            .position(|p| p.pass == "post")
            .expect("post pass");
        assert!(w_hdr < p_hdr, "HDR water precedes post: {hdr_passes:?}");
        assert_eq!(hdr_passes[w_hdr].node, "translucent_hdr");
        assert_eq!(hdr_passes[w_hdr].ms, 0.42);
        assert!(hdr.passes().iter().any(|(n, ms)| *n == "water" && *ms == 0.42));
        assert!(hdr.report().contains("water 0.42 ms"));

        // LDR water sits after post in node_passes.
        let mut ldr = clean();
        ldr.water_ms = 0.31;
        ldr.stamp_nodes.tags[WATER_HDR_QUERY_BASE as usize] = 0;
        ldr.stamp_nodes.tags[WATER_HDR_QUERY_BASE as usize + 1] = 0;
        let ldr_passes = ldr.node_passes();
        let w_ldr = ldr_passes
            .iter()
            .position(|p| p.pass == "water")
            .expect("ldr water pass");
        let p_ldr = ldr_passes
            .iter()
            .position(|p| p.pass == "post")
            .expect("post pass");
        assert!(w_ldr > p_ldr, "LDR water follows post: {ldr_passes:?}");
        assert_eq!(ldr_passes[w_ldr].node, "translucent_layers");
        assert_eq!(ldr_passes[w_ldr].ms, 0.31);

        // No water stamps written -> no water node_pass entry.
        let mut none = clean();
        for q in WATER_HDR_QUERY_BASE..WATER_LDR_QUERY_BASE + 2 {
            none.stamp_nodes.tags[q as usize] = 0;
        }
        assert!(!none.node_passes().iter().any(|p| p.pass == "water"));
    }

    /// The water pass owns its timestamp queries. The neighbor post pass does not.
    #[test]
    fn water_pass_gpu_time_is_in_the_pass() {
        const {
            assert!(END_QUERY < WATER_HDR_QUERY_BASE);
        }
        for q in WATER_HDR_QUERY_BASE..WATER_HDR_QUERY_BASE + 2 {
            assert_eq!(
                stamp_owner(q),
                Some(BuiltinNode::TranslucentHdr),
                "query {q} belongs to the HDR water pass"
            );
            assert_ne!(q, END_QUERY);
        }
        for q in WATER_LDR_QUERY_BASE..WATER_LDR_QUERY_BASE + 2 {
            assert_eq!(
                stamp_owner(q),
                Some(BuiltinNode::TranslucentLayers),
                "query {q} belongs to the display-frame water pass"
            );
            assert_ne!(stamp_owner(q), stamp_owner(END_QUERY));
        }
        let mut frame = clean();
        frame.water_ms = 1.5;
        frame.post_ms = 3.0;
        frame.stamp_nodes.tags[WATER_LDR_QUERY_BASE as usize] = 0;
        frame.stamp_nodes.tags[(WATER_LDR_QUERY_BASE + 1) as usize] = 0;
        let nodes = frame.node_passes();
        let water = nodes.iter().find(|p| p.pass == "water").expect("water pass");
        let post = nodes.iter().find(|p| p.pass == "post").expect("post pass");
        assert_eq!(water.node, BuiltinNode::TranslucentHdr.name());
        assert_ne!(water.node, post.node);
        assert_eq!(water.ms, frame.water_ms);
        assert_ne!(water.ms, post.ms);
    }

    struct SyntheticWaterTestLayer {
        name: &'static str,
        water: bool,
        hdr: bool,
        draws: u32,
        device: wgpu::Device,
        pipelines: std::sync::Mutex<Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>>,
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl SyntheticWaterTestLayer {
        fn arc(
            device: &RenderDevice,
            name: &'static str,
            water: bool,
            hdr: bool,
            draws: u32,
            log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        ) -> std::sync::Arc<dyn crate::translucent::TranslucentLayer> {
            std::sync::Arc::new(Self {
                name,
                water,
                hdr,
                draws,
                device: device.device.clone(),
                pipelines: std::sync::Mutex::new(Vec::new()),
                log,
            })
        }

        fn pipeline(&self, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
            let mut guard = self
                .pipelines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((_, pipe)) = guard.iter().find(|(f, _)| *f == format) {
                return pipe.clone();
            }
            let shader = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("kib water timing test shader"),
                source: wgpu::ShaderSource::Wgsl(
                    "@vertex fn vs(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {\n\
                     var pos = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));\n\
                     return vec4<f32>(pos[idx], 0.5, 1.0);\n\
                     }\n\
                     @fragment fn fs(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {\n\
                     var acc = p.x * 0.001 + p.y * 0.001;\n\
                     for (var i = 0u; i < 16u; i = i + 1u) { acc = sin(acc + f32(i)); }\n\
                     return vec4<f32>(0.0, 0.0, abs(acc) * 0.01, 0.01);\n\
                     }\n"
                    .into(),
                ),
            });
            let layout = self
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("kib water timing test layout"),
                    bind_group_layouts: &[],
                    immediate_size: 0,
                });
            let pipe = self
                .device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("kib water timing test pipe"),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs"),
                        buffers: &[],
                        compilation_options: Default::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some("fs"),
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: Default::default(),
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: wgpu::TextureFormat::Depth32Float,
                        depth_write_enabled: Some(false),
                        depth_compare: Some(wgpu::CompareFunction::Always),
                        stencil: wgpu::StencilState::default(),
                        bias: wgpu::DepthBiasState::default(),
                    }),
                    multisample: wgpu::MultisampleState::default(),
                    multiview_mask: None,
                    cache: None,
                });
            guard.push((format, pipe.clone()));
            pipe
        }

        fn note(&self, what: &str) {
            self.log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("{} {what}", self.name));
        }

        fn draw_quads(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
            if self.draws == 0 {
                return;
            }
            let pipe = self.pipeline(format);
            pass.set_pipeline(&pipe);
            for _ in 0..self.draws {
                pass.draw(0..3, 0..1);
            }
        }
    }

    impl crate::translucent::TranslucentLayer for SyntheticWaterTestLayer {
        fn simulate(
            &self,
            _depth: &wgpu::TextureView,
            _camera: &crate::translucent::LayerCamera,
            _encoder: &mut wgpu::CommandEncoder,
        ) {
        }

        fn draw(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
            self.note("draw");
            self.draw_quads(pass, format);
        }

        fn draw_decals(&self, _pass: &mut wgpu::RenderPass<'_>, _format: wgpu::TextureFormat) {
            self.note("decals");
        }

        fn participates_in_hdr(&self) -> bool {
            self.hdr
        }

        fn draw_hdr(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
            self.note("draw_hdr");
            self.draw_quads(pass, format);
        }

        fn is_water_pass(&self) -> bool {
            self.water
        }
    }

    fn timing_test_scene<'a>(
        verts: &'a [LabVertex],
        indices: &'a [u32],
        mat: &'a LabMaterial,
        post: Option<&'a PostSettings>,
    ) -> FrameScene<'a> {
        let mut quality = FrameQuality::LAB;
        quality.msaa_samples = 1;
        quality.taau = false;
        quality.render_scale_permille = 1000;
        quality.upscale_quality = None;
        FrameScene {
            width: 64,
            height: 64,
            eye: [0.0, 2.0, 4.0],
            target: [0.0, 0.0, 0.0],
            fov_y: 0.8,
            near: 0.1,
            far: 100.0,
            depth_prepass: true,
            directional_shadows: false,
            ibl: true,
            exposure_ev: 14.0,
            ambient_lux: 8_000.0,
            double_sided: false,
            post,
            fog: crate::FogSettings::default(),
            directional: DirectionalLightUniform::new([0.2, -0.9, -0.3], [1.0; 3], 100_000.0),
            local_lights: &[],
            quality,
            meshes: vec![FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 1,
                object_key: 1,
                vertices: verts,
                indices,
                material: mat,
                model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
                joints: &[],
                receiver_layer: 0,
                shadow: ShadowCast::Off,
                uv1: &[],
                lod_dither: 0.0,
            }],
        }
    }

    fn timing_test_quad() -> (Vec<LabVertex>, Vec<u32>, LabMaterial) {
        let verts = vec![
            LabVertex::from_pos_normal_uv([-2.0, 0.0, -2.0], [0.0, 1.0, 0.0], [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([2.0, 0.0, -2.0], [0.0, 1.0, 0.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([2.0, 0.0, 2.0], [0.0, 1.0, 0.0], [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([-2.0, 0.0, 2.0], [0.0, 1.0, 0.0], [0.0, 1.0]),
        ];
        let indices = vec![0, 2, 1, 0, 3, 2];
        let mat = LabMaterial {
            base_color: [0.7, 0.7, 0.7, 1.0],
            roughness: 0.7,
            ..LabMaterial::default()
        };
        (verts, indices, mat)
    }

    /// Two HDR water layers separated by a non-water translucent layer must stamp and time
    /// both water passes while preserving layer draw order.
    #[test]
    fn kib_water_gpu_accounting_interleaved_hdr_runs_stamp_both_passes() {
        let device = crate::test_device();
        let (verts, indices, mat) = timing_test_quad();
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 14.0,
            bloom: false,
            taa: false,
            ..PostSettings::golden_deterministic()
        };
        let scene = timing_test_scene(&verts, &indices, &mat, Some(&post));
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut renderer = FrameRenderer::new();
        renderer.set_gpu_timing(&device, true);
        renderer.set_translucent_layers(vec![
            SyntheticWaterTestLayer::arc(&device, "water_a", true, true, 4, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "divider", false, true, 2, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "water_b", true, true, 4, log.clone()),
        ]);

        for _ in 0..4 {
            log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            renderer
                .render_offscreen(&device, &scene)
                .expect("interleaved hdr water frame");
        }
        let calls = log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            calls,
            [
                "water_a decals",
                "divider decals",
                "water_b decals",
                "water_a draw_hdr",
                "divider draw_hdr",
                "water_b draw_hdr",
            ]
        );

        let gpu = renderer.gpu_timings();
        if !device.capabilities.timestamp_mode.is_timed() {
            assert_eq!(gpu.water_ms, 0.0);
            return;
        }
        let hdr_stamps: Vec<_> = gpu
            .stamps()
            .into_iter()
            .filter(|s| s.owner == "translucent_hdr")
            .collect();
        let hdr_queries: Vec<u32> = hdr_stamps.iter().map(|s| s.query).collect();
        assert_eq!(
            hdr_queries,
            vec![
                WATER_HDR_QUERY_BASE,
                WATER_HDR_QUERY_BASE + 1,
                TIMESTAMP_QUERIES,
                TIMESTAMP_QUERIES + 1,
            ],
            "two interleaved HDR water runs must write 4 translucent_hdr stamps: {hdr_stamps:?}"
        );
        assert!(
            hdr_stamps.iter().all(|s| s.in_owner),
            "every HDR water stamp must sit inside translucent_hdr: {hdr_stamps:?}"
        );
        let resolved = renderer
            .gpu_timer
            .as_ref()
            .and_then(|t| t.last_resolved.as_ref())
            .expect("resolved timestamps");
        assert_eq!(resolved.extra_water.len(), 1);
        let run1 = resolved.extra_water[0];
        assert_eq!(run1.owner, BuiltinNode::TranslucentHdr);
        assert_eq!((run1.begin, run1.end), (TIMESTAMP_QUERIES, TIMESTAMP_QUERIES + 1));
        let d0 = resolved.stamps[WATER_HDR_QUERY_BASE as usize + 1]
            .saturating_sub(resolved.stamps[WATER_HDR_QUERY_BASE as usize]);
        let d1 = resolved.stamps[run1.end as usize].saturating_sub(resolved.stamps[run1.begin as usize]);
        let expected_ms = d0.saturating_add(d1) as f32 * resolved.period / 1_000_000.0;
        assert_eq!(
            gpu.water_ms, expected_ms,
            "water_ms must equal the exact sum of both HDR water timestamp intervals"
        );
        assert!(
            resolved.stamps[run1.begin as usize] >= resolved.stamps[WATER_HDR_QUERY_BASE as usize + 1],
            "second water run starts at or after first water run ends (divider lies in between)"
        );
        assert!(
            gpu.water_ms > 0.0 && gpu.water_ms.is_finite(),
            "interleaved HDR water_ms must be positive: {}",
            gpu.water_ms
        );
        assert!(
            gpu.water_ms <= gpu.post_ms + 1.0e-3,
            "water_ms ({}) must stay inside post_ms ({})",
            gpu.water_ms,
            gpu.post_ms
        );
        let water_node = gpu
            .node_passes()
            .into_iter()
            .find(|p| p.pass == "water")
            .expect("water node pass");
        assert_eq!(water_node.node, "translucent_hdr");
        assert_eq!(water_node.ms, gpu.water_ms);
        assert!(
            gpu.passes()
                .iter()
                .any(|(name, ms)| *name == "water" && *ms == gpu.water_ms)
        );
    }

    /// Two display-pass (LDR) water layers separated by a non-water layer must stamp and time
    /// both water passes while preserving layer and decal order.
    #[test]
    fn kib_water_gpu_accounting_interleaved_ldr_runs_stamp_both_passes() {
        let device = crate::test_device();
        let (verts, indices, mat) = timing_test_quad();
        let scene = timing_test_scene(&verts, &indices, &mat, None);
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut renderer = FrameRenderer::new();
        renderer.set_gpu_timing(&device, true);
        renderer.set_translucent_layers(vec![
            SyntheticWaterTestLayer::arc(&device, "water_a", true, false, 4, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "divider", false, false, 2, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "water_b", true, false, 4, log.clone()),
        ]);

        for _ in 0..4 {
            log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            renderer
                .render_offscreen(&device, &scene)
                .expect("interleaved ldr water frame");
        }
        let calls = log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            calls,
            [
                "water_a decals",
                "water_a draw",
                "divider decals",
                "divider draw",
                "water_b decals",
                "water_b draw",
            ]
        );

        let gpu = renderer.gpu_timings();
        if !device.capabilities.timestamp_mode.is_timed() {
            assert_eq!(gpu.water_ms, 0.0);
            return;
        }
        let ldr_stamps: Vec<_> = gpu
            .stamps()
            .into_iter()
            .filter(|s| s.owner == "translucent_layers")
            .collect();
        let ldr_queries: Vec<u32> = ldr_stamps.iter().map(|s| s.query).collect();
        assert_eq!(
            ldr_queries,
            vec![
                WATER_LDR_QUERY_BASE,
                WATER_LDR_QUERY_BASE + 1,
                TIMESTAMP_QUERIES,
                TIMESTAMP_QUERIES + 1,
            ],
            "two interleaved LDR water runs must write 4 translucent_layers stamps: {ldr_stamps:?}"
        );
        assert!(
            ldr_stamps.iter().all(|s| s.in_owner),
            "every LDR water stamp must sit inside translucent_layers: {ldr_stamps:?}"
        );
        let resolved = renderer
            .gpu_timer
            .as_ref()
            .and_then(|t| t.last_resolved.as_ref())
            .expect("resolved timestamps");
        assert_eq!(resolved.extra_water.len(), 1);
        let run1 = resolved.extra_water[0];
        assert_eq!(run1.owner, BuiltinNode::TranslucentLayers);
        let d0 = resolved.stamps[WATER_LDR_QUERY_BASE as usize + 1]
            .saturating_sub(resolved.stamps[WATER_LDR_QUERY_BASE as usize]);
        let d1 = resolved.stamps[run1.end as usize].saturating_sub(resolved.stamps[run1.begin as usize]);
        let expected_ms = d0.saturating_add(d1) as f32 * resolved.period / 1_000_000.0;
        assert_eq!(
            gpu.water_ms, expected_ms,
            "water_ms must equal the exact sum of both LDR water timestamp intervals"
        );
        assert!(
            resolved.stamps[run1.begin as usize] >= resolved.stamps[WATER_LDR_QUERY_BASE as usize + 1],
            "second LDR water run starts at or after first LDR water run ends"
        );
        assert!(
            gpu.water_ms > 0.0 && gpu.water_ms.is_finite(),
            "interleaved LDR water_ms must be positive: {}",
            gpu.water_ms
        );
        let water_node = gpu
            .node_passes()
            .into_iter()
            .find(|p| p.pass == "water")
            .expect("water node pass");
        assert_eq!(water_node.node, "translucent_layers");
        assert_eq!(water_node.ms, gpu.water_ms);
    }

    /// A frame with no water layers (empty list or only non-water layers) writes zero water
    /// stamps and reports 0.0 ms.
    #[test]
    fn kib_water_gpu_accounting_empty_frame_reports_zero_water_ms() {
        let device = crate::test_device();
        let (verts, indices, mat) = timing_test_quad();
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 14.0,
            bloom: false,
            taa: false,
            ..PostSettings::golden_deterministic()
        };
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut renderer = FrameRenderer::new();
        renderer.set_gpu_timing(&device, true);

        for layers in [
            Vec::new(),
            vec![SyntheticWaterTestLayer::arc(
                &device,
                "non_water",
                false,
                true,
                2,
                log.clone(),
            )],
        ] {
            renderer.set_translucent_layers(layers);
            for with_post in [true, false] {
                let scene = timing_test_scene(&verts, &indices, &mat, with_post.then_some(&post));
                for _ in 0..4 {
                    renderer
                        .render_offscreen(&device, &scene)
                        .expect("no-water frame");
                }
                let gpu = renderer.gpu_timings();
                assert_eq!(gpu.water_ms, 0.0);
                assert!(
                    !gpu.stamps()
                        .iter()
                        .any(|s| s.owner == "translucent_hdr" || s.owner == "translucent_layers"),
                    "no water layers must write zero water stamps: {:?}",
                    gpu.stamps()
                );
                assert!(!gpu.node_passes().iter().any(|p| p.pass == "water"));
                assert!(
                    gpu.passes()
                        .iter()
                        .any(|(name, ms)| *name == "water" && *ms == 0.0)
                );
                if let Some(resolved) = renderer.gpu_timer.as_ref().and_then(|t| t.last_resolved.as_ref()) {
                    assert!(resolved.extra_water.is_empty());
                    assert_eq!(
                        resolve_water_ms(
                            &resolved.stamps,
                            resolved.period,
                            &resolved.nodes,
                            &resolved.extra_water,
                        ),
                        0.0
                    );
                }
            }
        }
    }

    /// Growing a live timer dynamically from 0 layers to mixed interleaved HDR + LDR water runs
    /// (4 total water runs) sums all four intervals exactly, and shrinking back drops extra stamps.
    #[test]
    fn kib_water_gpu_accounting_mixed_hdr_ldr_growth_and_shrink() {
        let device = crate::test_device();
        let (verts, indices, mat) = timing_test_quad();
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 14.0,
            bloom: false,
            taa: false,
            ..PostSettings::golden_deterministic()
        };
        let scene = timing_test_scene(&verts, &indices, &mat, Some(&post));
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut renderer = FrameRenderer::new();
        // Start timing while 0 layers are installed (initial capacity == TIMESTAMP_QUERIES).
        renderer.set_gpu_timing(&device, true);
        for _ in 0..2 {
            renderer
                .render_offscreen(&device, &scene)
                .expect("warmup empty frame");
        }

        // Install 2 interleaved HDR water runs + 2 interleaved LDR water runs on the live timer.
        renderer.set_translucent_layers(vec![
            SyntheticWaterTestLayer::arc(&device, "hdr_w1", true, true, 3, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "hdr_div", false, true, 1, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "hdr_w2", true, true, 3, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "ldr_w1", true, false, 3, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "ldr_div", false, false, 1, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "ldr_w2", true, false, 3, log.clone()),
        ]);
        for _ in 0..4 {
            renderer
                .render_offscreen(&device, &scene)
                .expect("mixed interleaved water frame");
        }
        let gpu = renderer.gpu_timings();
        if !device.capabilities.timestamp_mode.is_timed() {
            assert_eq!(gpu.water_ms, 0.0);
            return;
        }
        let hdr_queries: Vec<u32> = gpu
            .stamps()
            .into_iter()
            .filter(|s| s.owner == "translucent_hdr")
            .map(|s| {
                assert!(s.in_owner, "HDR water stamp outside owner: {s:?}");
                s.query
            })
            .collect();
        let ldr_queries: Vec<u32> = gpu
            .stamps()
            .into_iter()
            .filter(|s| s.owner == "translucent_layers")
            .map(|s| {
                assert!(s.in_owner, "LDR water stamp outside owner: {s:?}");
                s.query
            })
            .collect();
        assert_eq!(
            hdr_queries,
            vec![
                WATER_HDR_QUERY_BASE,
                WATER_HDR_QUERY_BASE + 1,
                TIMESTAMP_QUERIES,
                TIMESTAMP_QUERIES + 1,
            ]
        );
        assert_eq!(
            ldr_queries,
            vec![
                WATER_LDR_QUERY_BASE,
                WATER_LDR_QUERY_BASE + 1,
                TIMESTAMP_QUERIES + 2,
                TIMESTAMP_QUERIES + 3,
            ]
        );
        let resolved = renderer
            .gpu_timer
            .as_ref()
            .and_then(|t| t.last_resolved.as_ref())
            .expect("resolved mixed timestamps");
        assert_eq!(resolved.extra_water.len(), 2);
        let total_ticks = resolved.stamps[WATER_HDR_QUERY_BASE as usize + 1]
            .saturating_sub(resolved.stamps[WATER_HDR_QUERY_BASE as usize])
            .saturating_add(
                resolved.stamps[WATER_LDR_QUERY_BASE as usize + 1]
                    .saturating_sub(resolved.stamps[WATER_LDR_QUERY_BASE as usize]),
            )
            .saturating_add(
                resolved.stamps[TIMESTAMP_QUERIES as usize + 1]
                    .saturating_sub(resolved.stamps[TIMESTAMP_QUERIES as usize]),
            )
            .saturating_add(
                resolved.stamps[TIMESTAMP_QUERIES as usize + 3]
                    .saturating_sub(resolved.stamps[TIMESTAMP_QUERIES as usize + 2]),
            );
        let expected_ms = total_ticks as f32 * resolved.period / 1_000_000.0;
        assert_eq!(gpu.water_ms, expected_ms);
        assert!(gpu.water_ms > 0.0 && gpu.water_ms.is_finite());

        // Shrink back to a single HDR water layer: extra stamps disappear cleanly.
        renderer.set_translucent_layers(vec![SyntheticWaterTestLayer::arc(
            &device, "hdr_only", true, true, 3, log,
        )]);
        for _ in 0..4 {
            renderer
                .render_offscreen(&device, &scene)
                .expect("shrunk single water frame");
        }
        let single_gpu = renderer.gpu_timings();
        let single_water: Vec<u32> = single_gpu
            .stamps()
            .into_iter()
            .filter(|s| s.owner == "translucent_hdr" || s.owner == "translucent_layers")
            .map(|s| s.query)
            .collect();
        assert_eq!(single_water, vec![WATER_HDR_QUERY_BASE, WATER_HDR_QUERY_BASE + 1]);
        assert!(single_gpu.water_ms > 0.0 && single_gpu.water_ms.is_finite());

        // Shrink to empty: zero stamps and 0.0 ms.
        renderer.set_translucent_layers(Vec::new());
        for _ in 0..4 {
            renderer
                .render_offscreen(&device, &scene)
                .expect("shrunk empty frame");
        }
        let empty_gpu = renderer.gpu_timings();
        assert_eq!(empty_gpu.water_ms, 0.0);
        assert!(!empty_gpu.node_passes().iter().any(|p| p.pass == "water"));
    }

    /// Forced `PassBoundaries` timestamp mode also stamps and sums interleaved water runs.
    #[test]
    fn kib_water_gpu_accounting_pass_boundaries_mode_sums_interleaved_runs() {
        let device = crate::test_device();
        if !crate::GpuTimestampMode::PassBoundaries
            .supported_on(device.capabilities.backend, device.device.features())
        {
            return;
        }
        let (verts, indices, mat) = timing_test_quad();
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 14.0,
            bloom: false,
            taa: false,
            ..PostSettings::golden_deterministic()
        };
        let scene = timing_test_scene(&verts, &indices, &mat, Some(&post));
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut renderer = FrameRenderer::new();
        assert!(renderer.set_gpu_timing_mode(&device, crate::GpuTimestampMode::PassBoundaries));
        renderer.set_translucent_layers(vec![
            SyntheticWaterTestLayer::arc(&device, "w1", true, true, 3, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "div", false, true, 1, log.clone()),
            SyntheticWaterTestLayer::arc(&device, "w2", true, true, 3, log),
        ]);
        for _ in 0..4 {
            renderer
                .render_offscreen(&device, &scene)
                .expect("pass-boundaries interleaved frame");
        }
        let gpu = renderer.gpu_timings();
        let hdr_stamps: Vec<_> = gpu
            .stamps()
            .into_iter()
            .filter(|s| s.owner == "translucent_hdr")
            .collect();
        assert_eq!(hdr_stamps.len(), 4, "{hdr_stamps:?}");
        assert!(hdr_stamps.iter().all(|s| s.in_owner));
        let resolved = renderer
            .gpu_timer
            .as_ref()
            .and_then(|t| t.last_resolved.as_ref())
            .expect("resolved timestamps");
        let expected = resolve_water_ms(
            &resolved.stamps,
            resolved.period,
            &resolved.nodes,
            &resolved.extra_water,
        );
        assert_eq!(gpu.water_ms, expected);
        assert!(gpu.water_ms > 0.0 && gpu.water_ms.is_finite());
    }

    /// Pure deterministic verification of synthetic multi-run water timestamp intervals,
    /// empty frames, incomplete/reversed pairs, capacity refusal, and site-violation reporting.
    #[test]
    fn kib_water_gpu_accounting_synthetic_intervals_and_refusal_edge_cases() {
        // 1. Empty frame (no water stamps written) -> 0.0 ms.
        let empty_nodes = GpuStampNodes::default();
        let empty_stamps = vec![0u64; TIMESTAMP_QUERIES as usize];
        assert_eq!(resolve_water_ms(&empty_stamps, 1.0, &empty_nodes, &[]), 0.0);
        assert!(empty_nodes.is_empty());

        // 2. Two interleaved HDR water runs separated by a 2.0 ms non-water divider gap:
        //    run 0 = [1.0 ms .. 1.4 ms] (0.4 ms), divider = [1.4 ms .. 3.4 ms] (excluded),
        //    run 1 = [3.4 ms .. 4.1 ms] (0.7 ms) -> total = 1.1 ms exact.
        let log = StampLog::new();
        log.note(WATER_HDR_QUERY_BASE, 2, tag(BuiltinNode::TranslucentHdr));
        let (idx1, q1) = log
            .alloc_extra_water(
                TIMESTAMP_QUERIES + 4,
                BuiltinNode::TranslucentHdr,
                tag(BuiltinNode::TranslucentHdr),
            )
            .expect("extra run 1");
        assert_eq!(q1, TIMESTAMP_QUERIES);
        log.finish_extra_water(idx1, tag(BuiltinNode::TranslucentHdr));
        assert_eq!(log.used_queries(), TIMESTAMP_QUERIES + 2);

        let mut extra = Vec::with_capacity(8);
        let capacity = extra.capacity();
        log.copy_extra_water(&mut extra);
        assert_eq!(extra.capacity(), capacity);
        let nodes = log.snapshot(1 << BuiltinNode::TranslucentHdr as u32);
        let mut raw = vec![0u64; (TIMESTAMP_QUERIES + 2) as usize];
        raw[WATER_HDR_QUERY_BASE as usize] = 1_000_000;
        raw[WATER_HDR_QUERY_BASE as usize + 1] = 1_400_000;
        raw[TIMESTAMP_QUERIES as usize] = 3_400_000;
        raw[TIMESTAMP_QUERIES as usize + 1] = 4_100_000;
        let total = resolve_water_ms(&raw, 1.0, &nodes, &extra);
        assert!((total - 1.1).abs() < 1e-6, "expected 1.1 ms, got {total}");

        // 3. Mixed HDR + LDR with 4 total runs and non-unit period (12.5 ns/tick):
        //    HDR0 = 80_000 ticks (1.0 ms), HDR1 = 40_000 ticks (0.5 ms),
        //    LDR0 = 20_000 ticks (0.25 ms), LDR1 = 60_000 ticks (0.75 ms) -> total = 2.5 ms.
        let log_mix = StampLog::new();
        log_mix.note(WATER_HDR_QUERY_BASE, 2, tag(BuiltinNode::TranslucentHdr));
        log_mix.note(WATER_LDR_QUERY_BASE, 2, tag(BuiltinNode::TranslucentLayers));
        let (h_idx, h_q) = log_mix
            .alloc_extra_water(
                TIMESTAMP_QUERIES + 4,
                BuiltinNode::TranslucentHdr,
                tag(BuiltinNode::TranslucentHdr),
            )
            .expect("extra hdr");
        log_mix.finish_extra_water(h_idx, tag(BuiltinNode::TranslucentHdr));
        let (l_idx, l_q) = log_mix
            .alloc_extra_water(
                TIMESTAMP_QUERIES + 4,
                BuiltinNode::TranslucentLayers,
                tag(BuiltinNode::TranslucentLayers),
            )
            .expect("extra ldr");
        log_mix.finish_extra_water(l_idx, tag(BuiltinNode::TranslucentLayers));
        assert_eq!((h_q, l_q), (TIMESTAMP_QUERIES, TIMESTAMP_QUERIES + 2));
        // Capacity refusal: a third extra allocation past `TIMESTAMP_QUERIES + 4` returns None.
        assert!(
            log_mix
                .alloc_extra_water(
                    TIMESTAMP_QUERIES + 4,
                    BuiltinNode::TranslucentLayers,
                    tag(BuiltinNode::TranslucentLayers)
                )
                .is_none()
        );
        assert_eq!(log_mix.used_queries(), TIMESTAMP_QUERIES + 4);

        let mut mix_extra = Vec::new();
        log_mix.copy_extra_water(&mut mix_extra);
        let mix_nodes = log_mix.snapshot(
            (1 << BuiltinNode::TranslucentHdr as u32) | (1 << BuiltinNode::TranslucentLayers as u32),
        );
        let mut mix_raw = vec![0u64; (TIMESTAMP_QUERIES + 4) as usize];
        mix_raw[WATER_HDR_QUERY_BASE as usize] = 10_000;
        mix_raw[WATER_HDR_QUERY_BASE as usize + 1] = 90_000;
        mix_raw[h_q as usize] = 200_000;
        mix_raw[h_q as usize + 1] = 240_000;
        mix_raw[WATER_LDR_QUERY_BASE as usize] = 500_000;
        mix_raw[WATER_LDR_QUERY_BASE as usize + 1] = 520_000;
        mix_raw[l_q as usize] = 600_000;
        mix_raw[l_q as usize + 1] = 660_000;
        assert_eq!(resolve_water_ms(&mix_raw, 12.5, &mix_nodes, &mix_extra), 2.5);

        // 4. Incomplete pair (begin written, end unwritten) and reversed timestamps saturate to 0.
        let mut partial_extra = mix_extra.clone();
        partial_extra[0].end_tag = 0; // incomplete extra HDR run -> excluded
        mix_raw[l_q as usize] = 700_000; // reversed: start > end -> saturates to 0
        mix_raw[l_q as usize + 1] = 650_000;
        assert_eq!(resolve_water_ms(&mix_raw, 12.5, &mix_nodes, &partial_extra), 1.25);

        // 5. Out-of-bounds extra run index does not panic and contributes 0.
        let oob_extra = [ExtraWaterRun {
            begin: TIMESTAMP_QUERIES + 20,
            end: TIMESTAMP_QUERIES + 21,
            owner: BuiltinNode::TranslucentHdr,
            begin_tag: tag(BuiltinNode::TranslucentHdr),
            end_tag: tag(BuiltinNode::TranslucentHdr),
        }];
        assert_eq!(
            resolve_water_ms(&empty_stamps, 1.0, &empty_nodes, &oob_extra),
            0.0
        );

        // 6. Site violation on an extra water stamp is surfaced as `in_owner == false`.
        let log_bad = StampLog::new();
        let (bad_idx, _) = log_bad
            .alloc_extra_water(
                TIMESTAMP_QUERIES + 2,
                BuiltinNode::TranslucentHdr,
                tag(BuiltinNode::TranslucentHdr),
            )
            .expect("bad extra");
        log_bad.finish_extra_water(bad_idx, tag(BuiltinNode::Forward));
        let bad_timings = GpuTimings {
            stamp_nodes: log_bad.snapshot(1 << BuiltinNode::TranslucentHdr as u32),
            ..GpuTimings::default()
        };
        let bad_stamps = bad_timings.stamps();
        assert_eq!(bad_stamps.len(), 2);
        assert!(
            bad_stamps
                .iter()
                .all(|s| !s.in_owner && s.written_in == Some("forward"))
        );

        // 7. `max_extra_water_runs` tight bounds and WebGPU query-set clamp.
        assert_eq!(max_extra_water_runs(0), 0);
        assert_eq!(max_extra_water_runs(1), 0);
        assert_eq!(max_extra_water_runs(2), 0);
        assert_eq!(max_extra_water_runs(3), 1);
        assert_eq!(max_extra_water_runs(4), 2);
        assert!(TIMESTAMP_QUERIES + max_extra_water_runs(100_000) * 2 <= MAX_FRAME_TIMESTAMP_QUERIES);

        // 8. Clear forgets extra water runs cleanly.
        log_mix.clear();
        assert_eq!(log_mix.used_queries(), TIMESTAMP_QUERIES);
        log_mix.copy_extra_water(&mut extra);
        assert!(extra.is_empty());
        assert_eq!(extra.capacity(), capacity);
        assert!(log_mix.snapshot(0).is_empty());
    }
}
