// SPDX-License-Identifier: MPL-2.0
//! Material-graph pipeline sets ([`crate::surface_graph`]): one set per (render target, graph
//! code), built on worker threads or inline, prewarmed at level load.
//!
//! `specs/27` § 2.4 forbids pipeline creation on the frame path after warm-up. A graph's
//! pipelines are many (forward, blend modes, depth, the instanced GPU-driven variants, and with
//! a vertex stage the shadow and velocity passes), so a graph met for the first time on the
//! frame path is a visible hitch. Two modes:
//!
//! - **Inline** (the default; labs, goldens, tests): a missing set is built on the frame that
//!   first draws the graph, exactly as before, so a captured frame is complete.
//! - **Async** ([`crate::FrameRenderer::set_async_material_graphs`], on in
//!   [`crate::RuntimeRenderer`]): a missing set is queued to a worker thread and its draws use the
//!   standard surface until it lands (the engine's "default material while compiling").
//!   [`crate::FrameRenderer::prewarm_material_graphs`] queues every graph a level uses at load,
//!   and [`crate::FrameRenderer::settle_material_graphs`] waits for them, so a loaded level
//!   draws its graphs from the first frame with no pipeline built on the frame thread.
//!
//! Pipeline creation on a worker is not counted by [`crate::frame_path_counters`] (the counter
//! is per thread), so a soak can assert that the frame thread built nothing. The workers count
//! as background builders of the map tier (`pipeline_warm::mark_background_builder`): their
//! pipelines are the warm's, not "created outside the warm queue".

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, Weak, mpsc};
use std::time::{Duration, Instant};

use crate::surface_graph::{
    GraphCode, UV1_LAYOUT, code_defs, forward_source_with_code, vertex_host_defs, vertex_host_source,
};
use crate::{LabVertex, RenderError};

/// Worker threads that build graph pipelines in async mode: a quarter of the hardware
/// threads, 2..=8 (`REGIA_MATGRAPH_WORKERS` overrides). A level's graphs are many sets of
/// about ten pipelines each, and a set is CPU-bound in the shader compiler and the driver, so
/// two workers left a big level's graphs on the standard surface (and a settling warm waiting)
/// for tens of seconds.
pub(crate) fn worker_count() -> usize {
    static COUNT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *COUNT.get_or_init(|| {
        let limit = crate::compile_budget::max_workers();
        worker_count_from(
            regia_core::brand::env_var("REGIA_MATGRAPH_WORKERS")
                .ok()
                .as_deref(),
            std::thread::available_parallelism()
                .ok()
                .map(std::num::NonZeroUsize::get),
            crate::compile_budget::fixed_workers().then_some(limit),
        )
        .min(limit)
    })
}

/// A graph-specific override takes precedence over the host count. With neither, use a quarter
/// of the threads clamped to 2..=8 (2 when the hardware count is unknown).
fn worker_count_from(value: Option<&str>, threads: Option<usize>, host: Option<usize>) -> usize {
    value
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .or(host)
        .unwrap_or_else(|| threads.map_or(2, |n| (n / 4).clamp(2, 8)))
}

/// The render target a graph's pipelines are built for (the forward pass's pipeline key).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GraphTarget {
    /// Colour attachment format.
    pub format: wgpu::TextureFormat,
    /// Encode to sRGB in the shader (a non-sRGB LDR target). `false` for linear HDR frames.
    pub encode: bool,
    /// Draw both faces.
    pub double_sided: bool,
    /// MSAA sample count (1 or 4).
    pub samples: u32,
    /// Also build the instanced GPU-driven variants (single-sample frames on devices with
    /// indirect first-instance; normalised to the device by the prewarm).
    pub instanced: bool,
    /// The ray-traced sun's forward module ([`crate::hwrt::SUN_SHADOW_RT_DEF`], ADR-2035). `false`
    /// everywhere unless the profile traces the sun.
    pub sun_rt: bool,
}

impl GraphTarget {
    /// The linear HDR target of a post-processed or temporally upscaled frame: `Rgba16Float`,
    /// single sample, GPU-driven. What [`crate::RuntimeRenderer`] draws with the Desktop and
    /// Deck presets.
    pub const HDR: Self = Self {
        format: wgpu::TextureFormat::Rgba16Float,
        encode: false,
        double_sided: false,
        samples: 1,
        instanced: true,
        sun_rt: false,
    };
}

/// The passes of a material graph's pipeline set ([`crate::FrameRenderer::prewarm_material_graphs_with`],
/// ADR-11035). A set holds up to eleven pipelines; a graph that draws in one pass (an
/// alpha-blended sky sprite casts no shadow and draws no opaque, masked, depth or instanced batch)
/// needs one of them on its first frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GraphPassMask(u32);

impl GraphPassMask {
    /// No pass.
    pub const NONE: Self = Self(0);
    /// Opaque colour: the per-object forward pipeline and, on an instanced target, the
    /// GPU-instanced opaque colour variant.
    pub const OPAQUE: Self = Self(1);
    /// Alpha-tested colour: the per-object forward pipeline and the instanced masked variant.
    pub const MASKED: Self = Self(1 << 1);
    /// The depth prepass: the per-object depth pipeline and the instanced depth and depth-mask
    /// variants.
    pub const DEPTH: Self = Self(1 << 2);
    /// Alpha blending (`graph blend`).
    pub const ALPHA_BLEND: Self = Self(1 << 3);
    /// Premultiplied alpha (`graph premul`).
    pub const PREMULTIPLIED: Self = Self(1 << 4);
    /// Additive (`graph additive`).
    pub const ADDITIVE: Self = Self(1 << 5);
    /// Transmission: `graph transmit multiply`, then the additive pass of its own light.
    pub const TRANSMISSION: Self = Self(1 << 6);
    /// The sun shadow casters of a vertex-stage graph (per-object and instanced).
    pub const SHADOW: Self = Self(1 << 7);
    /// The motion vectors of a vertex-stage graph.
    pub const VELOCITY: Self = Self(1 << 8);
    /// Every pass: what [`crate::FrameRenderer::prewarm_material_graphs`] builds.
    pub const ALL: Self = Self((1 << 9) - 1);

    /// Whether `self` and `other` share a pass.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// Whether every pass of `other` is in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The raw bits.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// The pass named `name` (`opaque`, `masked`, `depth`, `alpha_blend`, `premultiplied`,
    /// `additive`, `transmission`, `shadow`, `velocity`, `all`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "opaque" => Self::OPAQUE,
            "masked" => Self::MASKED,
            "depth" => Self::DEPTH,
            "alpha_blend" => Self::ALPHA_BLEND,
            "premultiplied" => Self::PREMULTIPLIED,
            "additive" => Self::ADDITIVE,
            "transmission" => Self::TRANSMISSION,
            "shadow" => Self::SHADOW,
            "velocity" => Self::VELOCITY,
            "all" => Self::ALL,
            _ => return None,
        })
    }
}

impl std::ops::BitOr for GraphPassMask {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for GraphPassMask {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// How [`crate::FrameRenderer::prewarm_material_graphs_with`] builds a graph's set
/// (ADR-11035).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GraphWarmOptions {
    /// The passes built with the set, before it is ready to draw.
    pub passes: GraphPassMask,
    /// The set's other passes are queued for the warm workers' background build (after
    /// `pipeline_warm::release_deferred`, which the windowed runtime calls after its first
    /// game frame). Off: each is built when a draw first needs it (a frame that needs one
    /// draws that mesh with the standard surface while a warm worker builds it, or builds it
    /// itself where it may wait: a warm job, a host without warm workers). Without running warm
    /// workers every pass is built with the set, as before.
    pub background_rest: bool,
}

impl GraphWarmOptions {
    /// Every pass, built with the set ([`crate::FrameRenderer::prewarm_material_graphs`]).
    pub const ALL: Self = Self {
        passes: GraphPassMask::ALL,
        background_rest: false,
    };
}

impl Default for GraphWarmOptions {
    fn default() -> Self {
        Self::ALL
    }
}

/// Graph pipelines built with their set, deferred to a later build, and built later, in this
/// process (`render.pipeline_warm`'s `warm_scope.graph_passes`, ADR-11035).
static GRAPH_PIPES_EAGER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static GRAPH_PIPES_DEFERRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static GRAPH_PIPES_LATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `[instanced cull-none prewarm calls, variants they asked for]` in this process
/// ([`crate::FrameRenderer::prewarm_instanced_cull_none`]).
pub(crate) static CULL_NONE_PREWARMS: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Process counters of the narrower warms (ADR-11035; `render.pipeline_warm`'s
/// `warm_scope`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WarmScopeCounters {
    /// Material-graph pipelines built with their set (their pass was asked for, or the whole
    /// set was).
    pub graph_pipelines_eager: u64,
    /// Material-graph pipelines left out of their set's build
    /// ([`crate::FrameRenderer::prewarm_material_graphs_with`]).
    pub graph_pipelines_deferred: u64,
    /// Of those, the ones built since (a draw needed one, or the background build ran).
    pub graph_pipelines_built_later: u64,
    /// [`crate::FrameRenderer::prewarm_instanced_cull_none`] calls.
    pub instanced_cull_none_calls: u64,
    /// The instanced cull-none variants those calls asked for (4 per call on a GPU-driven device).
    pub instanced_cull_none_variants: u64,
}

/// The process's [`WarmScopeCounters`] so far.
#[must_use]
pub fn warm_scope_counters() -> WarmScopeCounters {
    use std::sync::atomic::Ordering::Relaxed;
    WarmScopeCounters {
        graph_pipelines_eager: GRAPH_PIPES_EAGER.load(Relaxed),
        graph_pipelines_deferred: GRAPH_PIPES_DEFERRED.load(Relaxed),
        graph_pipelines_built_later: GRAPH_PIPES_LATE.load(Relaxed),
        instanced_cull_none_calls: CULL_NONE_PREWARMS[0].load(Relaxed),
        instanced_cull_none_variants: CULL_NONE_PREWARMS[1].load(Relaxed),
    }
}

/// Counters of the graph pipeline cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GraphPipelineStats {
    /// Pipeline sets ready to draw.
    pub ready: usize,
    /// Sets queued or building on a worker.
    pub pending: usize,
    /// Sets whose modules failed to build (their draws are skipped).
    pub failed: usize,
    /// Sets built inline on the frame path (always 0 after a settled prewarm in async mode).
    pub built_on_frame_path: u64,
    /// Sets built by a prewarm or a worker.
    pub built_off_frame_path: u64,
    /// Draws that used the standard surface because their graph's set was still building.
    pub fallback_draws: u64,
    /// Draws left out of a frame because their graph's set was not ready and their material's
    /// [`GraphFallback`] skips them (blended, premultiplied and additive draws by default).
    pub skipped_draws: u64,
}

/// What a draw with a material graph does while the graph's pipeline set is not ready to draw
/// it (still building on a worker, refused by the permutation guard, or built for other passes
/// only): [`crate::LabMaterial::graph_fallback`] (ADR-13210).
///
/// A graph material that takes its colour and coverage from the graph often keeps
/// `base_color` as a placeholder, so its standard surface is not a stand-in for its look: a
/// blended film with a black base draws as an opaque black sheet. A blended draw that is left
/// out for a few frames is the closer stand-in, while an opaque or masked surface that vanishes
/// leaves a hole the standard surface fills. The default ([`Self::Auto`]) follows that split.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GraphFallback {
    /// Blended, premultiplied and additive draws (by the material's own alpha mode, so a ghost
    /// override does not count) are skipped; opaque and masked draws use the standard surface.
    #[default]
    Auto,
    /// Every draw uses the standard surface of the same pass.
    Standard,
    /// Every draw is skipped until its set is ready.
    Skip,
}

impl GraphFallback {
    /// Whether a draw whose material has `alpha_mode` (its own mode, before any render
    /// override) is skipped rather than drawn with the standard surface.
    #[must_use]
    pub fn skips(self, alpha_mode: u32) -> bool {
        match self {
            Self::Auto => alpha_mode >= crate::lab_frame::ALPHA_BLEND,
            Self::Standard => false,
            Self::Skip => true,
        }
    }

    /// The lowercase name agents and logs use: `auto`, `standard` or `skip`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Standard => "standard",
            Self::Skip => "skip",
        }
    }
}

/// Whether a material's graph draws with its own pipelines on the renderer's current target
/// ([`crate::FrameRenderer::material_graph_readiness`], ADR-13210).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GraphReadiness {
    /// The material has no surface graph: it always draws with the standard surface.
    NoGraph,
    /// The set and every pipeline of the passes the material draws in are built: the next frame
    /// draws the graph.
    Ready,
    /// The set (or a pipeline of one of the material's passes) is queued or building.
    Pending,
    /// The permutation guard refused the set: it is never built and the draw keeps its
    /// [`GraphFallback`] for good.
    Refused,
    /// The set failed to build (or its code is unknown): its draws are skipped.
    Failed,
    /// Nothing has asked for the set on this target yet (no frame has drawn the material and no
    /// prewarm covered it, or no frame has been drawn at all). The first frame that draws the
    /// material queues it.
    NotRequested,
}

impl GraphReadiness {
    /// The lowercase name agents and logs use (`no_graph`, `ready`, `pending`, `refused`,
    /// `failed`, `not_requested`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::NoGraph => "no_graph",
            Self::Ready => "ready",
            Self::Pending => "pending",
            Self::Refused => "refused",
            Self::Failed => "failed",
            Self::NotRequested => "not_requested",
        }
    }
}

/// Pipeline layouts a graph set is built against (cloned into worker jobs).
#[derive(Clone)]
pub(crate) struct GraphLayouts {
    /// View, object uniform, material.
    pub forward: wgpu::PipelineLayout,
    /// Shadow view-projection, object uniform, material (vertex-stage graphs).
    pub shadow: wgpu::PipelineLayout,
    /// Instanced GPU-driven layouts.
    pub instanced: InstancedLayouts,
    /// Velocity frame, velocity objects, material (vertex-stage graphs).
    pub velocity: wgpu::PipelineLayout,
}

/// Layouts of the instanced GPU-driven passes, with the material group appended for shadows.
#[derive(Clone)]
pub(crate) struct InstancedLayouts {
    /// View, instanced objects + slots, material.
    pub color: wgpu::PipelineLayout,
    /// View, objects, material.
    pub depth: wgpu::PipelineLayout,
    /// Shadow view-projection, objects, material.
    pub shadow: wgpu::PipelineLayout,
}

/// One pipeline of a graph set: built with the set when its pass is in the set's
/// [`GraphPassMask`], else on first use or by the background build (ADR-11035).
pub(crate) type GraphPipe = crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>;

/// Instanced GPU-driven pipelines of one graph.
pub(crate) struct InstancedGraphPipelines {
    pub color_opaque: GraphPipe,
    pub color_mask: GraphPipe,
    pub depth_opaque: GraphPipe,
    pub depth_mask: GraphPipe,
}

/// Every pipeline one graph draws with on one target.
pub(crate) struct GraphPipelineSet {
    pub depth: GraphPipe,
    pub color: GraphPipe,
    pub blend: GraphPipe,
    pub premul: GraphPipe,
    pub add: GraphPipe,
    /// Transmission's first blend (`fs_transmit` on the graph's base colour): what is behind ×
    /// the tinted transmittance. A transmissive graph draw then adds its own light with
    /// [`Self::add`] (ADR-347).
    pub transmit_mul: GraphPipe,
    /// The accumulation of order-independent transparency (`fs_oit`, ADR-2065): composed and built
    /// only when a frame of a profile that asks draws this graph translucent. `None` when the module
    /// failed to compose (logged): the graph then keeps the sorted run.
    pub oit: crate::pipeline_warm::DeferredPipeline<Option<wgpu::RenderPipeline>>,
    pub instanced: Option<InstancedGraphPipelines>,
    /// CPU-object shadow pipeline (vertex-stage graphs only).
    pub shadow: Option<GraphPipe>,
    /// Instanced shadow pipeline (vertex-stage graphs on GPU-driven targets).
    pub shadow_instanced: Option<GraphPipe>,
    /// Motion vectors (vertex-stage graphs only).
    pub velocity: Option<GraphPipe>,
    /// Draws need the second UV stream in vertex buffer slot 1.
    pub uv1: bool,
}

impl GraphPipelineSet {
    /// The pipelines of `passes` (those this set has), each with the pass it belongs to.
    fn pipes_of(&self, passes: GraphPassMask) -> Vec<&GraphPipe> {
        let colour = GraphPassMask::OPAQUE | GraphPassMask::MASKED;
        let mut all: Vec<(GraphPassMask, &GraphPipe)> = vec![
            (colour, &self.color),
            (GraphPassMask::DEPTH, &self.depth),
            (GraphPassMask::ALPHA_BLEND, &self.blend),
            (GraphPassMask::PREMULTIPLIED, &self.premul),
            (GraphPassMask::ADDITIVE | GraphPassMask::TRANSMISSION, &self.add),
            (GraphPassMask::TRANSMISSION, &self.transmit_mul),
        ];
        if let Some(inst) = &self.instanced {
            all.push((GraphPassMask::OPAQUE, &inst.color_opaque));
            all.push((GraphPassMask::MASKED, &inst.color_mask));
            all.push((GraphPassMask::DEPTH, &inst.depth_opaque));
            all.push((GraphPassMask::DEPTH, &inst.depth_mask));
        }
        for pipe in [&self.shadow, &self.shadow_instanced].into_iter().flatten() {
            all.push((GraphPassMask::SHADOW, pipe));
        }
        if let Some(pipe) = &self.velocity {
            all.push((GraphPassMask::VELOCITY, pipe));
        }
        all.into_iter()
            .filter(|(pass, _)| passes.intersects(*pass))
            .map(|(_, pipe)| pipe)
            .collect()
    }

    /// Whether the pipelines of `passes` can draw now: each built, or built here where this
    /// thread may wait for a compile (a warm job, a blocking scope, no warm workers). One that
    /// is missing is moved to the front of the warm workers' queue and this returns `false`:
    /// the caller draws the mesh with the standard surface this frame (ADR-11035).
    pub(crate) fn ready_for(&self, passes: GraphPassMask) -> bool {
        // Every missing pipe is asked for (not only the first), so they build side by side.
        let mut ready = true;
        for pipe in self.pipes_of(passes) {
            ready &= pipe.try_get().is_some();
        }
        ready
    }

    /// Whether every pipeline of `passes` is built, without asking for a missing one (the
    /// side-effect-free half of [`Self::ready_for`], for a readiness query).
    pub(crate) fn built_for(&self, passes: GraphPassMask) -> bool {
        self.pipes_of(passes).iter().all(|pipe| pipe.is_built())
    }

    /// The passes whose pipelines are already built in this set.
    pub(crate) fn built_mask(&self) -> GraphPassMask {
        let mut mask = GraphPassMask::NONE;
        if self.color.is_built()
            || self
                .instanced
                .as_ref()
                .is_some_and(|inst| inst.color_opaque.is_built())
        {
            mask |= GraphPassMask::OPAQUE;
        }
        if self.color.is_built()
            || self
                .instanced
                .as_ref()
                .is_some_and(|inst| inst.color_mask.is_built())
        {
            mask |= GraphPassMask::MASKED;
        }
        if self.depth.is_built()
            || self
                .instanced
                .as_ref()
                .is_some_and(|inst| inst.depth_opaque.is_built() || inst.depth_mask.is_built())
        {
            mask |= GraphPassMask::DEPTH;
        }
        if self.blend.is_built() {
            mask |= GraphPassMask::ALPHA_BLEND;
        }
        if self.premul.is_built() {
            mask |= GraphPassMask::PREMULTIPLIED;
        }
        if self.add.is_built() {
            mask |= GraphPassMask::ADDITIVE;
        }
        if self.transmit_mul.is_built() {
            mask |= GraphPassMask::TRANSMISSION;
        }
        if self.shadow.as_ref().is_some_and(GraphPipe::is_built)
            || self.shadow_instanced.as_ref().is_some_and(GraphPipe::is_built)
        {
            mask |= GraphPassMask::SHADOW;
        }
        if self.velocity.as_ref().is_some_and(GraphPipe::is_built) {
            mask |= GraphPassMask::VELOCITY;
        }
        mask
    }
}

fn module(
    device: &crate::TrackedDevice,
    label: &str,
    source: &str,
    file: &str,
    defs: HashMap<String, naga_oil::compose::ShaderDefValue>,
) -> Result<wgpu::ShaderModule, RenderError> {
    let module = {
        let _span = tracing::trace_span!("graph_compose").entered();
        // Every per-frame forward block when the module fits (ADR-10861); the material binding
        // matches this device's material layout (`bindless`).
        crate::forward_variants::compose_full_if_it_fits(source, file, |full| {
            let mut defs = defs.clone();
            if full {
                crate::forward_variants::add_extras_defs(&mut defs, crate::ForwardExtras::ALL);
            }
            crate::bindless::add_material_defs(device, &mut defs);
            defs
        })?
    };
    let _span = tracing::trace_span!("graph_shader_module").entered();
    Ok(device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Naga(Cow::Owned(module)),
    }))
}

fn primitive(double_sided: bool, cull_back: bool) -> wgpu::PrimitiveState {
    wgpu::PrimitiveState {
        topology: wgpu::PrimitiveTopology::TriangleList,
        cull_mode: if double_sided || !cull_back {
            None
        } else {
            Some(wgpu::Face::Back)
        },
        ..Default::default()
    }
}

fn depth_state(write: bool, compare: wgpu::CompareFunction) -> wgpu::DepthStencilState {
    wgpu::DepthStencilState {
        format: wgpu::TextureFormat::Depth32Float,
        depth_write_enabled: Some(write),
        depth_compare: Some(compare),
        stencil: wgpu::StencilState::default(),
        bias: wgpu::DepthBiasState::default(),
    }
}

/// One render pipeline of a graph set.
struct PipelineDesc<'a> {
    label: &'static str,
    layout: &'a wgpu::PipelineLayout,
    module: &'a wgpu::ShaderModule,
    fragment: &'static str,
    /// Colour target and blend; `None` for depth-only passes.
    color: Option<(wgpu::TextureFormat, Option<wgpu::BlendState>)>,
    depth: Option<wgpu::DepthStencilState>,
    primitive: wgpu::PrimitiveState,
    samples: u32,
    uv1: bool,
}

/// An owned [`PipelineDesc`], for a pipeline built after its set ([`GraphPipe`]).
struct PipeSpec {
    label: &'static str,
    layout: wgpu::PipelineLayout,
    module: wgpu::ShaderModule,
    fragment: &'static str,
    color: Option<(wgpu::TextureFormat, Option<wgpu::BlendState>)>,
    depth: Option<wgpu::DepthStencilState>,
    primitive: wgpu::PrimitiveState,
    samples: u32,
    uv1: bool,
}

impl PipeSpec {
    fn of(desc: &PipelineDesc<'_>) -> Self {
        Self {
            label: desc.label,
            layout: desc.layout.clone(),
            module: desc.module.clone(),
            fragment: desc.fragment,
            color: desc.color,
            depth: desc.depth.clone(),
            primitive: desc.primitive,
            samples: desc.samples,
            uv1: desc.uv1,
        }
    }

    fn build(&self, device: &wgpu::Device) -> wgpu::RenderPipeline {
        let d = &crate::device::TrackedDevice::observe(device);
        pipeline(
            d,
            PipelineDesc {
                label: self.label,
                layout: &self.layout,
                module: &self.module,
                fragment: self.fragment,
                color: self.color,
                depth: self.depth.clone(),
                primitive: self.primitive,
                samples: self.samples,
                uv1: self.uv1,
            },
        )
    }
}

/// The pipeline of `desc` in pass `pass`: built now when `build` asks for that pass, else a
/// [`GraphPipe`] built later (ADR-11035).
fn graph_pipe(
    device: &crate::device::TrackedDevice,
    build: GraphWarmOptions,
    pass: GraphPassMask,
    desc: PipelineDesc<'_>,
) -> GraphPipe {
    use std::sync::atomic::Ordering::Relaxed;
    let label = desc.label;
    // Nothing could build the rest later off the frame path: the whole set, as before.
    if build.passes.intersects(pass) || !crate::pipeline_warm::background_available() {
        GRAPH_PIPES_EAGER.fetch_add(1, Relaxed);
        return GraphPipe::ready(label, pipeline(device, desc));
    }
    GRAPH_PIPES_DEFERRED.fetch_add(1, Relaxed);
    let spec = PipeSpec::of(&desc);
    let device = wgpu::Device::clone(device);
    let later = move || {
        GRAPH_PIPES_LATE.fetch_add(1, Relaxed);
        spec.build(&device)
    };
    if build.background_rest {
        GraphPipe::new(label, later)
    } else {
        GraphPipe::on_demand(label, later)
    }
}

fn pipeline(device: &crate::device::TrackedDevice, desc: PipelineDesc<'_>) -> wgpu::RenderPipeline {
    let lab = LabVertex::layout();
    let two = [Some(lab.clone()), Some(UV1_LAYOUT)];
    let one = [Some(lab)];
    let targets = [desc.color.map(|(format, blend)| wgpu::ColorTargetState {
        format,
        blend,
        write_mask: wgpu::ColorWrites::ALL,
    })];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(desc.label),
        layout: Some(desc.layout),
        vertex: wgpu::VertexState {
            module: desc.module,
            entry_point: Some("vs_main"),
            buffers: if desc.uv1 { &two[..] } else { &one[..] },
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: desc.module,
            entry_point: Some(desc.fragment),
            targets: if desc.color.is_some() { &targets[..] } else { &[] },
            compilation_options: Default::default(),
        }),
        primitive: desc.primitive,
        depth_stencil: desc.depth,
        multisample: wgpu::MultisampleState {
            count: desc.samples.max(1),
            mask: u64::MAX,
            alpha_to_coverage_enabled: false,
        },
        multiview_mask: None,
        cache: crate::pipeline_cache::cache_for(&device).as_deref(),
    })
}

/// The `OIT` module of `code` and its accumulation pipeline (`crate::oit`, ADR-2065): built on first
/// use, because most graphs are never asked for it.
fn oit_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    target: GraphTarget,
    code: &GraphCode,
    brdf: crate::BrdfEnergy,
) -> Result<wgpu::RenderPipeline, RenderError> {
    let d = &crate::device::TrackedDevice::observe(device);
    let forward = forward_source_with_code(code)?;
    let mut extra = vec!["ALPHA_TEST", "OIT", "skip_srgb_encode"];
    if target.sun_rt {
        extra.push(crate::hwrt::SUN_SHADOW_RT_DEF);
    }
    let file = "lab_forward_graph.wgsl";
    let module = crate::brdf_energy::compose_with_model(brdf, || {
        module(
            d,
            "lab_forward_graph_oit",
            &forward,
            file,
            code_defs(code, &extra),
        )
    })?;
    let lab = LabVertex::layout();
    let two = [Some(lab.clone()), Some(UV1_LAYOUT)];
    let one = [Some(lab)];
    Ok(d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("graph oit"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs_main"),
            buffers: if code.uv1 { &two[..] } else { &one[..] },
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs_oit"),
            targets: &crate::oit::accum_targets(),
            compilation_options: Default::default(),
        }),
        primitive: primitive(target.double_sided, true),
        depth_stencil: Some(depth_state(false, wgpu::CompareFunction::LessEqual)),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: crate::pipeline_cache::cache_for(d).as_deref(),
    }))
}

/// Builds every pipeline of `code` for `target`.
///
/// # Errors
///
/// [`RenderError::Shader`] when a module fails to compose (a compiler bug: graphs are validated
/// when compiled and when cooked).
pub(crate) fn build_set(
    device: &wgpu::Device,
    layouts: &GraphLayouts,
    target: GraphTarget,
    code: &GraphCode,
    build: GraphWarmOptions,
    brdf: crate::BrdfEnergy,
) -> Result<GraphPipelineSet, RenderError> {
    crate::brdf_energy::compose_with_model(brdf, || {
        build_set_inner(device, layouts, target, code, build, brdf)
    })
}

fn build_set_inner(
    device: &wgpu::Device,
    layouts: &GraphLayouts,
    target: GraphTarget,
    code: &GraphCode,
    build: GraphWarmOptions,
    brdf: crate::BrdfEnergy,
) -> Result<GraphPipelineSet, RenderError> {
    let d = &crate::device::TrackedDevice::observe(device);
    let pipe = |pass: GraphPassMask, desc: PipelineDesc<'_>| graph_pipe(d, build, pass, desc);
    let forward = forward_source_with_code(code)?;
    let encode: &[&str] = if target.encode { &[] } else { &["skip_srgb_encode"] };
    let defs = |extra: &[&str]| {
        let mut all = extra.to_vec();
        all.extend_from_slice(encode);
        if target.sun_rt {
            all.push(crate::hwrt::SUN_SHADOW_RT_DEF);
        }
        code_defs(code, &all)
    };
    let file = "lab_forward_graph.wgsl";
    let cpu = module(d, "lab_forward_graph", &forward, file, defs(&["ALPHA_TEST"]))?;
    let uv1 = code.uv1;
    let additive = wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        },
    };
    let forward_desc = |label, blend: Option<wgpu::BlendState>, write: bool| PipelineDesc {
        label,
        layout: &layouts.forward,
        module: &cpu,
        fragment: "fs_main",
        color: Some((target.format, blend)),
        depth: Some(depth_state(write, wgpu::CompareFunction::LessEqual)),
        primitive: primitive(target.double_sided, true),
        samples: target.samples,
        uv1,
    };
    let color = pipe(
        GraphPassMask::OPAQUE | GraphPassMask::MASKED,
        forward_desc("graph forward", None, true),
    );
    let blend = pipe(
        GraphPassMask::ALPHA_BLEND,
        forward_desc("graph blend", Some(wgpu::BlendState::ALPHA_BLENDING), false),
    );
    let premul = pipe(
        GraphPassMask::PREMULTIPLIED,
        forward_desc(
            "graph premul",
            Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            false,
        ),
    );
    let add = pipe(
        GraphPassMask::ADDITIVE | GraphPassMask::TRANSMISSION,
        forward_desc("graph additive", Some(additive), false),
    );
    // `dst ×= transmittance`, keeping the target's alpha (the HDR target carries the SSR
    // roughness there), as the standard "lab transmit multiply" pipeline.
    let keep_alpha = wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Zero,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    };
    let transmit_mul = pipe(
        GraphPassMask::TRANSMISSION,
        PipelineDesc {
            fragment: "fs_transmit",
            ..forward_desc(
                "graph transmit multiply",
                Some(wgpu::BlendState {
                    color: wgpu::BlendComponent {
                        src_factor: wgpu::BlendFactor::Dst,
                        dst_factor: wgpu::BlendFactor::Zero,
                        operation: wgpu::BlendOperation::Add,
                    },
                    alpha: keep_alpha,
                }),
                false,
            )
        },
    );
    let depth = pipe(
        GraphPassMask::DEPTH,
        PipelineDesc {
            label: "graph depth",
            layout: &layouts.forward,
            module: &cpu,
            fragment: "fs_depth",
            color: None,
            depth: Some(depth_state(true, wgpu::CompareFunction::LessEqual)),
            primitive: primitive(target.double_sided, true),
            samples: target.samples,
            uv1,
        },
    );

    let instanced = if target.instanced {
        let inst = &layouts.instanced;
        let color_module = |mask: bool| {
            let extra: &[&str] = if mask {
                &["GPU_DRIVEN", "GPU_INSTANCED", "ALPHA_TEST"]
            } else {
                &["GPU_DRIVEN", "GPU_INSTANCED"]
            };
            module(d, "lab_forward_graph_instanced", &forward, file, defs(extra))
        };
        let depth_module = |mask: bool| {
            let extra: &[&str] = if mask {
                &["GPU_DRIVEN", "ALPHA_TEST"]
            } else {
                &["GPU_DRIVEN"]
            };
            module(
                d,
                "lab_forward_graph_depth_instanced",
                &forward,
                file,
                code_defs(code, extra),
            )
        };
        let color_pipe = |pass: GraphPassMask, module: &wgpu::ShaderModule, label| {
            pipe(
                pass,
                PipelineDesc {
                    label,
                    layout: &inst.color,
                    module,
                    fragment: "fs_main",
                    color: Some((target.format, None)),
                    depth: Some(depth_state(true, wgpu::CompareFunction::LessEqual)),
                    primitive: primitive(target.double_sided, true),
                    samples: target.samples,
                    uv1,
                },
            )
        };
        let depth_pipe = |module: &wgpu::ShaderModule, label| {
            pipe(
                GraphPassMask::DEPTH,
                PipelineDesc {
                    label,
                    layout: &inst.depth,
                    module,
                    fragment: "fs_depth",
                    color: None,
                    depth: Some(depth_state(true, wgpu::CompareFunction::LessEqual)),
                    primitive: primitive(target.double_sided, true),
                    samples: target.samples,
                    uv1,
                },
            )
        };
        let (opaque, mask) = (color_module(false)?, color_module(true)?);
        let (depth_opaque, depth_mask) = (depth_module(false)?, depth_module(true)?);
        Some(InstancedGraphPipelines {
            color_opaque: color_pipe(GraphPassMask::OPAQUE, &opaque, "graph forward (instanced)"),
            color_mask: color_pipe(GraphPassMask::MASKED, &mask, "graph forward mask (instanced)"),
            depth_opaque: depth_pipe(&depth_opaque, "graph depth (instanced)"),
            depth_mask: depth_pipe(&depth_mask, "graph depth mask (instanced)"),
        })
    } else {
        None
    };

    // Vertex-stage graphs: the displaced surface casts the shadow and writes the motion.
    let (mut shadow, mut shadow_instanced, mut velocity) = (None, None, None);
    if let Some(source) = vertex_host_source(code, false)? {
        let shadow_desc = |label, layout, module| PipelineDesc {
            label,
            layout,
            module,
            fragment: "fs_main",
            color: None,
            // `Less` and no pipeline bias, like the standard shadow pipelines.
            depth: Some(depth_state(true, wgpu::CompareFunction::Less)),
            primitive: primitive(target.double_sided, true),
            samples: 1,
            uv1,
        };
        let cpu_shadow = module(
            d,
            "lab_shadow_graph",
            &source,
            "lab_shadow_graph.wgsl",
            vertex_host_defs(code, &[]),
        )?;
        shadow = Some(pipe(
            GraphPassMask::SHADOW,
            shadow_desc("graph shadow", &layouts.shadow, &cpu_shadow),
        ));
        if target.instanced {
            let gpu_shadow = module(
                d,
                "lab_shadow_graph_instanced",
                &source,
                "lab_shadow_graph.wgsl",
                vertex_host_defs(code, &["GPU_DRIVEN"]),
            )?;
            shadow_instanced = Some(pipe(
                GraphPassMask::SHADOW,
                shadow_desc("graph shadow (instanced)", &layouts.instanced.shadow, &gpu_shadow),
            ));
        }
    }
    if let Some(source) = vertex_host_source(code, true)? {
        let velocity_module = module(
            d,
            "velocity_graph",
            &source,
            "velocity_graph.wgsl",
            vertex_host_defs(code, &[]),
        )?;
        velocity = Some(pipe(
            GraphPassMask::VELOCITY,
            PipelineDesc {
                label: "graph velocity",
                layout: &layouts.velocity,
                module: &velocity_module,
                fragment: "fs_main",
                color: Some((wgpu::TextureFormat::Rgba16Float, None)),
                // The velocity pass keeps the latest draw per pixel: each instance writes its
                // draw-order key as depth (`taau::order_depth`), as the standard pipeline does.
                // Cull matches the colour draw: a double-sided graph writes motion from behind.
                depth: Some(depth_state(true, wgpu::CompareFunction::GreaterEqual)),
                primitive: primitive(target.double_sided, true),
                samples: 1,
                uv1,
            },
        ));
    }
    let oit = {
        let (device, layout, code) = (wgpu::Device::clone(device), layouts.forward.clone(), code.clone());
        crate::pipeline_warm::DeferredPipeline::on_demand("graph oit", move || {
            oit_pipeline(&device, &layout, target, &code, brdf)
                .map_err(|err| tracing::error!(target: "regia_render", "graph oit variant: {err}"))
                .ok()
        })
    };
    Ok(GraphPipelineSet {
        depth,
        color,
        blend,
        premul,
        add,
        transmit_mul,
        oit,
        instanced,
        shadow,
        shadow_instanced,
        velocity,
        uv1,
    })
}

type SetKey = (GraphTarget, u64, crate::BrdfEnergy);

/// The work of one queued set. A real job's closure captures the code, the layouts and a
/// device clone; a closure keeps the workers' shutdown protocol testable without a GPU.
type BuildFn = Box<dyn FnOnce() -> Result<GraphPipelineSet, RenderError> + Send>;

struct Job {
    key: SetKey,
    build: BuildFn,
}

type Done = (SetKey, Result<GraphPipelineSet, RenderError>);

/// Takes a job while the caller holds the receiver lock. The receive operation may block;
/// check stop on both sides so an out-of-band stop still answers a job received during it.
fn receive_job(
    stop: &std::sync::atomic::AtomicBool,
    done: &mpsc::Sender<Done>,
    receive: impl FnOnce() -> Result<Job, mpsc::RecvError>,
) -> Option<Job> {
    if stop.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let job = receive().ok()?;
    if stop.load(std::sync::atomic::Ordering::Acquire) {
        let Job { key, build } = job;
        drop(build);
        let _ = done.send((
            key,
            Err(RenderError::Shader(
                "material graph build cancelled at shutdown".into(),
            )),
        ));
        return None;
    }
    Some(job)
}

/// The message of a caught panic payload (`&str` or `String`; anything else is opaque).
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_string())
}

/// What [`GraphPipelineCache::resolve`] found.
pub(crate) enum Resolved {
    /// Draw with this set.
    Ready(Arc<GraphPipelineSet>),
    /// Still building: draw with the standard surface.
    Pending,
    /// Not on the cooked permutation list and refused ([`crate::PermutationEnforcement::Fallback`]):
    /// draw with the standard surface, nothing is built.
    Refused,
    /// The set cannot be built (or the code is unknown): skip the draw.
    Failed,
}

/// Graph pipeline sets by (target, code key).
pub(crate) struct GraphPipelineCache {
    ready: HashMap<SetKey, Arc<GraphPipelineSet>>,
    pending: HashSet<SetKey>,
    /// An async build was queued since an extracted-frame warm last budgeted a wait.
    new_warm_work: bool,
    failed: HashMap<SetKey, String>,
    codes: HashMap<u64, GraphCode>,
    async_builds: bool,
    jobs: Option<mpsc::Sender<Job>>,
    /// The workers' end of the queue, so a shutdown drops queued jobs on its own thread. Weak:
    /// when every worker is gone the queue disconnects and `enqueue` falls back to inline.
    job_rx: Weak<Mutex<mpsc::Receiver<Job>>>,
    /// Set on drop: workers skip queued jobs (each holds a device clone) and exit.
    stop: Arc<std::sync::atomic::AtomicBool>,
    /// The worker threads, joined on drop so no device clone outlives the cache.
    workers: Vec<std::thread::JoinHandle<()>>,
    /// A device clone held until the workers are joined: a worker dropping a finished or
    /// cancelled job never releases the last clone, so `vkDestroyDevice` never runs on a
    /// worker (ADR-269).
    device: Option<wgpu::Device>,
    /// Longest a shutdown waits for builds already in the driver ([`shutdown_wait`]).
    join_wait: Duration,
    /// The clean exit's compile deadline ([`Self::stop_workers_for_exit`], ADR-10990): a later
    /// shutdown waits for builds in the driver until then at most.
    exit_join_by: Option<Instant>,
    done_tx: mpsc::Sender<Done>,
    done_rx: Mutex<mpsc::Receiver<Done>>,
    built_inline: u64,
    built_off: u64,
    fallback_draws: u64,
    skipped_draws: u64,
    /// The last frame's graph target and whether it ran the depth prepass: what a readiness
    /// query checks a material against.
    frame_context: Option<(GraphTarget, bool)>,
    targets_seen: Vec<GraphTarget>,
    /// The cooked permutation list check (`permutation_policy`, ADR-2026). Off by default.
    guard: crate::PermutationGuard,
    /// Sets the guard refused: never built, their draws use the standard surface.
    refused: HashSet<SetKey>,
}

impl Default for GraphPipelineCache {
    fn default() -> Self {
        let (done_tx, done_rx) = mpsc::channel();
        Self {
            ready: HashMap::new(),
            pending: HashSet::new(),
            new_warm_work: false,
            failed: HashMap::new(),
            codes: HashMap::new(),
            async_builds: false,
            jobs: None,
            job_rx: Weak::new(),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            workers: Vec::new(),
            device: None,
            join_wait: shutdown_wait(),
            exit_join_by: None,
            done_tx,
            done_rx: Mutex::new(done_rx),
            built_inline: 0,
            built_off: 0,
            fallback_draws: 0,
            skipped_draws: 0,
            frame_context: None,
            targets_seen: Vec::new(),
            guard: crate::PermutationGuard::off(),
            refused: HashSet::new(),
        }
    }
}

/// Longest a dropping [`GraphPipelineCache`] waits for its workers to finish the sets they are
/// building. A pipeline compile cannot be interrupted, and a worker left inside the NVIDIA
/// shader compiler when the process exits crashes the exit (ADR-269), so this is generous: it
/// only bounds a driver that hangs. Queued sets are not waited for; they are dropped unbuilt.
const WORKER_JOIN_WAIT: Duration = Duration::from_secs(30);

/// Longest a shutdown then waits for the GPU to go idle before releasing its device clone.
const GPU_IDLE_WAIT: Duration = Duration::from_secs(5);

/// [`WORKER_JOIN_WAIT`], or `REGIA_MATGRAPH_SHUTDOWN_WAIT_MS` (milliseconds) when set.
fn shutdown_wait() -> Duration {
    parse_shutdown_wait(
        regia_core::brand::env_var("REGIA_MATGRAPH_SHUTDOWN_WAIT_MS")
            .ok()
            .as_deref(),
    )
}

fn parse_shutdown_wait(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(WORKER_JOIN_WAIT, Duration::from_millis)
}

impl Drop for GraphPipelineCache {
    fn drop(&mut self) {
        self.shutdown_workers();
    }
}

impl GraphPipelineCache {
    /// Stops the workers and joins them: queued jobs are dropped unbuilt at once, and the
    /// builds already inside the driver are waited for (at most the join wait,
    /// [`WORKER_JOIN_WAIT`] by default), so no worker is inside the shader compiler when the
    /// process exits and the device is destroyed with the app (an NVIDIA quit crash,
    /// ADR-269). Then the GPU is waited for and the cache's device clone released on this
    /// thread. True when no worker is left running.
    pub(crate) fn shutdown_workers(&mut self) -> bool {
        self.stop_workers();
        let start = Instant::now();
        // Short once the device is lost: the deliberate exit skips the exit handlers (ADR-276).
        let deadline = start + crate::gpu_health::worker_wait(self.join_wait);
        let deadline = self.exit_join_by.map_or(deadline, |by| deadline.min(by));
        let mut running = 0;
        for handle in std::mem::take(&mut self.workers) {
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                running += 1;
            }
        }
        let waited = start.elapsed();
        if waited >= Duration::from_millis(100) {
            tracing::info!(
                target: "regia_render",
                "material graph shutdown waited {:.0} ms for builds in the driver",
                waited.as_secs_f64() * 1e3
            );
        }
        if running > 0 {
            // Last resort: a driver that hangs in a compile. The worker's job holds a device
            // clone, so the cache's clone is leaked rather than released: the device is then
            // never destroyed on the abandoned worker.
            tracing::warn!(
                target: "regia_render",
                "{running} material graph worker(s) still building {:.1} s after shutdown; left running",
                waited.as_secs_f64()
            );
            std::mem::forget(self.device.take());
            return false;
        }
        if let Some(device) = self.device.take() {
            let _span = tracing::info_span!("material_graph_shutdown_gpu_idle").entered();
            if let Err(err) = device.poll(wgpu::PollType::Wait {
                submission_index: None,
                // Bounded like the worker join: a lost device must not hold the exit for 5 s.
                timeout: Some(crate::gpu_health::worker_wait(GPU_IDLE_WAIT)),
            }) {
                tracing::debug!(target: "regia_render", %err, "material graph shutdown: GPU not idle; going on");
            }
        }
        true
    }

    /// [`Self::stop_workers`] for the clean exit (ADR-10990): the cache's later drop waits for a
    /// build in the driver until `join_wait` from now at most, then leaves it (the end of the
    /// process does not wait for these workers either).
    pub(crate) fn stop_workers_for_exit(&mut self, join_wait: Duration) -> usize {
        self.exit_join_by = Instant::now().checked_add(join_wait);
        self.stop_workers()
    }

    /// Tells the workers to stop without waiting for them: no more jobs are taken after the
    /// stop transition under the receiver lock. Queued jobs are dropped unbuilt on this thread;
    /// a worker that already took a job finishes it. The clean exit calls it first, so a build
    /// in flight finishes while the GPU drains instead of in
    /// the renderer's drop. Returns the queued jobs dropped.
    pub(crate) fn stop_workers(&mut self) -> usize {
        // Disconnects the queue: idle workers wake from `recv` and exit. A worker waiting in
        // `recv` holds the queue lock, and gets its answer at once now.
        self.jobs = None;
        let Some(rx) = self.job_rx.upgrade() else {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            return 0;
        };
        let queued: Vec<Job> = {
            let rx = rx.lock().unwrap_or_else(PoisonError::into_inner);
            // Receiving a job and accepting it for build must precede this transition, or
            // leave it in the queue for this thread to drop (see ADR-15494).
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            rx.try_iter().collect()
        };
        drop(rx);
        for job in &queued {
            self.pending.remove(&job.key);
        }
        queued.len()
    }

    /// Async (worker) or inline builds.
    pub(crate) fn set_async(&mut self, enabled: bool) {
        self.async_builds = enabled;
    }

    /// Whether builds go to workers ([`Self::set_async`]).
    pub(crate) fn is_async(&self) -> bool {
        self.async_builds
    }

    /// Installs the permutation guard (ADR-2026). Sets it refused before are forgotten, so a
    /// new list can admit them on their next draw.
    pub(crate) fn set_guard(&mut self, guard: crate::PermutationGuard) {
        self.guard = guard;
        self.refused.clear();
    }

    /// Takes the guard out (a stand-in renderer handing it to the warmed one), leaving it off.
    pub(crate) fn take_guard(&mut self) -> crate::PermutationGuard {
        self.refused.clear();
        std::mem::take(&mut self.guard)
    }

    /// A copy of the guard, for a stand-in renderer that may end up drawing the game.
    pub(crate) fn guard(&self) -> crate::PermutationGuard {
        self.guard.clone()
    }

    /// The permutation guard's counters.
    pub(crate) fn guard_stats(&self) -> crate::PermutationGuardStats {
        self.guard.stats()
    }

    /// Asks the guard about a set not known yet; remembers a refusal. True when it may be built.
    fn admitted(&mut self, key: SetKey) -> bool {
        if self.guard.admit(key.1, &key.0) == crate::PermutationAdmission::Refused {
            self.refused.insert(key);
            return false;
        }
        true
    }

    /// Remembers the code of `key` (materials register it on upload).
    pub(crate) fn register(&mut self, key: u64, code: &GraphCode) {
        self.codes.entry(key).or_insert_with(|| code.clone());
    }

    /// Installs finished worker builds.
    pub(crate) fn poll(&mut self) {
        let finished: Vec<Done> = match self.done_rx.lock() {
            Ok(rx) => rx.try_iter().collect(),
            Err(_) => Vec::new(),
        };
        for (key, result) in finished {
            self.install(key, result, false);
        }
    }

    fn install(&mut self, key: SetKey, result: Result<GraphPipelineSet, RenderError>, inline: bool) {
        self.pending.remove(&key);
        match result {
            Ok(set) => {
                if inline {
                    self.built_inline += 1;
                } else {
                    self.built_off += 1;
                }
                self.ready.insert(key, Arc::new(set));
            }
            Err(err) => {
                tracing::warn!(
                    target: "regia_render",
                    graph = key.1,
                    %err,
                    "material graph pipelines failed; its draws are skipped"
                );
                self.failed.insert(key, err.to_string());
            }
        }
    }

    fn spawn_workers(&mut self) -> bool {
        if self.jobs.is_some() {
            return true;
        }
        if self.stop.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        let (tx, rx) = mpsc::channel::<Job>();
        let rx = Arc::new(Mutex::new(rx));
        self.job_rx = Arc::downgrade(&rx);
        let mut spawned = 0;
        for index in 0..worker_count() {
            let rx = Arc::clone(&rx);
            let done = self.done_tx.clone();
            let stop = Arc::clone(&self.stop);
            // Registered (ADR-287): the end of the process waits for a build in the driver.
            let worker = regia_platform::GpuWorkerBuilder::new(format!("regia-matgraph-{index}"))
                // A quitting app does not wait for its compile (ADR-10990).
                .abandoned_at_exit()
                .spawn(move |gpu| {
                    // A background builder, like a warm worker: never the frame path.
                    crate::pipeline_warm::mark_background_builder(crate::WarmTier::Map);
                    loop {
                        let job = {
                            let Ok(rx) = rx.lock() else {
                                return;
                            };
                            let Some(job) = receive_job(&stop, &done, || rx.recv()) else {
                                return;
                            };
                            job
                        };
                        let _span = tracing::info_span!("material_graph_pipelines_async").entered();
                        let Job { key, build } = job;
                        let _call = gpu.driver_call();
                        // A panicking build (wgpu's default handler panics on a validation
                        // error) must still land a result: `settle` waits for every key. This
                        // holds in unwinding builds (dev, editor, tests); the shipping profile is
                        // `panic = "abort"`, where the panic ends the game with a crash report
                        // instead of skipping the material's draws.
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            crate::compile_budget::with_compile_slot(build)
                        }))
                        .unwrap_or_else(|panic| {
                            let message = panic_message(panic.as_ref());
                            tracing::error!(
                                target: "regia_render",
                                graph = key.1,
                                target_format = ?key.0.format,
                                %message,
                                "material graph pipeline build panicked; its draws are skipped"
                            );
                            Err(RenderError::Shader(format!(
                                "material graph build panicked: {message}"
                            )))
                        });
                        // The idle wait for the next job is not the last site's compile time.
                        crate::pipeline_warm::end_background_job();
                        if done.send((key, result)).is_err() {
                            return;
                        }
                    }
                });
            match worker {
                Ok(handle) => {
                    self.workers.push(handle);
                    spawned += 1;
                }
                Err(err) => {
                    tracing::warn!(target: "regia_render", %err, "material graph worker did not start")
                }
            }
        }
        if spawned == 0 {
            return false;
        }
        self.jobs = Some(tx);
        true
    }

    /// Queues `key` on a worker. False when the workers could not start.
    fn enqueue(
        &mut self,
        device: &wgpu::Device,
        layouts: &GraphLayouts,
        key: SetKey,
        build: GraphWarmOptions,
    ) -> bool {
        let Some(code) = self.codes.get(&key.1).cloned() else {
            return false;
        };
        if !self.spawn_workers() {
            return false;
        }
        if self.device.is_none() {
            self.device = Some(device.clone());
        }
        let (layouts, device) = (layouts.clone(), device.clone());
        self.send(
            key,
            Box::new(move || build_set(&device, &layouts, key.0, &code, build, key.2)),
        )
    }

    /// Sends one job to the running workers; marks `key` pending when it went.
    fn send(&mut self, key: SetKey, build: BuildFn) -> bool {
        let sent = self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(Job { key, build }).is_ok());
        if sent {
            self.pending.insert(key);
            self.new_warm_work = true;
        }
        sent
    }

    /// Queues an arbitrary build on the workers (tests: a fake slow build, no GPU).
    #[cfg(test)]
    fn enqueue_build(&mut self, key: SetKey, build: BuildFn) -> bool {
        self.spawn_workers() && self.send(key, build)
    }

    fn known(&self, key: &SetKey) -> bool {
        self.ready.contains_key(key) || self.pending.contains(key) || self.failed.contains_key(key)
    }

    /// Game-frame warms: the other forward module (ADR-2035) of every graph this cache has met,
    /// for every target it has drawn. Builds only the passes already built on the source target
    /// so narrow graph sets (such as alpha-blended fog materials) do not expand into full sets.
    /// Returns the sets started.
    pub(crate) fn prewarm_sun_twins(&mut self, device: &wgpu::Device, layouts: &GraphLayouts) -> usize {
        let codes: Vec<GraphCode> = self.codes.values().cloned().collect();
        let targets = self.targets_seen().to_vec();
        // The model `prewarm` keys and builds the twins with.
        let brdf = crate::brdf_energy::stamp_brdf();
        let mut started = 0;
        for target in targets {
            let twin = GraphTarget {
                sun_rt: !target.sun_rt,
                ..target
            };
            for code in &codes {
                let passes = self
                    .ready
                    .get(&(target, code.key(), brdf))
                    .map(|set| set.built_mask())
                    .filter(|mask| *mask != GraphPassMask::NONE)
                    .unwrap_or(GraphPassMask::ALL);
                let build = GraphWarmOptions {
                    passes,
                    background_rest: false,
                };
                started += usize::from(self.prewarm(device, layouts, twin, code, build));
            }
        }
        started
    }

    /// Adopts ready graph pipeline sets from a warmed renderer whose forward/graph layouts match.
    pub(crate) fn adopt_from(&mut self, other: &mut Self) -> bool {
        let mut moved = false;
        for (key, code) in &other.codes {
            self.codes.entry(*key).or_insert_with(|| code.clone());
        }
        for (set_key, set) in other.ready.drain() {
            if !self.ready.contains_key(&set_key) && !self.pending.contains(&set_key) {
                self.ready.insert(set_key, set);
                if !self.targets_seen.contains(&set_key.0) {
                    self.targets_seen.push(set_key.0);
                }
                moved = true;
            }
        }
        moved
    }

    /// Prewarm: queue `code` for `target` (async mode) or build it now (inline mode, off the
    /// frame path). Returns true when a build was started or done.
    pub(crate) fn prewarm(
        &mut self,
        device: &wgpu::Device,
        layouts: &GraphLayouts,
        target: GraphTarget,
        code: &GraphCode,
        build: GraphWarmOptions,
    ) -> bool {
        let brdf = crate::brdf_energy::stamp_brdf();
        let key = (target, code.key(), brdf);
        self.register(key.1, code);
        if self.known(&key) || self.refused.contains(&key) || !self.admitted(key) {
            return false;
        }
        if self.async_builds && self.enqueue(device, layouts, key, build) {
            return true;
        }
        let _span = tracing::info_span!("material_graph_prewarm").entered();
        let result = crate::compile_budget::with_compile_slot(|| {
            build_set(device, layouts, target, code, build, brdf)
        });
        self.install(key, result, false);
        true
    }

    /// The set for `key` on the frame path. Inline mode builds a missing set now; async mode
    /// queues it and reports [`Resolved::Pending`]. With `defer` (the frame load budget's pipeline
    /// cap, ADR-7884) a missing set is queued even in inline mode. When the workers cannot take it
    /// (they cannot start, or were shut down), a deferred set is built here only with
    /// `inline_allowed` (the frame has built nothing yet: at most one set per frame past the cap,
    /// like the mesh that crosses the upload cap); otherwise it is [`Resolved::Pending`] and asked
    /// for again next frame (ADR-8122).
    pub(crate) fn resolve(
        &mut self,
        device: &wgpu::Device,
        layouts: &GraphLayouts,
        target: GraphTarget,
        key: u64,
        passes: GraphPassMask,
        (defer, inline_allowed): (bool, bool),
    ) -> Resolved {
        if !self.targets_seen.contains(&target) {
            self.targets_seen.push(target);
        }
        let brdf = crate::brdf_energy::stamp_brdf();
        let set_key = (target, key, brdf);
        if let Some(set) = self.ready.get(&set_key) {
            return Resolved::Ready(Arc::clone(set));
        }
        if self.failed.contains_key(&set_key) {
            return Resolved::Failed;
        }
        if self.pending.contains(&set_key) {
            return Resolved::Pending;
        }
        // Unknown code is not a decision: a guard would count it again every frame.
        let Some(code) = self.codes.get(&key).cloned() else {
            return Resolved::Failed;
        };
        if self.refused.contains(&set_key) || !self.admitted(set_key) {
            return Resolved::Refused;
        }
        let build = GraphWarmOptions {
            passes,
            background_rest: false,
        };
        if (self.async_builds || defer) && self.enqueue(device, layouts, set_key, build) {
            return Resolved::Pending;
        }
        if defer && !inline_allowed {
            // Nothing queued: the next frame asks again (and builds it first thing if the
            // workers still cannot take it).
            return Resolved::Pending;
        }
        let _span = tracing::info_span!("material_graph_pipelines").entered();
        let result = crate::compile_budget::with_compile_slot(|| {
            build_set(device, layouts, target, &code, build, brdf)
        });
        self.install(set_key, result, true);
        match self.ready.get(&set_key) {
            Some(set) => Resolved::Ready(Arc::clone(set)),
            None => Resolved::Failed,
        }
    }

    /// Counts a draw that fell back to the standard surface.
    pub(crate) fn note_fallback(&mut self) {
        self.fallback_draws += 1;
    }

    /// Counts a draw left out because its set was not ready and its material skips.
    pub(crate) fn note_skip(&mut self) {
        self.skipped_draws += 1;
    }

    /// Records the frame's graph target and depth-prepass state for [`Self::readiness`].
    pub(crate) fn set_frame_context(&mut self, target: GraphTarget, depth_prepass: bool) {
        self.frame_context = Some((target, depth_prepass));
    }

    /// The last frame's graph target and depth-prepass state (`None` before the first frame).
    pub(crate) fn frame_context(&self) -> Option<(GraphTarget, bool)> {
        self.frame_context
    }

    /// The state of the set for `key` on `target`, for the draws of `passes`. Asks for nothing:
    /// a missing set or pipeline stays missing.
    pub(crate) fn readiness(&self, target: GraphTarget, key: u64, passes: GraphPassMask) -> GraphReadiness {
        let set_key = (target, key, crate::brdf_energy::stamp_brdf());
        if let Some(set) = self.ready.get(&set_key) {
            return if set.built_for(passes) {
                GraphReadiness::Ready
            } else {
                GraphReadiness::Pending
            };
        }
        if self.failed.contains_key(&set_key) {
            GraphReadiness::Failed
        } else if self.pending.contains(&set_key) {
            GraphReadiness::Pending
        } else if self.refused.contains(&set_key) {
            GraphReadiness::Refused
        } else {
            GraphReadiness::NotRequested
        }
    }

    /// One bounded wait per batch. Later warm rounds poll the same outstanding workers.
    pub(crate) fn take_warm_budget(&mut self, remaining: Duration) -> Duration {
        if std::mem::take(&mut self.new_warm_work) {
            remaining
        } else {
            Duration::ZERO
        }
    }

    /// Blocks until every queued build has landed (level load; never on the frame path).
    pub(crate) fn settle(&mut self) {
        while !self.pending.is_empty() {
            let next = match self.done_rx.lock() {
                Ok(rx) => rx.recv(),
                Err(_) => return,
            };
            match next {
                Ok((key, result)) => self.install(key, result, false),
                Err(_) => return,
            }
        }
    }

    /// [`Self::settle`] until `deadline`: installs every build that lands by then and returns
    /// whether none is left pending (the rest keep building and land through [`Self::poll`]).
    pub(crate) fn settle_until(&mut self, deadline: std::time::Instant) -> bool {
        self.poll();
        while !self.pending.is_empty() {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let next = match self.done_rx.lock() {
                Ok(rx) => rx.recv_timeout(deadline - now),
                Err(_) => return false,
            };
            match next {
                Ok((key, result)) => self.install(key, result, false),
                Err(mpsc::RecvTimeoutError::Timeout) => return false,
                Err(mpsc::RecvTimeoutError::Disconnected) => return self.pending.is_empty(),
            }
        }
        true
    }

    /// Targets the frame path has drawn graphs on, first use first.
    pub(crate) fn targets_seen(&self) -> &[GraphTarget] {
        &self.targets_seen
    }

    /// Counters.
    pub(crate) fn stats(&self) -> GraphPipelineStats {
        GraphPipelineStats {
            ready: self.ready.len(),
            pending: self.pending.len(),
            failed: self.failed.len(),
            built_on_frame_path: self.built_inline,
            built_off_frame_path: self.built_off,
            fallback_draws: self.fallback_draws,
            skipped_draws: self.skipped_draws,
        }
    }
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// The workers own device clones while they build: the cache must join them when it goes
    /// away, so the device is not released during process exit (an NVIDIA quit crash).
    #[test]
    fn shutting_the_cache_down_joins_its_workers() {
        let mut cache = GraphPipelineCache::default();
        assert!(cache.spawn_workers());
        assert!(!cache.workers.is_empty());
        assert!(cache.shutdown_workers(), "idle workers must end at once");
        assert!(cache.workers.is_empty());
        assert!(!cache.spawn_workers(), "no new workers after shutdown");
    }

    fn key(n: u64) -> SetKey {
        (GraphTarget::HDR, n, crate::BrdfEnergy::Legacy)
    }

    fn fake_result() -> Result<GraphPipelineSet, RenderError> {
        Err(RenderError::Shader("fake build".into()))
    }

    #[test]
    fn only_new_graph_jobs_receive_another_frame_warm_budget() {
        let mut cache = GraphPipelineCache::default();
        let budget = Duration::from_secs(2);
        assert_eq!(cache.take_warm_budget(budget), Duration::ZERO);
        let (release, wait) = mpsc::channel::<()>();
        assert!(cache.enqueue_build(
            key(1),
            Box::new(move || {
                let _ = wait.recv();
                fake_result()
            })
        ));
        assert_eq!(cache.take_warm_budget(budget), budget);
        assert_eq!(cache.stats().pending, 1);
        assert_eq!(cache.take_warm_budget(budget), Duration::ZERO);
        assert!(cache.enqueue_build(key(2), Box::new(fake_result)));
        assert_eq!(cache.take_warm_budget(budget), budget);
        drop(release);
        cache.settle();
        assert_eq!(cache.stats().pending, 0);
        assert_eq!(cache.take_warm_budget(budget), Duration::ZERO);
    }

    /// Stands in for a queued job's captures: records whether its build ran and the thread
    /// that dropped it.
    struct Probe {
        ran: Arc<AtomicBool>,
        dropped_on: Arc<Mutex<Vec<std::thread::ThreadId>>>,
    }

    impl Probe {
        fn run(&self) {
            self.ran.store(true, Ordering::SeqCst);
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.dropped_on
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(std::thread::current().id());
        }
    }

    fn wait_for(count: &AtomicUsize, n: usize) {
        let start = Instant::now();
        while count.load(Ordering::SeqCst) < n {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "fake builds did not start"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    // Each scenario waits for all its workers to hold compile slots before stopping.
    // Serialize the scenarios so they cannot split the shared budget and deadlock.
    static SHUTDOWN_TEST: Mutex<()> = Mutex::new(());

    /// A build already in the driver is waited for; a queued build never starts and is
    /// dropped on the thread that shuts the cache down.
    #[test]
    fn shutdown_waits_for_running_builds_and_drops_queued_ones() {
        let _serial = SHUTDOWN_TEST.lock().unwrap_or_else(PoisonError::into_inner);
        check_shutdown_waits_for_running_builds_and_drops_queued_ones();
    }

    #[test]
    fn shutdown_drops_queued_jobs_on_the_caller_under_repeated_contention() {
        let _serial = SHUTDOWN_TEST.lock().unwrap_or_else(PoisonError::into_inner);
        for _ in 0..50 {
            check_shutdown_waits_for_running_builds_and_drops_queued_ones();
        }
    }

    fn check_shutdown_waits_for_running_builds_and_drops_queued_ones() {
        let mut cache = GraphPipelineCache::default();
        cache.join_wait = Duration::from_secs(30);
        assert!(cache.spawn_workers());
        let workers = cache.workers.len();
        let (started, starts) = mpsc::channel();
        let finished = Arc::new(AtomicUsize::new(0));
        for n in 0..workers {
            let (started, finished) = (started.clone(), Arc::clone(&finished));
            let stop = Arc::clone(&cache.stop);
            assert!(cache.enqueue_build(
                key(n as u64),
                Box::new(move || {
                    started.send(()).expect("build start receiver");
                    // No worker finishes until shutdown owns the queue and publishes stop.
                    while !stop.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    finished.fetch_add(1, Ordering::SeqCst);
                    fake_result()
                }),
            ));
        }
        // Every worker is inside a build: the next jobs stay queued.
        drop(started);
        for _ in 0..workers {
            starts.recv().expect("every worker started a build");
        }
        let ran = Arc::new(AtomicBool::new(false));
        let dropped_on = Arc::new(Mutex::new(Vec::new()));
        for n in 0..3 {
            let probe = Probe {
                ran: Arc::clone(&ran),
                dropped_on: Arc::clone(&dropped_on),
            };
            assert!(cache.enqueue_build(
                key(1000 + n),
                Box::new(move || {
                    probe.run();
                    fake_result()
                }),
            ));
        }
        assert_eq!(cache.stats().pending, workers + 3);

        assert!(
            cache.shutdown_workers(),
            "running builds must be waited for, not abandoned"
        );
        assert!(cache.workers.is_empty());
        assert_eq!(
            finished.load(Ordering::SeqCst),
            workers,
            "every running build finished before shutdown returned"
        );
        assert!(
            !ran.load(Ordering::SeqCst),
            "a queued build must not start after shutdown"
        );
        let dropped = dropped_on.lock().unwrap_or_else(PoisonError::into_inner).clone();
        assert_eq!(dropped.len(), 3, "every queued job is dropped by the shutdown");
        assert!(
            dropped.iter().all(|id| *id == std::thread::current().id()),
            "queued jobs are dropped on the shutting-down thread, not on a worker"
        );
        // The running builds' results landed; the queued keys are no longer pending.
        cache.poll();
        let stats = cache.stats();
        assert_eq!((stats.pending, stats.failed), (0, workers));
    }

    /// An out-of-band stop during a receive still answers the taken job, so `settle`
    /// cannot wait forever. The receive callback fixes the interleaving without a sleep.
    #[test]
    fn a_job_taken_after_the_stop_is_answered_not_left_pending() {
        let mut cache = GraphPipelineCache::default();
        let (tx, rx) = mpsc::channel();
        cache.jobs = Some(tx);
        let rx = Mutex::new(rx);
        let ran = Arc::new(AtomicBool::new(false));
        let probe = Probe {
            ran: Arc::clone(&ran),
            dropped_on: Arc::new(Mutex::new(Vec::new())),
        };
        assert!(cache.send(
            key(7),
            Box::new(move || {
                probe.run();
                fake_result()
            }),
        ));
        let rx = rx.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            receive_job(&cache.stop, &cache.done_tx, || {
                cache.stop.store(true, Ordering::Release);
                rx.recv()
            })
            .is_none()
        );
        cache.poll();
        assert_eq!(cache.stats().pending, 0, "the canceled job must have a result");
        cache.settle();
        assert!(!ran.load(Ordering::SeqCst), "a stopped cache must not build");
        let stats = cache.stats();
        assert_eq!((stats.pending, stats.failed), (0, 1));
    }

    #[test]
    fn a_stopped_worker_leaves_queued_jobs_for_the_shutdown_thread() {
        let mut cache = GraphPipelineCache::default();
        cache.stop_workers();
        assert!(!cache.spawn_workers(), "even an empty cache stays stopped");
        assert!(
            receive_job(&cache.stop, &cache.done_tx, || {
                panic!("a stopped worker must not receive another job")
            })
            .is_none()
        );
    }

    /// A driver that hangs in a compile: the shutdown gives up after its limit (the last
    /// resort) and reports the worker left running.
    #[test]
    fn shutdown_gives_up_on_a_build_past_its_limit() {
        let mut cache = GraphPipelineCache::default();
        cache.join_wait = Duration::from_millis(50);
        let started = Arc::new(AtomicUsize::new(0));
        let (release, released) = mpsc::channel::<()>();
        let s = Arc::clone(&started);
        assert!(cache.enqueue_build(
            key(1),
            Box::new(move || {
                s.fetch_add(1, Ordering::SeqCst);
                let _ = released.recv_timeout(Duration::from_secs(30));
                fake_result()
            }),
        ));
        wait_for(&started, 1);
        assert!(!cache.shutdown_workers(), "a build past the limit is reported");
        assert!(cache.workers.is_empty());
        // Lets the abandoned worker end.
        drop(release);
    }

    #[test]
    fn shutdown_wait_reads_the_override_in_milliseconds() {
        assert_eq!(parse_shutdown_wait(None), WORKER_JOIN_WAIT);
        assert_eq!(parse_shutdown_wait(Some("2500")), Duration::from_millis(2500));
        assert_eq!(parse_shutdown_wait(Some(" 0 ")), Duration::ZERO);
        assert_eq!(parse_shutdown_wait(Some("soon")), WORKER_JOIN_WAIT);
    }

    /// Spec 13 § 2c: material-graph workers are a quarter of the hardware threads, 2..=8, and a
    /// positive `REGIA_MATGRAPH_WORKERS` overrides the count.
    #[test]
    fn worker_count_is_a_quarter_of_the_threads_clamped_to_two_to_eight() {
        assert_eq!(worker_count_from(None, Some(4), None), 2);
        assert_eq!(worker_count_from(None, Some(16), None), 4);
        assert_eq!(worker_count_from(None, Some(32), None), 8);
        assert_eq!(worker_count_from(None, Some(128), None), 8);
        assert_eq!(worker_count_from(None, None, None), 2);
        assert_eq!(worker_count_from(Some("12"), Some(4), None), 12);
        assert_eq!(
            worker_count_from(Some("0"), Some(16), None),
            4,
            "zero is not a count"
        );
        assert_eq!(worker_count_from(Some("many"), Some(16), None), 4);
        assert_eq!(worker_count_from(None, Some(8), Some(3)), 3);
        assert_eq!(worker_count_from(Some("1"), Some(8), Some(3)), 1);
        assert_eq!(worker_count_from(Some("0"), Some(8), Some(3)), 3);
    }

    /// The readiness query reports the cache's record of a set without asking for it, and the
    /// frame context starts empty.
    #[test]
    fn readiness_reports_pending_refused_failed_and_unrequested_sets() {
        let _lock = crate::brdf_energy::lock_process_for_test();
        let _restore = crate::brdf_energy::ProcessRestore(crate::process_brdf_energy());
        crate::set_process_brdf_energy(crate::BrdfEnergy::Legacy);
        let mut cache = GraphPipelineCache::default();
        assert_eq!(cache.frame_context(), None);
        let t = GraphTarget::HDR;
        let passes = GraphPassMask::ALPHA_BLEND;
        let brdf = crate::BrdfEnergy::Legacy;
        assert_eq!(cache.readiness(t, 1, passes), GraphReadiness::NotRequested);
        cache.pending.insert((t, 1, brdf));
        cache.refused.insert((t, 2, brdf));
        cache.failed.insert((t, 3, brdf), "bad code".into());
        assert_eq!(cache.readiness(t, 1, passes), GraphReadiness::Pending);
        assert_eq!(cache.readiness(t, 2, passes), GraphReadiness::Refused);
        assert_eq!(cache.readiness(t, 3, passes), GraphReadiness::Failed);
        // Another target is another set.
        let ds = GraphTarget {
            double_sided: true,
            ..t
        };
        assert_eq!(cache.readiness(ds, 1, passes), GraphReadiness::NotRequested);
        assert_eq!(cache.stats().pending, 1, "the query asked for nothing");
        cache.set_frame_context(ds, true);
        assert_eq!(cache.frame_context(), Some((ds, true)));
        cache.note_skip();
        cache.note_skip();
        cache.note_fallback();
        assert_eq!(
            (cache.stats().skipped_draws, cache.stats().fallback_draws),
            (2, 1)
        );
        cache.pending.clear();
    }

    #[test]
    fn kib_render_material_models_graph_cache_keys_include_the_model() {
        let _lock = crate::brdf_energy::lock_process_for_test();
        let _restore = crate::brdf_energy::ProcessRestore(crate::process_brdf_energy());
        crate::set_process_brdf_energy(crate::BrdfEnergy::Legacy);
        let mut cache = GraphPipelineCache::default();
        let t = GraphTarget::HDR;
        let passes = GraphPassMask::OPAQUE;
        cache.pending.insert((t, 42, crate::BrdfEnergy::Legacy));
        assert_eq!(cache.readiness(t, 42, passes), GraphReadiness::Pending);
        // Switching the process model mid-session must not hit the Legacy graph entry.
        crate::set_process_brdf_energy(crate::BrdfEnergy::Compensated);
        assert_eq!(
            cache.readiness(t, 42, passes),
            GraphReadiness::NotRequested,
            "material-graph pipeline cache must not reuse a Legacy set under Compensated"
        );
        // An open frame keeps its latched model even when the process model changes mid-frame.
        crate::set_process_brdf_energy(crate::BrdfEnergy::Legacy);
        let frame = crate::brdf_energy::begin_brdf_frame();
        assert!(frame.is_open());
        crate::set_process_brdf_energy(crate::BrdfEnergy::Compensated);
        assert_eq!(cache.readiness(t, 42, passes), GraphReadiness::Pending);
        drop(frame);
        assert_eq!(cache.readiness(t, 42, passes), GraphReadiness::NotRequested);
        cache.pending.clear();
    }
}
