// SPDX-License-Identifier: MPL-2.0
//! GPU side of weighted blended order-independent transparency ([`crate::oit`], ADR-2065): the `OIT`
//! variant of the forward shader, its accumulation pass, the composite and the reactive mask.
//!
//! A frame of a profile that asks moves the translucent draws that can take the pass out of the
//! sorted blended list. Hair cards stay in the sorted blend. The draws that move
//! accumulate in their own pass in the middle of the forward pass (after the opaque draws and the
//! sky, before the refraction copy), and the composite lays them over the image there. Glass and
//! the rest of the blended run then draw over the result, and refraction sees it. Every other draw
//! keeps its pipelines, and a frame with no such draw records nothing here and takes nothing from
//! the transient pool.

use crate::parallel_finish::pass_cuts::SegmentedEncoder as _;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use naga_oil::compose::ShaderDefValue;

use super::lifecycle::missing_draw_entry;
use super::shadow_passes::GraphSets;
use super::{
    ALPHA_BLEND, ALPHA_PREMULTIPLIED, Draw, FrameRenderer, GlassPipelineTarget, LabMaterial, LabVertex,
    PipelineKey, RenderError, shader_module,
};
use crate::RenderDevice;
use crate::oit::{ACCUM_FORMAT, OitStats, REACTIVE_FORMAT, REVEALAGE_FORMAT};
use crate::oit_moments::{MOMENTS_FORMAT, OPTICAL_DEPTH_FORMAT, SHADE_FORMAT};
use crate::pipeline_warm::DeferredPipeline;

/// The accumulation pipeline's key: the cull mode, the forward module, its per-frame blocks
/// (ADR-10861) and the latched BRDF model tag.
type ColorKey = (bool, bool, crate::ForwardExtras, u8);

/// The layout and pipelines (kept in [`super::Pipes`], so a renderer that adopts warmed pipelines
/// adopts these too).
#[derive(Default)]
pub(super) struct OitPipes {
    /// `(sun_rt, per-frame blocks, BRDF model tag)` → the module, composed by the first variant built.
    modules: HashMap<(bool, crate::ForwardExtras, u8), Arc<OnceLock<wgpu::ShaderModule>>>,
    sets: HashMap<ColorKey, DeferredPipeline<wgpu::RenderPipeline>>,
    composite_bgl: Option<wgpu::BindGroupLayout>,
    composite_layout: Option<wgpu::PipelineLayout>,
    composite_module: Option<Arc<OnceLock<wgpu::ShaderModule>>>,
    composite: HashMap<wgpu::TextureFormat, DeferredPipeline<wgpu::RenderPipeline>>,
    /// Moments mode (ADR-10993): `(sun_rt, BRDF model tag)` → the `OIT_MOMENTS` forward module.
    moments_modules: HashMap<(bool, u8), Arc<OnceLock<wgpu::ShaderModule>>>,
    /// The moments and the shading pipelines per (cull mode, `sun_rt`, BRDF model tag). The
    /// moments module does not compose the OIT family's per-frame set (`forward_variants::settle_defs`
    /// picks its blocks; no Adreno size is measured for it).
    moments_sets: HashMap<(bool, bool, u8), [DeferredPipeline<wgpu::RenderPipeline>; 2]>,
    /// Group 3 of the shading pass and group 1 of the composite: the moments and the optical depth.
    moments_read_bgl: Option<wgpu::BindGroupLayout>,
    /// Group 2 of the composite: the weighted light, the share taken and the additive light.
    moments_shade_bgl: Option<wgpu::BindGroupLayout>,
    moments_shade_layout: Option<wgpu::PipelineLayout>,
    moments_composite_layout: Option<wgpu::PipelineLayout>,
    moments_composite_module: Option<Arc<OnceLock<wgpu::ShaderModule>>>,
    /// The composite's two draws (through, resolve) per image format.
    moments_composite: HashMap<wgpu::TextureFormat, [DeferredPipeline<wgpu::RenderPipeline>; 2]>,
}

/// The first binding of the moments group: the forward variant's group 3 bindings below it are
/// the refraction copy's.
const MOMENTS_BINDING: u32 = 20;

/// A fragment-stage layout of `count` unfilterable float textures from binding `first` on.
fn textures_bgl(d: &wgpu::Device, label: &str, first: u32, count: u32) -> wgpu::BindGroupLayout {
    let entries: Vec<_> = (first..first + count)
        .map(|binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        })
        .collect();
    d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &entries,
    })
}

impl OitPipes {
    /// The accumulation pipeline for `key`. Creating it registers a background build. The targets
    /// are the pass's own, so the image's format does not matter.
    fn set(
        &mut self,
        d: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        key: PipelineKey,
    ) -> DeferredPipeline<wgpu::RenderPipeline> {
        // The frame's per-frame blocks as the OIT family fits them (ADR-10861).
        let extras = crate::family_extras(key.extras, crate::ForwardFamily::Oit).0;
        let tag = crate::brdf_energy::module_cache_tag(key.brdf);
        let color_key = (key.double_sided, key.sun_rt, extras, tag);
        if let Some(set) = self.sets.get(&color_key) {
            return set.clone();
        }
        let module = self.modules.entry((key.sun_rt, extras, tag)).or_default().clone();
        let (device, layout) = (wgpu::Device::clone(d), layout.clone());
        let set = DeferredPipeline::new("lab oit", move || {
            let module = module.get_or_init(|| compile(&device, key.sun_rt, extras, key.brdf));
            color_pipeline(&device, &layout, module, key.double_sided)
        });
        self.sets.insert(color_key, set.clone());
        set
    }

    fn composite_bgl(&mut self, d: &wgpu::Device) -> wgpu::BindGroupLayout {
        self.composite_bgl
            .get_or_insert_with(|| {
                let texture = |binding: u32| wgpu::BindGroupLayoutEntry {
                    binding,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                };
                d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("oit composite bgl"),
                    entries: &[texture(0), texture(1)],
                })
            })
            .clone()
    }

    /// The composite for an image of `format`.
    fn composite(
        &mut self,
        d: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> DeferredPipeline<wgpu::RenderPipeline> {
        if let Some(pipeline) = self.composite.get(&format) {
            return pipeline.clone();
        }
        let bgl = self.composite_bgl(d);
        let layout = self
            .composite_layout
            .get_or_insert_with(|| {
                d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("oit composite layout"),
                    bind_group_layouts: &[Some(&bgl)],
                    immediate_size: 0,
                })
            })
            .clone();
        let module = self.composite_module.get_or_insert_with(Default::default).clone();
        let device = wgpu::Device::clone(d);
        let pipeline = DeferredPipeline::new("oit composite", move || {
            let module = module.get_or_init(|| {
                // The engine's own shader with no defines: `shader_check` validates it.
                shader_module(
                    &device,
                    "oit_composite",
                    include_str!("../../shaders/oit_composite.wgsl"),
                    "oit_composite.wgsl",
                    HashMap::new(),
                )
                .expect("oit composite shader")
            });
            composite_pipeline(&device, &layout, module, format)
        });
        self.composite.insert(format, pipeline.clone());
        pipeline
    }
}

impl OitPipes {
    fn moments_read_bgl(&mut self, d: &wgpu::Device) -> wgpu::BindGroupLayout {
        self.moments_read_bgl
            .get_or_insert_with(|| textures_bgl(d, "oit moments read bgl", MOMENTS_BINDING, 2))
            .clone()
    }

    fn moments_shade_bgl(&mut self, d: &wgpu::Device) -> wgpu::BindGroupLayout {
        self.moments_shade_bgl
            .get_or_insert_with(|| textures_bgl(d, "oit moments shade bgl", 0, 3))
            .clone()
    }

    /// The moments pass's and the shading pass's pipelines for `key` (ADR-10993). The moments pass
    /// takes the forward layout; the shading pass adds the moments at group 3 (`groups` are the
    /// forward layout's view, object and material groups).
    fn moments_set(
        &mut self,
        d: &wgpu::Device,
        forward_layout: &wgpu::PipelineLayout,
        groups: [&wgpu::BindGroupLayout; 3],
        key: PipelineKey,
    ) -> [DeferredPipeline<wgpu::RenderPipeline>; 2] {
        let tag = crate::brdf_energy::module_cache_tag(key.brdf);
        let color_key = (key.double_sided, key.sun_rt, tag);
        if let Some(set) = self.moments_sets.get(&color_key) {
            return set.clone();
        }
        let read = self.moments_read_bgl(d);
        let shade_layout = self
            .moments_shade_layout
            .get_or_insert_with(|| {
                // The material texture table (group 4) on the table path (ADR-863).
                let table = crate::texture_table::table_layout(d);
                d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("lab oit moments shade layout"),
                    bind_group_layouts: &crate::texture_table::with_table(
                        &[Some(groups[0]), Some(groups[1]), Some(groups[2]), Some(&read)],
                        table.as_ref(),
                    ),
                    immediate_size: 0,
                })
            })
            .clone();
        let module = self.moments_modules.entry((key.sun_rt, tag)).or_default().clone();
        let accumulate = {
            let (device, layout, module) = (wgpu::Device::clone(d), forward_layout.clone(), module.clone());
            DeferredPipeline::new("lab oit moments", move || {
                let module = module.get_or_init(|| compile_moments(&device, key.sun_rt, key.brdf));
                forward_oit_pipeline(
                    &device,
                    &layout,
                    module,
                    ("fs_oit_moments", &moments_targets()),
                    key.double_sided,
                )
            })
        };
        let shade = {
            let device = wgpu::Device::clone(d);
            DeferredPipeline::new("lab oit moments shade", move || {
                let module = module.get_or_init(|| compile_moments(&device, key.sun_rt, key.brdf));
                forward_oit_pipeline(
                    &device,
                    &shade_layout,
                    module,
                    ("fs_oit_moments_shade", &shade_targets()),
                    key.double_sided,
                )
            })
        };
        let set = [accumulate, shade];
        self.moments_sets.insert(color_key, set.clone());
        set
    }

    /// The moments composite's two draws for an image of `format`: the image through the total
    /// transmittance, then the normalized and additive light with the reactive mask.
    fn moments_composite(
        &mut self,
        d: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> [DeferredPipeline<wgpu::RenderPipeline>; 2] {
        if let Some(pipelines) = self.moments_composite.get(&format) {
            return pipelines.clone();
        }
        let read = self.moments_read_bgl(d);
        let shade = self.moments_shade_bgl(d);
        let layout = self
            .moments_composite_layout
            .get_or_insert_with(|| {
                d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("oit moments composite layout"),
                    bind_group_layouts: &[None, Some(&read), Some(&shade)],
                    immediate_size: 0,
                })
            })
            .clone();
        let module = self
            .moments_composite_module
            .get_or_insert_with(Default::default)
            .clone();
        let make = |label: &'static str, entry: &'static str, through: bool| {
            let (device, layout, module) = (wgpu::Device::clone(d), layout.clone(), module.clone());
            DeferredPipeline::new(label, move || {
                let module = module.get_or_init(|| {
                    // The engine's own shader with no defines: `shader_check` validates it.
                    shader_module(
                        &device,
                        "oit_moments",
                        include_str!("../../shaders/oit_moments.wgsl"),
                        "oit_moments.wgsl",
                        HashMap::new(),
                    )
                    .expect("oit moments shader")
                });
                moments_composite_pipeline(&device, &layout, module, (entry, through), format)
            })
        };
        let pipelines = [
            make("oit moments through", "fs_frame_through", true),
            make("oit moments resolve", "fs_frame_resolve", false),
        ];
        self.moments_composite.insert(format, pipelines.clone());
        pipelines
    }
}

/// The moments pass's targets: `b1..b4`, and the per-channel optical depth with `b0`, summed.
fn moments_targets() -> [Option<wgpu::ColorTargetState>; 2] {
    [MOMENTS_FORMAT, OPTICAL_DEPTH_FORMAT].map(|format| {
        Some(wgpu::ColorTargetState {
            format,
            blend: Some(ADD),
            write_mask: wgpu::ColorWrites::ALL,
        })
    })
}

/// The shading pass's targets: the weighted light, the share taken, the additive light, summed.
fn shade_targets() -> [Option<wgpu::ColorTargetState>; 3] {
    [SHADE_FORMAT; 3].map(|format| {
        Some(wgpu::ColorTargetState {
            format,
            blend: Some(ADD),
            write_mask: wgpu::ColorWrites::ALL,
        })
    })
}

const ADD: wgpu::BlendState = wgpu::BlendState {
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

/// The `OIT_MOMENTS` forward module (alpha test compiled in, like the weighted variant).
fn compile_moments(d: &wgpu::Device, sun_rt: bool, brdf: crate::BrdfEnergy) -> wgpu::ShaderModule {
    crate::brdf_energy::compose_with_model(brdf, || {
        let mut defs = HashMap::new();
        defs.insert("ALPHA_TEST".to_string(), ShaderDefValue::Bool(true));
        defs.insert("OIT_MOMENTS".to_string(), ShaderDefValue::Bool(true));
        defs.insert("skip_srgb_encode".to_string(), ShaderDefValue::Bool(true));
        super::add_sun_rt_def(&mut defs, sun_rt);
        // A fixed define set that `shader_check` validates: a failure here is a build defect.
        shader_module(
            d,
            "lab_forward_oit_moments",
            include_str!("../../shaders/lab_forward.wgsl"),
            "lab_forward.wgsl",
            defs,
        )
        .expect("OIT moments forward variant")
    })
}

fn moments_composite_pipeline(
    d: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    (entry, through): (&str, bool),
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let d = crate::device::TrackedDevice::observe(d);
    let keep_alpha = wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::Zero,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Add,
    };
    let color = if through {
        wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Zero,
            dst_factor: wgpu::BlendFactor::Src,
            operation: wgpu::BlendOperation::Add,
        }
    } else {
        ADD.color
    };
    d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(entry),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_full"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(entry),
            targets: &[
                // The image's alpha holds the reflection code, as in every blended draw.
                Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState {
                        color,
                        alpha: keep_alpha,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                }),
                Some(wgpu::ColorTargetState {
                    format: REACTIVE_FORMAT,
                    blend: None,
                    write_mask: if through {
                        wgpu::ColorWrites::empty()
                    } else {
                        wgpu::ColorWrites::ALL
                    },
                }),
            ],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: crate::pipeline_cache::cache_for(&d).as_deref(),
    })
}

/// The `OIT` forward module (alpha test compiled in, like the CPU-path forward module). The target
/// is always linear HDR. With the per-frame blocks `extras` (ADR-10861).
fn compile(
    d: &wgpu::Device,
    sun_rt: bool,
    extras: crate::ForwardExtras,
    brdf: crate::BrdfEnergy,
) -> wgpu::ShaderModule {
    crate::brdf_energy::compose_with_model(brdf, || {
        let mut defs = HashMap::new();
        defs.insert("ALPHA_TEST".to_string(), ShaderDefValue::Bool(true));
        defs.insert("OIT".to_string(), ShaderDefValue::Bool(true));
        defs.insert("skip_srgb_encode".to_string(), ShaderDefValue::Bool(true));
        super::add_sun_rt_def(&mut defs, sun_rt);
        crate::forward_variants::add_extras_defs(&mut defs, extras);
        // The engine's own shader with a fixed define set: `shader_check` validates this combination,
        // so a failure here is a build defect, as for the other forward variants.
        shader_module(
            d,
            "lab_forward_oit",
            include_str!("../../shaders/lab_forward.wgsl"),
            "lab_forward.wgsl",
            defs,
        )
        .expect("OIT forward variant")
    })
}

fn color_pipeline(
    d: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    double_sided: bool,
) -> wgpu::RenderPipeline {
    forward_oit_pipeline(
        d,
        layout,
        module,
        ("fs_oit", &crate::oit::accum_targets()),
        double_sided,
    )
}

/// A forward variant drawing into the pass's own targets, depth tested against the opaque depth and
/// never written.
fn forward_oit_pipeline(
    d: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    (entry, targets): (&str, &[Option<wgpu::ColorTargetState>]),
    double_sided: bool,
) -> wgpu::RenderPipeline {
    let d = crate::device::TrackedDevice::observe(d);
    d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(entry),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_main"),
            buffers: &[Some(LabVertex::layout())],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(entry),
            targets,
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: if double_sided {
                None
            } else {
                Some(wgpu::Face::Back)
            },
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::LessEqual),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: crate::pipeline_cache::cache_for(&d).as_deref(),
    })
}

fn composite_pipeline(
    d: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let d = crate::device::TrackedDevice::observe(d);
    d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("oit composite"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fs_main"),
            targets: &[
                Some(wgpu::ColorTargetState {
                    format,
                    // The image's alpha holds the reflection code, as in every blended draw.
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::SrcAlpha,
                            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::Zero,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                }),
                Some(wgpu::ColorTargetState {
                    format: REACTIVE_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                }),
            ],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: crate::pipeline_cache::cache_for(&d).as_deref(),
    })
}

/// Whether a blended draw can go through the accumulation pass. The rest keep the sorted run: a
/// transmissive surface multiplies what is behind it, a mask, a film or weathering binds its own
/// group 3, an x-ray override draws through depth, additive light has no coverage to weigh, and a
/// hair card stays in the sorted blend.
fn takes_oit(draw: &Draw) -> bool {
    matches!(draw.alpha_mode, ALPHA_BLEND | ALPHA_PREMULTIPLIED)
        && !draw.transmissive
        && draw.glass.is_none()
        && !draw.xray
        && !draw.mask
        && !draw.film
        && !draw.weathering
        && !draw.hair
}

/// Whether a blended draw goes through the moments passes (ADR-10993): what the weighted pass
/// takes, and additive materials too (they absorb nothing and are dimmed by what is in front).
/// Material graphs keep the sorted run in this mode: their variant of the passes is phase B.
fn takes_moments(draw: &Draw) -> bool {
    matches!(
        draw.alpha_mode,
        ALPHA_BLEND | ALPHA_PREMULTIPLIED | super::ALPHA_ADDITIVE
    ) && !draw.transmissive
        && draw.glass.is_none()
        && !draw.xray
        && !draw.mask
        && !draw.film
        && !draw.weathering
        && !draw.hair
        && draw.graph.is_none()
}

/// The pipeline a material-graph draw accumulates with, once its set built it. Asking starts the
/// build where it has not started (`DeferredPipeline::try_get`).
fn graph_pipeline<'a>(draw: &Draw, graph_sets: &'a GraphSets) -> Option<&'a wgpu::RenderPipeline> {
    let key = draw.graph?;
    graph_sets.get(&(key, draw.cull_off))?.oit.try_get()?.as_ref()
}

/// Whether a material's draws can go through the accumulation pass, as far as the material says.
/// Sorted hair is excluded and stays in the sorted blend.
fn material_takes_oit(material: &LabMaterial) -> bool {
    matches!(material.alpha_mode, ALPHA_BLEND | ALPHA_PREMULTIPLIED)
        && material.transmission <= 0.0
        && material.surface_graph.is_none()
        && !material.hair.enabled
}

/// The renderer's per-frame state: empty until a frame runs the pass.
#[derive(Default)]
pub(crate) struct OitState {
    /// The last main-view frame that could run the pass held such a draw, visible or not: warms
    /// build for it. Clears on a frame of a profile that does not ask.
    wanted: bool,
    stats: OitStats,
    /// The draws of the pass: its room stays between frames.
    draws: Vec<usize>,
    /// The composite's group per (accumulation, revealage).
    bg_cache: crate::bind_cache::BindCache<(u64, u64), wgpu::BindGroup>,
    /// The moments mode's groups (the moments and optical depth; the shading targets) per target
    /// generations.
    moments_bg_cache: crate::bind_cache::BindCache<[u64; 5], (wgpu::BindGroup, wgpu::BindGroup)>,
    /// The last main-view frame's reactive mask.
    mask: Option<wgpu::TextureView>,
}

impl OitState {
    /// What the last main-view frame did.
    pub(super) fn stats(&self) -> OitStats {
        self.stats
    }

    /// Whether a frame has drawn a translucent material under a profile that asks.
    pub(super) fn wanted(&self) -> bool {
        self.wanted
    }

    /// Takes back the pass's draw list, so its room serves the next frame.
    pub(super) fn finish(&mut self, pass: OitPass) {
        self.draws = pass.draws;
    }
}

/// What the frame's settings say about the pass.
pub(super) struct OitAsk {
    /// The frame's profile asks ([`crate::FrameQuality::order_independent_transparency`]).
    pub(super) requested: bool,
    /// The mode the profile asks for ([`crate::FrameQuality::oit_mode`]).
    pub(super) mode: crate::OitMode,
    /// Why this frame cannot run it, if it cannot.
    pub(super) blocked: Option<&'static str>,
    /// The frame's report: not a texture view's.
    pub(super) main_view: bool,
}

/// Why a frame of these settings cannot run the pass: no image to composite into, or targets it
/// cannot draw (the variant's targets are single-sample, and the accumulation and the revealage
/// blend differently).
pub(super) fn blocked_reason(
    device: &RenderDevice,
    requested: bool,
    linear_hdr: bool,
    samples: u32,
    lite: bool,
) -> Option<&'static str> {
    if !requested {
        None
    } else if !linear_hdr {
        Some("no_hdr_target")
    } else if samples != 1 {
        Some("msaa")
    } else if lite {
        Some("forward_lite")
    } else if !device
        .adapter
        .get_downlevel_capabilities()
        .flags
        .contains(wgpu::DownlevelFlags::INDEPENDENT_BLEND)
    {
        Some("no_independent_blend")
    } else {
        None
    }
}

/// The frame's pipelines and draws for the pass. `Default` is the empty frame the record site
/// leaves behind when it takes this one (`render_into`, ADR-4945).
#[derive(Default)]
pub(super) struct OitFrame {
    sets: [Option<DeferredPipeline<wgpu::RenderPipeline>>; 2],
    composite: Option<DeferredPipeline<wgpu::RenderPipeline>>,
    bgl: Option<wgpu::BindGroupLayout>,
    draws: Vec<usize>,
    /// A draw of the pass exists, visible or not: its targets stay held.
    hold: bool,
    /// Moments mode (ADR-10993): the moments and shading pipelines per cull mode.
    moments_sets: [Option<[DeferredPipeline<wgpu::RenderPipeline>; 2]>; 2],
    /// Moments mode: the composite's two draws, and its read and shading group layouts.
    moments_composite: Option<(
        [DeferredPipeline<wgpu::RenderPipeline>; 2],
        [wgpu::BindGroupLayout; 2],
    )>,
}

impl OitFrame {
    /// The indices into the frame's draws of the draws this pass takes (moved out of `blend_ix`).
    pub(super) fn draw_indices(&self) -> &[usize] {
        &self.draws
    }

    /// Whether the frame's translucent draws go through the pass: a held view's cached frame must
    /// not stand in across this changing (`ScreenCacheKey`).
    pub(super) fn runs(&self) -> bool {
        !self.draws.is_empty()
    }

    /// Whether they go through the moments passes (ADR-10993): part of the same key.
    pub(super) fn moments(&self) -> bool {
        self.runs() && self.moments_composite.is_some()
    }
}

/// Resolves the frame's accumulation pipelines like the thin film's: built here where this thread
/// may wait; mid-play a draw whose variant is not built yet stays in the sorted run this frame, so
/// a first use never stalls a frame. Moves the draws of the pass out of `blend_ix`.
pub(super) fn resolve_oit(
    pipes: &mut OitPipes,
    forward_layout: &wgpu::PipelineLayout,
    state: &mut OitState,
    d: &wgpu::Device,
    (key, key_ds): (PipelineKey, PipelineKey),
    (draws, blend_ix, graph_sets): (&[Draw], &mut Vec<usize>, &GraphSets),
    (ask, groups): (&OitAsk, [&wgpu::BindGroupLayout; 3]),
) -> OitFrame {
    let mut pass_draws = std::mem::take(&mut state.draws);
    pass_draws.clear();
    let mut frame = OitFrame {
        draws: pass_draws,
        ..OitFrame::default()
    };
    let moments = ask.mode == crate::OitMode::Moments && crate::oit_moments::moments_supported(d.features());
    if moments && ask.requested {
        resolve_moments(
            (pipes, forward_layout),
            state,
            d,
            (key, key_ds),
            (draws, blend_ix),
            (ask, groups),
            &mut frame,
        );
        return frame;
    }
    if !ask.requested {
        if ask.main_view {
            state.wanted = false;
            state.mask = None;
            state.stats = OitStats {
                reason: Some("profile_off"),
                passes: state.stats.passes,
                ..mode_stats(ask.mode, d.features())
            };
        }
        return frame;
    }
    let any = draws.iter().any(takes_oit);
    if ask.main_view {
        state.wanted = state.wanted || (ask.blocked.is_none() && any);
    }
    let visible = |ix: &[usize]| ix.iter().filter(|&&i| takes_oit(&draws[i])).count();
    let mut fallback = 0;
    let ordered = blend_ix.iter().any(|&index| draws[index].sort_bias != 0);
    let reason = if ordered {
        fallback = visible(blend_ix.as_slice());
        Some("blend_order")
    } else if !any {
        Some("no_material")
    } else if let Some(blocked) = ask.blocked {
        fallback = visible(blend_ix.as_slice());
        Some(blocked)
    } else {
        let _span = tracing::info_span!("oit_resolve").entered();
        let _crumb = crate::breadcrumbs::frame_pass("oit_resolve");
        let set = pipes.set(d, forward_layout, key);
        let set_ds = draws
            .iter()
            .any(|draw| takes_oit(draw) && draw.cull_off)
            .then(|| pipes.set(d, forward_layout, key_ds));
        let composite = pipes.composite(d, key.format);
        if crate::pipeline_warm::may_block() {
            let jobs: Vec<_> = [Some(&set), set_ds.as_ref(), Some(&composite)]
                .into_iter()
                .flatten()
                .filter(|p| !p.is_built())
                .cloned()
                .map(|p| {
                    move || {
                        p.get();
                    }
                })
                .collect();
            crate::pipeline_warm::join_all(jobs);
        }
        if set.try_get().is_none()
            || set_ds.as_ref().is_some_and(|p| p.try_get().is_none())
            || composite.try_get().is_none()
        {
            fallback = visible(blend_ix.as_slice());
            Some("pipelines_building")
        } else {
            frame.bgl = Some(pipes.composite_bgl(d));
            frame.sets = [Some(set), set_ds];
            frame.composite = Some(composite);
            frame.hold = true;
            // Every translucent graph's variant, culled ones too: one that comes into view must not
            // start its build then.
            for draw in draws.iter().filter(|d| d.graph.is_some() && takes_oit(d)) {
                let _ = graph_pipeline(draw, graph_sets);
            }
            let moved = &mut frame.draws;
            // A graph draws sorted while its variant builds, like any draw mid-play.
            blend_ix.retain(|&index| {
                let draw = &draws[index];
                let takes =
                    takes_oit(draw) && (draw.graph.is_none() || graph_pipeline(draw, graph_sets).is_some());
                if takes {
                    moved.push(index);
                } else if takes_oit(draw) {
                    fallback += 1;
                }
                !takes
            });
            match (frame.draws.is_empty(), fallback) {
                (false, _) => None,
                (true, 0) => Some("no_visible_draw"),
                // Only graphs whose variant is not built yet are in view.
                (true, _) => Some("pipelines_building"),
            }
        }
    };
    if ask.main_view {
        state.mask = None;
        state.stats = OitStats {
            requested: true,
            drawn: frame.draws.len(),
            fallback,
            sorted: if frame.draws.is_empty() {
                0
            } else {
                blend_ix.len() - fallback
            },
            passes: state.stats.passes,
            covered_permille: 0,
            reactive_mask: false,
            reason,
            ..mode_stats(ask.mode, d.features())
        };
    }
    frame
}

/// [`resolve_oit`] for the moments mode: the same rules, the moments pipelines, and additive draws
/// taken too. Material-graph draws keep the sorted run.
fn resolve_moments(
    (pipes, forward_layout): (&mut OitPipes, &wgpu::PipelineLayout),
    state: &mut OitState,
    d: &wgpu::Device,
    (key, key_ds): (PipelineKey, PipelineKey),
    (draws, blend_ix): (&[Draw], &mut Vec<usize>),
    (ask, groups): (&OitAsk, [&wgpu::BindGroupLayout; 3]),
    frame: &mut OitFrame,
) {
    let any = draws.iter().any(takes_moments);
    if ask.main_view {
        state.wanted = state.wanted || (ask.blocked.is_none() && any);
    }
    let visible = |ix: &[usize]| ix.iter().filter(|&&i| takes_moments(&draws[i])).count();
    let mut fallback = 0;
    let reason = if !any {
        Some("no_material")
    } else if let Some(blocked) = ask.blocked {
        fallback = visible(blend_ix.as_slice());
        Some(blocked)
    } else {
        let _span = tracing::info_span!("oit_moments_resolve").entered();
        let _crumb = crate::breadcrumbs::frame_pass("oit_moments_resolve");
        let set = pipes.moments_set(d, forward_layout, groups, key);
        let set_ds = draws
            .iter()
            .any(|draw| takes_moments(draw) && draw.cull_off)
            .then(|| pipes.moments_set(d, forward_layout, groups, key_ds));
        let composite = pipes.moments_composite(d, key.format);
        let all: Vec<&DeferredPipeline<wgpu::RenderPipeline>> = set
            .iter()
            .chain(set_ds.iter().flatten())
            .chain(composite.iter())
            .collect();
        if crate::pipeline_warm::may_block() {
            let jobs: Vec<_> = all
                .iter()
                .filter(|p| !p.is_built())
                .map(|p| {
                    let p = DeferredPipeline::clone(p);
                    move || {
                        p.get();
                    }
                })
                .collect();
            crate::pipeline_warm::join_all(jobs);
        }
        if all.iter().any(|p| p.try_get().is_none()) {
            fallback = visible(blend_ix.as_slice());
            Some("pipelines_building")
        } else {
            frame.moments_composite =
                Some((composite, [pipes.moments_read_bgl(d), pipes.moments_shade_bgl(d)]));
            frame.moments_sets = [Some(set), set_ds];
            frame.hold = true;
            let moved = &mut frame.draws;
            blend_ix.retain(|&index| {
                let takes = takes_moments(&draws[index]);
                if takes {
                    moved.push(index);
                }
                !takes
            });
            frame.draws.is_empty().then_some("no_visible_draw")
        }
    };
    if ask.main_view {
        state.mask = None;
        state.stats = OitStats {
            requested: true,
            drawn: frame.draws.len(),
            fallback,
            sorted: if frame.draws.is_empty() {
                0
            } else {
                blend_ix.len() - fallback
            },
            passes: state.stats.passes,
            covered_permille: 0,
            reactive_mask: false,
            reason,
            ..mode_stats(ask.mode, d.features())
        };
    }
}

/// The mode fields of a frame's report: the mode the frame is set up for (`reason` says whether the
/// pass ran), and why it is not the one asked (ADR-10993).
fn mode_stats(requested: crate::OitMode, features: wgpu::Features) -> OitStats {
    let capable = crate::oit_moments::moments_supported(features);
    let unsupported = requested == crate::OitMode::Moments && !capable;
    OitStats {
        mode_requested: requested,
        mode: if unsupported {
            crate::OitMode::Weighted
        } else {
            requested
        },
        mode_fallback: unsupported.then_some("moments_unsupported"),
        moments_capable: capable,
        skipped_fragments: 0,
        ..OitStats::default()
    }
}

/// The weighted pass's targets, pipelines and group.
struct WeightedPass {
    accum: crate::TransientTexture,
    revealage: crate::TransientTexture,
    set: [Option<wgpu::RenderPipeline>; 2],
    composite: wgpu::RenderPipeline,
    group: wgpu::BindGroup,
}

/// The moments shading pass's three targets live behind one allocation (ADR-11202). Keeping pass 1's
/// two targets inline next to `WeightedPass`'s two keeps both `PassKind` variants within clippy's
/// size-difference bar without adding a weighted-frame allocation.
struct MomentsShadeTargets {
    light: crate::TransientTexture,
    taken: crate::TransientTexture,
    added: crate::TransientTexture,
}

/// The moments mode's targets, pipelines and groups (ADR-10993).
struct MomentsPass {
    moments: crate::TransientTexture,
    optical: crate::TransientTexture,
    shade_targets: Box<MomentsShadeTargets>,
    /// The moments and the shading pipeline per cull mode.
    sets: [Option<[wgpu::RenderPipeline; 2]>; 2],
    /// Through, resolve.
    composite: [wgpu::RenderPipeline; 2],
    /// The moments and optical depth (shading group 3, composite group 1).
    read: wgpu::BindGroup,
    /// The shading targets (composite group 2).
    shade: wgpu::BindGroup,
}

/// Which of the two the frame records.
enum PassKind {
    Weighted(WeightedPass),
    Moments(MomentsPass),
}

/// The pass's targets, pipelines and group, ready to record.
pub(super) struct OitPass {
    kind: PassKind,
    reactive: crate::TransientTexture,
    draws: Vec<usize>,
    /// `[x, y, width, height]` in pixels around the draws, for the composite.
    rect: [u32; 4],
}

impl OitPass {
    /// The mask the upscalers read.
    pub(super) fn reactive(&self) -> &wgpu::TextureView {
        &self.reactive.view
    }
}

/// What `prepare_oit` reads from the frame.
pub(super) struct OitPrepare<'a> {
    pub(super) hdr_view: &'a Option<wgpu::TextureView>,
    pub(super) draws: &'a [Draw],
    pub(super) meshes: &'a crate::key_hash::KeyMap<u64, super::MeshEntry>,
    pub(super) view_proj: regia_core::glam::Mat4,
    pub(super) internal: [u32; 2],
    pub(super) main_view: bool,
}

/// Takes the pass's targets from the pool and builds what `record_oit` binds. `None` when the frame
/// has no visible draw for it (a culled one still holds the targets, so its return into view
/// creates nothing on the frame path) or no such draw at all (nothing is taken).
pub(super) fn prepare_oit(
    state: &mut OitState,
    transients: &mut crate::TransientPool,
    d: &crate::TrackedDevice,
    frame: OitFrame,
    inputs: &OitPrepare<'_>,
) -> Option<OitPass> {
    let OitFrame {
        sets,
        composite,
        bgl,
        draws,
        hold,
        moments_sets,
        moments_composite,
    } = frame;
    let size = inputs
        .hdr_view
        .as_ref()
        .filter(|_| hold)
        .map(|view| view.texture().size());
    // Its groups hold the targets, and nothing asks the cache again on such a frame: dropped here,
    // the pool's eviction frees the memory.
    if !hold && inputs.main_view {
        state.bg_cache.clear();
        state.moments_bg_cache.clear();
    }
    let (Some(size), false) = (size, draws.is_empty()) else {
        // A culled draw still holds the targets (see below), so its return creates nothing.
        if let Some(size) = size {
            hold_targets(transients, d, size, moments_composite.is_some());
        }
        state.draws = draws;
        return None;
    };
    let debug = crate::resource_inspector::debug_usage();
    let target = |pool: &mut crate::TransientPool,
                  format: wgpu::TextureFormat,
                  extra: wgpu::TextureUsages,
                  label: &str| { acquire(pool, d, size, (format, extra), label) };
    // A host's own temporal pass may read the mask back.
    let mask = |pool: &mut crate::TransientPool| {
        target(
            pool,
            REACTIVE_FORMAT,
            wgpu::TextureUsages::COPY_SRC,
            "oit reactive mask",
        )
    };
    let built = |set: &Option<DeferredPipeline<wgpu::RenderPipeline>>| {
        set.as_ref().and_then(|p| p.try_get().cloned())
    };
    let (kind, reactive) = if let Some((pipelines, [read_bgl, shade_bgl])) = moments_composite {
        let moments = target(transients, MOMENTS_FORMAT, debug, "oit moments");
        let optical = target(transients, OPTICAL_DEPTH_FORMAT, debug, "oit optical depth");
        let light = target(transients, SHADE_FORMAT, debug, "oit moments light");
        let taken = target(transients, SHADE_FORMAT, debug, "oit moments taken");
        let added = target(transients, SHADE_FORMAT, debug, "oit moments added");
        let reactive = mask(transients);
        let (Some(through), Some(resolve)) =
            (pipelines[0].try_get().cloned(), pipelines[1].try_get().cloned())
        else {
            state.draws = draws;
            return None;
        };
        let pair = |set: &Option<[DeferredPipeline<wgpu::RenderPipeline>; 2]>| {
            let set = set.as_ref()?;
            Some([set[0].try_get().cloned()?, set[1].try_get().cloned()?])
        };
        let generations = [
            moments.generation,
            optical.generation,
            light.generation,
            taken.generation,
            added.generation,
        ];
        let group =
            |layout: &wgpu::BindGroupLayout, label: &str, (first, views): (u32, &[&wgpu::TextureView])| {
                let entries: Vec<_> = views
                    .iter()
                    .zip(first..)
                    .map(|(view, binding)| wgpu::BindGroupEntry {
                        binding,
                        resource: wgpu::BindingResource::TextureView(view),
                    })
                    .collect();
                d.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(label),
                    layout,
                    entries: &entries,
                })
            };
        let (read, shade) = state.moments_bg_cache.get_or_insert_with(generations, || {
            (
                group(
                    &read_bgl,
                    "oit moments read bg",
                    (MOMENTS_BINDING, &[&moments.view, &optical.view]),
                ),
                group(
                    &shade_bgl,
                    "oit moments shade bg",
                    (0, &[&light.view, &taken.view, &added.view]),
                ),
            )
        });
        let pass = MomentsPass {
            sets: [pair(&moments_sets[0]), pair(&moments_sets[1])],
            moments,
            optical,
            shade_targets: Box::new(MomentsShadeTargets { light, taken, added }),
            composite: [through, resolve],
            read,
            shade,
        };
        (PassKind::Moments(pass), reactive)
    } else {
        let accum = target(transients, ACCUM_FORMAT, debug, "oit accumulation");
        let revealage = target(transients, REVEALAGE_FORMAT, debug, "oit revealage");
        let reactive = mask(transients);
        let (Some(composite), Some(layout)) = (
            composite.as_ref().and_then(|p| p.try_get().cloned()),
            bgl.as_ref(),
        ) else {
            state.draws = draws;
            return None;
        };
        let group = state
            .bg_cache
            .get_or_insert_with((accum.generation, revealage.generation), || {
                d.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("oit composite bg"),
                    layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&accum.view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(&revealage.view),
                        },
                    ],
                })
            });
        let pass = WeightedPass {
            set: [built(&sets[0]), built(&sets[1])],
            accum,
            revealage,
            composite,
            group,
        };
        (PassKind::Weighted(pass), reactive)
    };
    let rect = draw_bounds(
        inputs.draws,
        &draws,
        inputs.meshes,
        inputs.view_proj,
        inputs.internal,
    );
    if inputs.main_view {
        let pixels = u64::from(rect[2]) * u64::from(rect[3]);
        let image = u64::from(size.width.max(1)) * u64::from(size.height.max(1));
        state.stats.covered_permille = (pixels * 1000 / image) as u32;
        state.stats.reactive_mask = true;
        state.stats.passes += 1;
        state.mask = Some(reactive.view.clone());
    }
    Some(OitPass {
        kind,
        reactive,
        draws,
        rect,
    })
}

/// One of the pass's pooled targets at the HDR image's size.
fn acquire(
    pool: &mut crate::TransientPool,
    d: &crate::TrackedDevice,
    size: wgpu::Extent3d,
    (format, extra): (wgpu::TextureFormat, wgpu::TextureUsages),
    label: &str,
) -> crate::TransientTexture {
    pool.acquire(
        d,
        &crate::TextureDesc::new(size.width.max(1), size.height.max(1), format).with_usage(
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING | extra,
        ),
        label,
    )
}

/// Takes the targets of a frame whose draws of the pass are all culled, so they stay in the pool and
/// a draw's return into view creates nothing on the frame path.
fn hold_targets(
    pool: &mut crate::TransientPool,
    d: &crate::TrackedDevice,
    size: wgpu::Extent3d,
    moments: bool,
) {
    let debug = crate::resource_inspector::debug_usage();
    let formats: &[(wgpu::TextureFormat, &str)] = if moments {
        &[
            (MOMENTS_FORMAT, "oit moments"),
            (OPTICAL_DEPTH_FORMAT, "oit optical depth"),
            (SHADE_FORMAT, "oit moments light"),
            (SHADE_FORMAT, "oit moments taken"),
            (SHADE_FORMAT, "oit moments added"),
        ]
    } else {
        &[
            (ACCUM_FORMAT, "oit accumulation"),
            (REVEALAGE_FORMAT, "oit revealage"),
        ]
    };
    for &(format, label) in formats {
        acquire(pool, d, size, (format, debug), label);
    }
    acquire(
        pool,
        d,
        size,
        (REACTIVE_FORMAT, wgpu::TextureUsages::COPY_SRC),
        "oit reactive mask",
    );
}

/// `[x, y, width, height]` in pixels around the pass's draws, at least one pixel. The full `size`
/// when a draw has no bound or crosses the near plane.
fn draw_bounds(
    draws: &[Draw],
    pass_draws: &[usize],
    meshes: &crate::key_hash::KeyMap<u64, super::MeshEntry>,
    view_proj: regia_core::glam::Mat4,
    size: [u32; 2],
) -> [u32; 4] {
    let full = [0, 0, size[0].max(1), size[1].max(1)];
    let mut union: Option<[f32; 4]> = None;
    for draw in pass_draws.iter().map(|&index| &draws[index]) {
        // A graph's vertex stage moves the surface past the mesh's bound.
        if draw.graph_vertex {
            return full;
        }
        let sphere = meshes
            .get(&draw.mesh)
            .and_then(|entry| super::gpu_cull::draw_sphere(draw, entry));
        let Some(rect) = sphere
            .and_then(|(center, radius)| super::subsurface_gpu::sphere_rect(center, radius, view_proj, size))
        else {
            return full;
        };
        union = Some(union.map_or(rect, |u| {
            [
                u[0].min(rect[0]),
                u[1].min(rect[1]),
                u[2].max(rect[2]),
                u[3].max(rect[3]),
            ]
        }));
    }
    let Some(u) = union else {
        return full;
    };
    let x0 = (u[0].floor().max(0.0) as u32).min(size[0].saturating_sub(1));
    let y0 = (u[1].floor().max(0.0) as u32).min(size[1].saturating_sub(1));
    let x1 = (u[2].ceil().max(0.0) as u32).clamp(x0 + 1, size[0].max(x0 + 1));
    let y1 = (u[3].ceil().max(0.0) as u32).clamp(y0 + 1, size[1].max(y0 + 1));
    [x0, y0, x1 - x0, y1 - y0]
}

/// What the accumulation draws read.
pub(super) struct OitDraws<'a> {
    pub(super) entries: &'a super::lifecycle::EntryLifecycle,
    pub(super) meshes: &'a crate::key_hash::KeyMap<u64, super::MeshEntry>,
    pub(super) materials: &'a crate::key_hash::KeyMap<u64, super::MaterialEntry>,
    pub(super) objects: &'a crate::key_hash::KeyMap<super::ObjectUniformKey, super::ObjectEntry>,
    pub(super) draws: &'a [Draw],
    pub(super) graph_sets: &'a GraphSets,
    pub(super) view_bg: &'a wgpu::BindGroup,
    pub(super) depth: &'a wgpu::TextureView,
    pub(super) color: &'a wgpu::TextureView,
    pub(super) texture_table_group: &'a Option<wgpu::BindGroup>,
    pub(super) viewport: [f32; 4],
    pub(super) scissor: [u32; 4],
    pub(super) trims: bool,
}

/// A cleared color attachment of the pass's own.
fn cleared(view: &wgpu::TextureView, clear: wgpu::Color) -> Option<wgpu::RenderPassColorAttachment<'_>> {
    Some(wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load: wgpu::LoadOp::Clear(clear),
            store: wgpu::StoreOp::Store,
        },
    })
}

/// The frame-debugger names of a draw loop: pass, counted pass, primary target and every
/// attachment target ([`crate::frame_stats::DrawTally::recording_targets`]).
type RecordNames = (&'static str, &'static str, &'static str, &'static [&'static str]);

/// One render pass over the pass's draws into `targets`, depth tested against the opaque depth
/// (read-only). `extra` is bound once after the view group (the moments at group 3);
/// `pipeline_of` picks each draw's pipeline. `record` names the loop for the draw log, so a
/// capture records its draws; `None` records nothing.
fn record_draw_pass<'r>(
    encoder: &mut wgpu::CommandEncoder,
    (label, targets): (&str, &[Option<wgpu::RenderPassColorAttachment<'_>>]),
    (extra, record): (Option<&wgpu::BindGroup>, Option<RecordNames>),
    (list, inputs): (&[usize], &OitDraws<'_>),
    pipeline_of: &dyn Fn(&Draw) -> Option<&'r wgpu::RenderPipeline>,
    binds: &mut crate::submission::BindCounts,
) -> crate::frame_stats::PassDrawCounts {
    let mut pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: targets,
        // Read-only: the draws test against the opaque depth and write none.
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: inputs.depth,
            depth_ops: None,
            stencil_ops: None,
        }),
        timestamp_writes: None,
        ..Default::default()
    });
    let mut tally = crate::frame_stats::DrawTally::with_texture_table(inputs.texture_table_group.as_ref());
    if let Some((pass_name, counted, target, all)) = record {
        tally = tally.recording_targets(pass_name, counted, target, all);
    }
    tally.set_bind_group(&mut pass, 0, inputs.view_bg, &[]);
    if let Some(group) = extra {
        tally.set_bind_group(&mut pass, 3, group, &[]);
    }
    let [x, y, w, h] = inputs.viewport;
    pass.set_viewport(x, y, w, h, 0.0, 1.0);
    let [sx, sy, sw, sh] = inputs.scissor;
    pass.set_scissor_rect(sx, sy, sw, sh);
    let mut mesh_binds = crate::submission::PassBinds::new(inputs.trims);
    for &index in list {
        let draw = &inputs.draws[index];
        let graph = draw
            .graph
            .and_then(|key| inputs.graph_sets.get(&(key, draw.cull_off)));
        let Some(pipeline) = pipeline_of(draw) else {
            continue;
        };
        let Some(mesh) = inputs.meshes.get(&draw.mesh) else {
            missing_draw_entry(&inputs.entries.skips, "mesh", draw.mesh);
            continue;
        };
        let Some(object) = inputs.objects.get(&draw.uniform_key()) else {
            missing_draw_entry(&inputs.entries.skips, "object", draw.object);
            continue;
        };
        let Some(material) = inputs.materials.get(&draw.material) else {
            missing_draw_entry(&inputs.entries.skips, "material", draw.material);
            continue;
        };
        if graph.is_some_and(|graph| graph.uv1) {
            let Some(uv1) = mesh.uv1.as_ref() else {
                continue;
            };
            mesh_binds.vertex(&mut pass, 1, uv1);
        }
        let pipe_name = match (graph.is_some(), draw.cull_off) {
            (true, true) => "material_graph_oit_double_sided",
            (true, false) => "material_graph_oit",
            (false, true) => "oit_double_sided",
            (false, false) => "oit",
        };
        tally.set_pipeline_named(&mut pass, pipeline, pipe_name);
        tally.set_bind_group(&mut pass, 1, &object.bg, &[]);
        tally.set_bind_group(&mut pass, 2, &material.bg, material.offsets());
        mesh_binds.mesh(&mut pass, &mesh.vb, &mesh.ib);
        tally.identify(|| super::forward_pass::draw_identity(draw));
        tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
    }
    binds.add(mesh_binds.counts());
    tally.finish()
}

/// The composite's render pass: the image loaded, the reactive mask cleared, inside the draws'
/// bounds.
fn begin_composite<'e>(
    encoder: &'e mut wgpu::CommandEncoder,
    pass: &OitPass,
    color: &wgpu::TextureView,
) -> wgpu::RenderPass<'e> {
    let mut composite = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("oit composite"),
        color_attachments: &[
            Some(wgpu::RenderPassColorAttachment {
                view: color,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            }),
            cleared(&pass.reactive.view, wgpu::Color::TRANSPARENT),
        ],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        ..Default::default()
    });
    composite.set_scissor_rect(pass.rect[0], pass.rect[1], pass.rect[2], pass.rect[3]);
    composite
}

/// Records the accumulation pass and the composite (weighted), or the moments pass, the shading
/// pass and the composite (moments, ADR-10993). The forward pass has ended its render pass and
/// begins a new one after this.
pub(super) fn record_oit(
    encoder: &mut wgpu::CommandEncoder,
    pass: &OitPass,
    inputs: &OitDraws<'_>,
    binds: &mut crate::submission::BindCounts,
) -> crate::frame_stats::PassDrawCounts {
    let _span = tracing::info_span!("oit").entered();
    let _crumb = crate::breadcrumbs::frame_pass("oit");
    match &pass.kind {
        PassKind::Weighted(weighted) => {
            let counts = record_draw_pass(
                encoder,
                (
                    "oit accumulation",
                    &[
                        cleared(&weighted.accum.view, wgpu::Color::TRANSPARENT),
                        cleared(&weighted.revealage.view, wgpu::Color::WHITE),
                    ],
                ),
                (
                    None,
                    Some((
                        "oit_accum",
                        "translucent",
                        "oit_accum",
                        &["oit_accum", "oit_revealage"],
                    )),
                ),
                (&pass.draws, inputs),
                &|draw: &Draw| match draw
                    .graph
                    .and_then(|key| inputs.graph_sets.get(&(key, draw.cull_off)))
                {
                    Some(_) => graph_pipeline(draw, inputs.graph_sets),
                    None => weighted.set[usize::from(draw.cull_off)].as_ref(),
                },
                binds,
            );
            let mut composite = begin_composite(encoder, pass, inputs.color);
            composite.set_pipeline(&weighted.composite);
            composite.set_bind_group(0, &weighted.group, &[]);
            composite.draw(0..3, 0..1);
            counts
        }
        PassKind::Moments(moments) => {
            let _span = tracing::info_span!("oit_moments").entered();
            let pick = |stage: usize| {
                move |draw: &Draw| {
                    moments.sets[usize::from(draw.cull_off)]
                        .as_ref()
                        .map(|set| &set[stage])
                }
            };
            let accumulate = record_draw_pass(
                encoder,
                (
                    "oit moments",
                    &[
                        cleared(&moments.moments.view, wgpu::Color::TRANSPARENT),
                        cleared(&moments.optical.view, wgpu::Color::TRANSPARENT),
                    ],
                ),
                (None, None),
                (&pass.draws, inputs),
                &pick(0),
                binds,
            );
            let shade = record_draw_pass(
                encoder,
                (
                    "oit moments shade",
                    &[
                        cleared(&moments.shade_targets.light.view, wgpu::Color::TRANSPARENT),
                        cleared(&moments.shade_targets.taken.view, wgpu::Color::TRANSPARENT),
                        cleared(&moments.shade_targets.added.view, wgpu::Color::TRANSPARENT),
                    ],
                ),
                (Some(&moments.read), None),
                (&pass.draws, inputs),
                &pick(1),
                binds,
            );
            let mut composite = begin_composite(encoder, pass, inputs.color);
            composite.set_bind_group(1, &moments.read, &[]);
            composite.set_bind_group(2, &moments.shade, &[]);
            for pipeline in &moments.composite {
                composite.set_pipeline(pipeline);
                composite.draw(0..3, 0..1);
            }
            accumulate.plus(shade)
        }
    }
}

/// The render pass the forward pass's blended run goes on in after a mid-pass handoff.
/// When `store_depth` is `true`, the pass keeps the forward pass's depth load/store attachment
/// (for example after `before_blended`); otherwise depth is read-only.
pub(super) fn begin_blended_run<'e>(
    encoder: &'e mut wgpu::CommandEncoder,
    color: &wgpu::TextureView,
    depth: &wgpu::TextureView,
    resolve: Option<&wgpu::TextureView>,
    store_depth: bool,
) -> wgpu::RenderPass<'e> {
    encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("forward blended"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: color,
            depth_slice: None,
            resolve_target: resolve,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: depth,
            depth_ops: store_depth.then_some(wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: None,
        ..Default::default()
    })
}

impl FrameRenderer {
    /// What the last main-view frame did with order-independent transparency (`render.oit`).
    #[must_use]
    pub fn oit_stats(&self) -> OitStats {
        self.oit.stats()
    }

    /// The reactive mask the last main-view frame wrote (red, 0..=1, at the render size), `None`
    /// when it ran no order-independent transparency. It holds the covered share of each pixel,
    /// scaled by [`crate::oit::REACTIVE_SCALE`]. The frame hands it to its upscaler; a host's own
    /// temporal pass may read it too, until the next frame.
    #[must_use]
    pub fn oit_reactive_mask(&self) -> Option<wgpu::TextureView> {
        self.oit.mask.clone()
    }

    /// Builds the accumulation and composite pipelines `materials` draw with for `target`, so a
    /// level's translucent material does not draw sorted on its first frames. [`Self::prewarm`]
    /// calls this for the HDR targets of a profile that asks.
    ///
    /// # Errors
    ///
    /// The warm queue running this shut down ([`crate::warm_cancelled`]).
    pub(super) fn prewarm_oit_materials(
        &mut self,
        device: &RenderDevice,
        target: GlassPipelineTarget,
        materials: &[&LabMaterial],
    ) -> Result<(), RenderError> {
        let d = &device.device;
        let sun_rt = self.culler.forward_sun_rt();
        // The per-frame forward blocks the next frame composes (ADR-10861).
        let extras = self.forward_extras_next();
        let Some(pipes) = self.pipes.as_mut() else {
            return Ok(());
        };
        if target.samples > 1 || target.encode {
            return Ok(());
        }
        let layout = pipes.forward_layout.clone();
        for material in materials.iter().filter(|m| material_takes_oit(m)) {
            let key = PipelineKey {
                format: target.format,
                encode: target.encode,
                double_sided: material.double_sided,
                samples: 1,
                sun_rt,
                studio_off: false,
                restir_di: false,
                extras,
                brdf: crate::brdf_energy::stamp_brdf(),
            };
            let set = pipes.oit.set(d, &layout, key);
            let composite = pipes.oit.composite(d, target.format);
            crate::pipeline_warm::warm_checkpoint()?;
            set.get();
            composite.get();
        }
        Ok(())
    }

    /// Game-frame warms: the accumulation pipelines of both cull modes and the composite of every
    /// single-sample HDR forward target the warm drew, the other forward module included. Nothing
    /// unless a translucent material showed up under a profile that asks. Returns how many
    /// pipelines it asked for.
    pub(crate) fn prewarm_oit(&mut self, device: &RenderDevice) -> Result<usize, RenderError> {
        if !self.oit.wanted() {
            return Ok(0);
        }
        let d = &device.device;
        // The trace can give way to the shadow map mid-play: its other module too (ADR-2035).
        let both_modules = self.sun_trace.report().selection.request != crate::hwrt::RtShadowRequest::Off;
        let Some(pipes) = self.pipes.as_mut() else {
            return Ok(0);
        };
        let layout = pipes.forward_layout.clone();
        let keys: Vec<PipelineKey> = pipes
            .sets
            .keys()
            .filter(|key| key.samples == 1 && !key.encode && super::subsurface_gpu::scatters_into(key.format))
            .copied()
            .collect();
        let mut asked = 0;
        for key in keys {
            crate::pipeline_warm::warm_checkpoint()?;
            pipes.oit.set(d, &layout, key).get();
            if both_modules {
                let twin = PipelineKey {
                    sun_rt: !key.sun_rt,
                    ..key
                };
                pipes.oit.set(d, &layout, twin).get();
                asked += 1;
            }
            pipes.oit.composite(d, key.format).get();
            asked += 2;
        }
        Ok(asked)
    }
}

#[cfg(test)]
mod tests {
    use crate::oit::{ACCUM_FORMAT, REVEALAGE_FORMAT, accum_targets};

    /// The targets blend as the paper says: a sum, and a product of what is let through.
    #[test]
    fn the_accumulation_targets_sum_and_multiply() {
        let [accum, revealage] = accum_targets();
        let accum = accum.expect("accumulation");
        assert_eq!(accum.format, ACCUM_FORMAT);
        let sum = accum.blend.expect("blended").color;
        assert_eq!(sum.src_factor, wgpu::BlendFactor::One);
        assert_eq!(sum.dst_factor, wgpu::BlendFactor::One);
        let revealage = revealage.expect("revealage");
        assert_eq!(revealage.format, REVEALAGE_FORMAT);
        let product = revealage.blend.expect("blended").color;
        assert_eq!(product.src_factor, wgpu::BlendFactor::Zero);
        assert_eq!(product.dst_factor, wgpu::BlendFactor::OneMinusSrc);
    }

    /// Sorted hair is a blended material and still stays out of the accumulation pass.
    #[test]
    fn sorted_hair_stays_in_the_sorted_blend() {
        let hair = super::LabMaterial {
            alpha_mode: super::ALPHA_BLEND,
            hair: crate::HairFactors {
                enabled: true,
                alpha: crate::HairAlpha::Sorted,
                ..crate::HairFactors::OFF
            },
            ..super::LabMaterial::default()
        };
        assert!(!super::material_takes_oit(&hair));
        let blend = super::LabMaterial {
            alpha_mode: super::ALPHA_BLEND,
            ..super::LabMaterial::default()
        };
        assert!(super::material_takes_oit(&blend));
    }

    /// Both formats blend on every device without a feature.
    #[test]
    fn the_targets_are_blendable_formats() {
        for format in [ACCUM_FORMAT, REVEALAGE_FORMAT] {
            assert!(
                format
                    .guaranteed_format_features(wgpu::Features::empty())
                    .flags
                    .contains(wgpu::TextureFormatFeatureFlags::BLENDABLE),
                "{format:?}"
            );
        }
    }
}
