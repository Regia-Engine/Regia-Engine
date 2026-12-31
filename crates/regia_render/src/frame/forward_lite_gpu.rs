// SPDX-License-Identifier: MPL-2.0
//! Pipelines of the lite forward path (ADR-1874, `crate::forward_lite`): the lab vertex stage with
//! `forward_mobile.wgsl`'s fragment stage on the frame's forward layout, built the first time a
//! frame of that key and tier draws. Up to 2 pipelines (opaque, alpha-tested) per key and tier,
//! and 2 more on wet frames (the surface-weather variant, spec 99, ADR-2032), and 2 more on a frame
//! that draws a shadow debug view (`LITE_SHADOW_VIEWS`, ADR-12168). The extra directional light
//! shadow lookup (`LITE_EXTRA_DIR_SHADOW`, ADR-12692) is a variant no shipped tier asks for.

use std::sync::Arc;

use naga_oil::compose::ShaderDefValue;

use super::{HashMap, PipelineKey, Pipes, RenderError, shader_module};
use crate::TrackedDevice;
use crate::forward_lite::{
    FORWARD_LITE_SHADER_FILE, ForwardLite, LITE_EXTRA_DIR_SHADOW_DEF, LITE_SHADOW_VIEWS_DEF, lite_defs,
};
use crate::lab_frame::LabVertex;

/// Which optional parts a lite composition carries.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(super) struct LiteVariant {
    /// The surface-weather variant (a wet, snowy or extinguishing frame).
    pub(super) weather: bool,
    /// The shadow debug views (a frame that draws one, `crate::forward_lite::lite_shadow_views`).
    pub(super) shadow_views: bool,
    /// The extra directional light shadow lookup (`crate::forward_lite::lite_extra_dir_shadows`).
    pub(super) extra_dir_shadow: bool,
}

/// One key's lite color pipelines.
pub(super) struct LiteColor {
    /// Opaque draws: no `discard`, so a tile GPU keeps its hidden-surface removal.
    pub(super) opaque: wgpu::RenderPipeline,
    /// Masked and LOD cross-fading draws.
    pub(super) tested: wgpu::RenderPipeline,
}

/// The renderer's lite modules and pipelines (rebuilt with `Pipes` after a shader edit).
#[derive(Default)]
pub(super) struct LiteCache {
    /// `(tier, alpha_test, encode, variant, BRDF model tag)`.
    modules: HashMap<(ForwardLite, bool, bool, LiteVariant, u8), wgpu::ShaderModule>,
    /// `(key, tier, variant)`.
    colors: HashMap<(PipelineKey, ForwardLite, LiteVariant), Arc<LiteColor>>,
}

impl LiteCache {
    /// Moves the lite color pipelines `warmed` has and this cache lacks (keyed adoption,
    /// `FrameRenderer::adopt_warm_pipelines`). Returns whether any moved.
    pub(super) fn adopt_colors(&mut self, warmed: &mut LiteCache) -> bool {
        let before = self.colors.len();
        for (key, color) in warmed.colors.drain() {
            self.colors.entry(key).or_insert(color);
        }
        self.colors.len() > before
    }
}

fn lite_module(
    cache: &mut LiteCache,
    d: &TrackedDevice,
    tier: ForwardLite,
    alpha_test: bool,
    encode: bool,
    variant: LiteVariant,
    brdf: crate::BrdfEnergy,
) -> Result<wgpu::ShaderModule, RenderError> {
    let cache_key = (
        tier,
        alpha_test,
        encode,
        variant,
        crate::brdf_energy::module_cache_tag(brdf),
    );
    if let Some(module) = cache.modules.get(&cache_key) {
        return Ok(module.clone());
    }
    let mut defs = lite_defs(tier, alpha_test, encode, variant.weather);
    if variant.shadow_views {
        defs.insert(LITE_SHADOW_VIEWS_DEF.to_string(), ShaderDefValue::Bool(true));
    }
    // The lookup reads the atlas, which only Mobile High binds.
    if variant.extra_dir_shadow && tier == ForwardLite::High {
        defs.insert(LITE_EXTRA_DIR_SHADOW_DEF.to_string(), ShaderDefValue::Bool(true));
    }
    let module = crate::brdf_energy::compose_with_model(brdf, || {
        shader_module(
            d,
            "lite forward",
            include_str!("../../shaders/forward_mobile.wgsl"),
            FORWARD_LITE_SHADER_FILE,
            defs,
        )
    })?;
    cache.modules.insert(cache_key, module.clone());
    Ok(module)
}

fn lite_pipeline(
    pipes: &Pipes,
    d: &TrackedDevice,
    fragment: &wgpu::ShaderModule,
    label: &'static str,
    key: PipelineKey,
) -> wgpu::RenderPipeline {
    d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&pipes.forward_layout),
        vertex: wgpu::VertexState {
            module: &pipes.forward_mod,
            entry_point: Some("vs_main"),
            buffers: &[Some(LabVertex::layout())],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: fragment,
            entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState {
                format: key.format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: if key.double_sided {
                None
            } else {
                Some(wgpu::Face::Back)
            },
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::LessEqual),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: key.samples,
            mask: u64::MAX,
            alpha_to_coverage_enabled: false,
        },
        multiview_mask: None,
        cache: crate::pipeline_cache::cache_for(d).as_deref(),
    })
}

/// The lite pipelines of `key` at `tier` and `variant`, built when missing.
fn lite_color(
    pipes: &mut Pipes,
    d: &TrackedDevice,
    key: PipelineKey,
    tier: ForwardLite,
    variant: LiteVariant,
) -> Result<Arc<LiteColor>, RenderError> {
    // This family keeps the full forward module under either studio key (ADR-2308).
    let key = key.full_studio();
    if let Some(color) = pipes.lite.colors.get(&(key, tier, variant)) {
        return Ok(color.clone());
    }
    let opaque = lite_module(&mut pipes.lite, d, tier, false, key.encode, variant, key.brdf)?;
    let tested = lite_module(&mut pipes.lite, d, tier, true, key.encode, variant, key.brdf)?;
    let color = Arc::new(LiteColor {
        opaque: lite_pipeline(pipes, d, &opaque, "lite forward", key),
        tested: lite_pipeline(pipes, d, &tested, "lite forward tested", key),
    });
    pipes.lite.colors.insert((key, tier, variant), color.clone());
    Ok(color)
}

/// The frame's lite color pipelines, `[key, key_ds]`, or `None` at [`ForwardLite::Off`].
/// `variant` picks the optional parts ([`LiteVariant`]).
pub(super) fn frame_lite_colors(
    pipes: &mut Pipes,
    d: &TrackedDevice,
    (key, key_ds): (PipelineKey, PipelineKey),
    tier: ForwardLite,
    variant: LiteVariant,
) -> Result<Option<[Arc<LiteColor>; 2]>, RenderError> {
    if tier == ForwardLite::Off {
        return Ok(None);
    }
    Ok(Some([
        lite_color(pipes, d, key, tier, variant)?,
        lite_color(pipes, d, key_ds, tier, variant)?,
    ]))
}
