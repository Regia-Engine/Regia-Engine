// SPDX-License-Identifier: MPL-2.0
//! Detail maps on the mesh's second UV set ([`crate::DetailUv::MeshUv1`], ADR-16444): the
//! `DETAIL_UV1` variant of the forward shader. A draw whose material asks for it, whose mesh has a
//! second UV for every vertex and that takes no other dedicated forward variant draws from the CPU
//! color loop with this pipeline and the mesh's second UV stream ([`crate::FrameMesh::uv1`]) in
//! vertex slot 1. The variant binds nothing in group 3, so it shares the forward pipeline layout.
//! Every other draw keeps its pipelines, so frames without such a material are unchanged.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use naga_oil::compose::ShaderDefValue;

use super::{Draw, LabVertex, PipelineKey, shader_module};
use crate::device::TrackedDevice;
use crate::pipeline_warm::DeferredPipeline;

/// The variant sets (kept in [`super::Pipes`], so a renderer that adopts warmed pipelines adopts
/// these too).
#[derive(Default)]
pub(super) struct DetailUv1Pipes {
    /// `(encode, sun_rt, per-frame blocks)` → the module, composed by the first variant built.
    modules: HashMap<(bool, bool, crate::ForwardExtras), Arc<OnceLock<wgpu::ShaderModule>>>,
    sets: HashMap<PipelineKey, DeferredPipeline<wgpu::RenderPipeline>>,
}

impl DetailUv1Pipes {
    /// The opaque and alpha-tested color pipeline for `key`. Creating it registers a background
    /// build (no compile here while warm workers run; without workers it builds now, like every
    /// deferred variant).
    pub(super) fn set(
        &mut self,
        d: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        key: PipelineKey,
    ) -> DeferredPipeline<wgpu::RenderPipeline> {
        // The full forward module under either studio key (ADR-2308) with the frame's per-frame
        // blocks as this family fits them (ADR-10861).
        let key = key.for_family(crate::ForwardFamily::DetailUv1);
        if let Some(set) = self.sets.get(&key) {
            return set.clone();
        }
        let module = self
            .modules
            .entry((key.encode, key.sun_rt, key.extras))
            .or_default()
            .clone();
        let (device, layout) = (wgpu::Device::clone(d), layout.clone());
        let set = DeferredPipeline::new("lab detail uv1", move || {
            let module = module.get_or_init(|| compile(&device, key.encode, key.sun_rt, key.extras));
            color_pipeline(&device, &layout, module, key)
        });
        self.sets.insert(key, set.clone());
        set
    }

    /// Game-frame warms: the other forward module (ADR-2035) of every set, built where the set's
    /// own variant is. Returns how many sets it asked for.
    pub(super) fn warm_sun_twins(&mut self, d: &wgpu::Device, layout: &wgpu::PipelineLayout) -> usize {
        let twins: Vec<(PipelineKey, DeferredPipeline<wgpu::RenderPipeline>)> = self
            .sets
            .iter()
            .map(|(key, set)| {
                (
                    PipelineKey {
                        sun_rt: !key.sun_rt,
                        ..*key
                    },
                    set.clone(),
                )
            })
            .collect();
        let asked = twins.len();
        for (key, built) in twins {
            let twin = self.set(d, layout, key);
            if built.is_built() {
                twin.get();
            }
        }
        asked
    }
}

/// The `DETAIL_UV1` forward module (alpha test compiled in, like the CPU-path forward module) with
/// the per-frame blocks `extras` (ADR-10861).
fn compile(d: &wgpu::Device, encode: bool, sun_rt: bool, extras: crate::ForwardExtras) -> wgpu::ShaderModule {
    let mut defs = HashMap::new();
    defs.insert("ALPHA_TEST".to_string(), ShaderDefValue::Bool(true));
    defs.insert("DETAIL_UV1".to_string(), ShaderDefValue::Bool(true));
    if !encode {
        defs.insert("skip_srgb_encode".to_string(), ShaderDefValue::Bool(true));
    }
    super::add_sun_rt_def(&mut defs, sun_rt);
    crate::forward_variants::add_extras_defs(&mut defs, extras);
    // The engine's own shader with a fixed define set: `shader_check` validates this combination,
    // so a failure here is a build defect, as for the other forward variants.
    shader_module(
        d,
        "lab_forward_detail_uv1",
        include_str!("../../shaders/lab_forward.wgsl"),
        "lab_forward.wgsl",
        defs,
    )
    .expect("DETAIL_UV1 forward variant")
}

/// The color pipeline: the standard opaque color state with the second UV stream
/// ([`crate::surface_graph::UV1_LAYOUT`], location 7) in vertex slot 1.
fn color_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    key: PipelineKey,
) -> wgpu::RenderPipeline {
    let device = &TrackedDevice::observe(device);
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("lab detail uv1"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_main"),
            buffers: &[Some(LabVertex::layout()), Some(crate::surface_graph::UV1_LAYOUT)],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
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
        cache: crate::pipeline_cache::cache_for(device).as_deref(),
    })
}

/// The frame's `DETAIL_UV1` pipelines (culled, cull-none), resolved like the other deferred
/// variants: built here where this thread may wait; mid-play a draw whose variant is not built yet
/// keeps the standard surface this frame, its detail maps on UV0 (its `detail_uv1` is cleared).
pub(super) fn resolve_detail_uv1_sets(
    pipes: &mut DetailUv1Pipes,
    layout: &wgpu::PipelineLayout,
    d: &TrackedDevice,
    (key, key_ds): (PipelineKey, PipelineKey),
    draws: &mut [Draw],
) -> [Option<DeferredPipeline<wgpu::RenderPipeline>>; 2] {
    let mut sets: [Option<DeferredPipeline<wgpu::RenderPipeline>>; 2] = [None, None];
    if !draws.iter().any(|draw| draw.detail_uv1) {
        return sets;
    }
    sets[0] = Some(pipes.set(d, layout, key));
    if draws.iter().any(|draw| draw.detail_uv1 && draw.cull_off) {
        sets[1] = Some(pipes.set(d, layout, key_ds));
    }
    if crate::pipeline_warm::may_block() {
        let jobs: Vec<_> = sets
            .iter()
            .flatten()
            .filter(|set| !set.is_built())
            .cloned()
            .map(|set| {
                move || {
                    set.get();
                }
            })
            .collect();
        crate::pipeline_warm::join_all(jobs);
    }
    for draw in draws.iter_mut().filter(|draw| draw.detail_uv1) {
        if sets[usize::from(draw.cull_off)]
            .as_ref()
            .is_none_or(|set| set.try_get().is_none())
        {
            draw.detail_uv1 = false;
        }
    }
    sets
}

/// Warns once per process that a [`crate::DetailUv::MeshUv1`] material was drawn on a mesh without
/// a second UV set for every vertex: its detail maps read UV0.
pub(super) fn warn_missing_uv1(object_key: u64, vertices: usize, uv1: usize) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            target: "regia_render",
            object_key,
            vertices,
            uv1,
            "a DetailUv::MeshUv1 material is drawn on a mesh without a second UV set for every \
             vertex (FrameMesh::uv1): its detail maps read UV0 (warned once)"
        );
    }
}
