// SPDX-License-Identifier: MPL-2.0
//! Browser game rendering contract (spec 141 § 3, plan row W03, ADR-11410).
//!
//! The browser renderer is a capability-selected subset of the engine renderer, not a copy of
//! the product viewer. This module holds the parts of that selection that are pure logic, so
//! they are compiled and tested on every target (native and `wasm32-unknown-unknown`) before
//! any browser runs them:
//!
//! - [`plan`]: the backend attempt order (WebGPU, then a fresh canvas with WebGL2), the browser
//!   tier (Low / Standard / High) and, per render pass, whether it runs, and if not which CPU
//!   or baked substitute replaces it. Passes are chosen **before** any resource is allocated.
//! - [`shader_gate`]: validation of a WGSL module and of a draw's bindings against WebGL2's
//!   downlevel limits (no storage buffers, storage textures, compute, indirect draws, cube
//!   arrays; uniform blocks within the 16 KiB binding limit), including translation of every
//!   entry point to GLSL ES 3.00 with the same Naga backend wgpu's WebGL2 path uses.
//! - [`material`]: the renderer-facing web cook contract. A material's essential semantics
//!   are either preserved by a bounded web variant or the cook fails with the asset id and the
//!   reason; nothing silently falls back to a default material.
//! - [`cpu_fallback`]: the CPU culling, draw lists, sorted transparency and capped CPU particles
//!   that replace the GPU-driven passes on the Low tier.
//! - [`pipelines`]: the Low tier's eleven pipelines and five bind group layouts, gated against the
//!   probed device before anything is created.
//! - [`uniforms`]: the host byte layouts of the Low tier's uniform blocks, checked against the
//!   shaders by the shader-contract ratchet.
//! - [`frame`]: the Low frame recorder: the shadow atlas, the culled and sorted forward pass and
//!   the post pass into the caller's target, with the per-frame counters the agent reports.
//! - [`recovery`]: transactional recovery from WebGPU device loss / WebGL context loss. A loss
//!   with a frame pending requests a new frame once recovery commits; a refused scene
//!   replacement leaves the prior scene and its resources in place.
//!
//! The Low tier's shaders are `shaders/web_low_forward.wgsl` and `shaders/web_low_post.wgsl`;
//! [`LOW_SHADERS`] lists them with their entry points so tests and the web cook validate the
//! exact set the Low tier draws with.

pub mod cpu_fallback;
pub mod frame;
pub mod material;
pub mod pipelines;
pub mod plan;
pub mod recovery;
pub mod shader_gate;
pub mod skin_palette;
pub mod uniforms;

pub use cpu_fallback::{
    LowDrawClass, LowDrawItem, LowDrawList, LowParticleDeath, LowParticleDeathReason, LowParticleForces,
    LowParticleInstance, LowParticlePool, LowParticleSpawn, LowParticleStats, build_low_draw_list,
};
pub use frame::{
    LowDraw, LowFrame, LowFrameConfig, LowFrameError, LowFrameStats, LowMaterial, LowMaterialMaps, LowMesh,
    LowPost, LowSkin, LowSkinPalette, LowView,
};
pub use material::{
    MaterialSemantic, SemanticNeed, SemanticTreatment, WebCookRefusal, WebMaterialNeeds, WebMaterialVariant,
    cook_web_material,
};
pub use pipelines::{
    LOW_INSTANCE_STRIDE, LOW_LAYOUT_FRAME, LOW_LAYOUT_MATERIAL, LOW_LAYOUT_POST, LOW_LAYOUT_SHADOW_PASS,
    LOW_LAYOUT_SKIN, LOW_SKIN_STRIDE, LOW_VERTEX_STRIDE, LowPipelineError, LowPipelineKind, LowPipelines,
    gate_low_pipelines, low_bind_group_entries,
};
pub use plan::{
    PassFallback, PassRequirement, WebBackend, WebCapabilities, WebDisabledPass, WebDisabledPassStatus,
    WebPass, WebRenderPlan, WebRenderRefusal, WebRenderRequest, WebRenderStatus, WebTier, backend_attempts,
    low_entry_exists, resolve_web_plan, select_web_plan,
};
pub use recovery::{
    DeviceLossFlag, LossKind, RecoveryError, RecoveryOutcome, ResourceRebuild, WebGpuRecovery,
    WebSurfaceState, install_loss_flag,
};
pub use shader_gate::{
    ViolationKind, WebDrawDesc, WebShaderViolation, check_webgl2_draw, check_webgl2_module,
    check_webgl2_wgsl, glsl_es_300,
};
pub use skin_palette::{PaletteSplitError, PaletteSubmesh, cpu_skin_positions, split_skin_palettes};
pub use uniforms::{
    LowFrameUniform, LowLight, LowMaterialUniform, LowPostUniform, LowShadowPassUniform, LowSkinUniform,
};

/// One Low-tier shader file: its name, its WGSL text and the entry points the Low tier draws.
#[derive(Clone, Copy, Debug)]
pub struct LowShader {
    /// File name under `crates/regia_render/shaders/`.
    pub file: &'static str,
    /// The WGSL source.
    pub source: &'static str,
    /// Entry points with their stages, in the order the tier uses them.
    pub entries: &'static [(&'static str, naga::ShaderStage)],
}

/// The forward shader of the browser Low tier (WebGL2).
pub const WEB_LOW_FORWARD_WGSL: &str = include_str!("../../shaders/web_low_forward.wgsl");
/// The post shader of the browser Low tier (WebGL2): fullscreen FXAA-style edge filter.
pub const WEB_LOW_POST_WGSL: &str = include_str!("../../shaders/web_low_post.wgsl");

/// Every shader the browser Low tier draws with, entry point by entry point.
pub const LOW_SHADERS: &[LowShader] = &[
    LowShader {
        file: "web_low_forward.wgsl",
        source: WEB_LOW_FORWARD_WGSL,
        entries: &[
            ("vs_static", naga::ShaderStage::Vertex),
            ("vs_skinned", naga::ShaderStage::Vertex),
            ("fs_opaque", naga::ShaderStage::Fragment),
            ("fs_masked", naga::ShaderStage::Fragment),
            ("fs_transparent", naga::ShaderStage::Fragment),
            ("fs_water", naga::ShaderStage::Fragment),
            ("vs_shadow", naga::ShaderStage::Vertex),
            ("fs_shadow", naga::ShaderStage::Fragment),
            ("vs_shadow_masked", naga::ShaderStage::Vertex),
            ("fs_shadow_masked", naga::ShaderStage::Fragment),
            ("vs_shadow_skinned", naga::ShaderStage::Vertex),
            ("vs_shadow_skinned_masked", naga::ShaderStage::Vertex),
        ],
    },
    LowShader {
        file: "web_low_post.wgsl",
        source: WEB_LOW_POST_WGSL,
        entries: &[
            ("vs_fullscreen", naga::ShaderStage::Vertex),
            ("fs_edge_aa", naga::ShaderStage::Fragment),
            ("fs_copy", naga::ShaderStage::Fragment),
        ],
    },
];

/// Joints a Low-tier skinned draw can address: the uniform palette is `MAX_LOW_JOINTS` 3×4
/// matrices (48 bytes each, 3 KiB), inside WebGL2's 16 KiB uniform binding with room to spare.
/// A mesh skinned to more joints is split at cook time or skinned on the CPU.
pub const MAX_LOW_JOINTS: u32 = 64;

/// Punctual lights a Low-tier forward draw evaluates (a fixed uniform array).
pub const MAX_LOW_LIGHTS: u32 = 16;

/// Directional shadow cascades the Low tier renders, packed side by side in one 2D depth atlas.
pub const LOW_SHADOW_CASCADES: u32 = 2;
