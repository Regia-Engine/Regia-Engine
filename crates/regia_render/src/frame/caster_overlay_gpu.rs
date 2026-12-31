// SPDX-License-Identifier: MPL-2.0
//! The GPU side of the dynamic caster overlay (ADR-10118, KI-RN-002): the static depth layer
//! of the sun cascades and hardware depth copies between it and the live map.
//!
//! While the overlay is engaged the frame's sun shadow passes draw the static casters into the
//! static layer (`statics`), and each overlay job rebuilds a page of the live map (the cascades
//! the receivers sample) by copying the page from the static layer via `copy_texture_to_texture`
//! and drawing the moving casters over it. The live map holds exactly what a full redraw of every
//! caster would: depth testing keeps the nearest fragment whatever the draw order, and the copy
//! moves the texels unchanged without fragment-depth writes. The receivers' bindings never change.
//! The static layer is made when the overlay first engages and follows the cascade targets' size;
//! it is synced from the live map (one full-cascade copy) each time the overlay engages after the
//! passes drew into the live map.

use crate::compile_budget::CompileDevice as _;
use std::collections::HashMap;

/// One static-layer cascade: its depth texture, the view the static passes draw into, and the
/// blit bind group for partial sub-rect page copies (`Depth32Float` supports hardware
/// `copy_texture_to_texture` only for full-texture copies in WebGPU).
pub(super) struct StaticCascade {
    /// The static layer's depth texture (source/destination for full-cascade copies).
    pub(super) texture: wgpu::Texture,
    /// The static layer's view (the static passes' attachment while engaged).
    pub(super) view: wgpu::TextureView,
    /// Reads the static layer for partial sub-rect overlay page blits.
    pub(super) from_static: wgpu::BindGroup,
}

/// The overlay's per-view state: the CPU classifier and the static layer.
#[derive(Default)]
pub(crate) struct OverlayLayer {
    /// Which casters are in the overlay, and their pages.
    pub(super) cpu: crate::paged_shadow::CasterOverlay,
    /// This frame's live-map pages per cascade; the lists keep their storage between frames.
    pub(super) rounds: Vec<crate::paged_shadow::CascadeRound>,
    /// `(edge, active cascades, per cascade)` of the static layer.
    statics: Option<(u32, u32, Vec<StaticCascade>)>,
    /// The static layer holds the live map's static depth (false after a frame drew into the
    /// live map directly, or before the first engage).
    pub(super) synced: bool,
    /// The overlay is engaged this frame.
    pub(super) engaged: bool,
    /// The depth blit for partial sub-rect page copies, made on the first engage.
    blit: Option<BlitPipe>,
}

/// The blit pipeline and its layout.
struct BlitPipe {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
}

impl OverlayLayer {
    /// Drops the classifier's state (the shadow caches start over) but keeps the textures.
    pub(super) fn forget(&mut self) {
        self.cpu.clear();
        self.synced = false;
        self.engaged = false;
    }

    /// Bytes the static layer holds (Depth32Float, one texture per active cascade).
    pub(super) fn static_bytes(&self) -> u64 {
        self.statics.as_ref().map_or(0, |(edge, count, _)| {
            u64::from(*edge) * u64::from(*edge) * 4 * u64::from(*count)
        })
    }

    /// Frees the static layer (the cascades were reallocated, or the overlay switched off).
    pub(super) fn free(&mut self) {
        self.statics = None;
        self.synced = false;
    }

    /// The static layer's cascades, when made for `edge` and `count` cascades.
    pub(super) fn statics(&self, edge: u32, count: u32) -> Option<&[StaticCascade]> {
        self.statics
            .as_ref()
            .filter(|(e, c, _)| *e == edge && *c == count)
            .map(|(_, _, list)| list.as_slice())
    }

    /// The depth blit for partial sub-rect page copies, once [`Self::ensure`] made it.
    pub(super) fn blit(&self) -> Option<&wgpu::RenderPipeline> {
        self.blit.as_ref().map(|blit| &blit.pipeline)
    }

    /// Makes (or keeps) the blit and the static layer for `live` cascades of `edge` texels.
    pub(super) fn ensure(
        &mut self,
        d: &wgpu::Device,
        edge: u32,
        live: &[wgpu::TextureView],
    ) -> Result<(), crate::RenderError> {
        if self.blit.is_none() {
            self.blit = Some(BlitPipe::new(d)?);
        }
        let Some(blit) = self.blit.as_ref() else {
            return Ok(());
        };
        let count = live.len() as u32;
        if self.statics(edge, count).is_none() {
            let list = live
                .iter()
                .map(|_| {
                    let texture = d.create_texture(&wgpu::TextureDescriptor {
                        label: Some("csm static layer"),
                        size: wgpu::Extent3d {
                            width: edge,
                            height: edge,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Depth32Float,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING
                            | wgpu::TextureUsages::COPY_SRC
                            | wgpu::TextureUsages::COPY_DST,
                        view_formats: &[],
                    });
                    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                    let from_static = d.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("csm overlay from static"),
                        layout: &blit.layout,
                        entries: &[wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        }],
                    });
                    StaticCascade {
                        texture,
                        view,
                        from_static,
                    }
                })
                .collect();
            self.statics = Some((edge, count, list));
            self.synced = false;
        }
        Ok(())
    }
}

impl BlitPipe {
    /// Builds the depth blit (`shadow_overlay_blit.wgsl`) for partial sub-rect page copies.
    fn new(d: &wgpu::Device) -> Result<Self, crate::RenderError> {
        let module = super::pipelines::shader_module(
            d,
            "shadow overlay blit",
            include_str!("../../shaders/shadow_overlay_blit.wgsl"),
            "shadow_overlay_blit.wgsl",
            HashMap::new(),
        )?;
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("shadow overlay blit"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Depth,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("shadow overlay blit"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = d.compile_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("shadow overlay blit"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: crate::pipeline_cache::cache_for(d).as_deref(),
        });
        Ok(Self { layout, pipeline })
    }
}

impl super::FrameRenderer {
    /// Turns the sun cascades' dynamic caster overlay on or off (on by default; ADR-10118).
    ///
    /// With it on, a caster that moves leaves the cached sun pages: the static casters stay in a
    /// static depth layer, and the pages under the moving casters are rebuilt from it with only
    /// those casters drawn, so the static casters there are not drawn again while one moves. The
    /// shadow is the same as with every caster redrawn. It stays idle (and makes no static layer)
    /// while nothing moves, without paged sun shadows, with two-phase shadow occlusion on
    /// ([`Self::set_shadow_occlusion`]) and under a shared draw without cascade keys.
    /// Off frees the static layer and redraws the cascades once.
    pub fn set_shadow_caster_overlay(&mut self, enabled: bool) {
        self.caster_overlay_off = !enabled;
        if !enabled {
            if self.caster_overlay.engaged || self.caster_overlay.cpu.active() {
                self.csm_valid = false;
            }
            self.caster_overlay.forget();
            self.caster_overlay.free();
        }
    }

    /// [`Self::set_shadow_caster_overlay`]'s switch.
    #[must_use]
    pub fn shadow_caster_overlay(&self) -> bool {
        !self.caster_overlay_off
    }
}
