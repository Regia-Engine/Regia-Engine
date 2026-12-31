// SPDX-License-Identifier: MPL-2.0
//! GPU side of host particle art (`.vfx.ron` v10, ADR-16083): one shared `Rgba8UnormSrgb` 2D
//! texture array every textured emitter samples, a linear and a nearest sampler, and a uniform
//! table of explicit UV rects.
//!
//! The array is created on the first registration (a 1×1 placeholder is bound until then, so a
//! scene without host art pays one texel). Every registered texture keeps its layers for the
//! life of the context; a texture the library replaced (a new `Arc`) is written over its old
//! layers when the layer count matches, and gets new layers otherwise.

use std::collections::HashMap;
use std::sync::Arc;

use regia_render::TrackedDevice;

use crate::art::{
    ART_MAX_LAYERS, ART_MAX_RECTS, ART_MIP_LEVELS, ART_SIZE, ArtSlot, RectRun, VfxArtError, VfxTexture,
};
use crate::format::UvRectDef;

/// The texture slot cache entry: the library texture it was uploaded from and its layers.
struct Registered {
    source: Arc<VfxTexture>,
    slot: ArtSlot,
}

/// Shared particle art: texture array, samplers and the UV rect table.
pub(crate) struct ArtPool {
    texture: Option<wgpu::Texture>,
    view: wgpu::TextureView,
    linear: wgpu::Sampler,
    nearest: wgpu::Sampler,
    rects: wgpu::Buffer,
    rect_runs: Vec<(Vec<[f32; 4]>, RectRun)>,
    rects_used: u32,
    by_name: HashMap<String, Registered>,
    layers_used: u32,
}

impl ArtPool {
    /// The pool with its placeholder view, samplers and an all-zero rect table.
    pub(crate) fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let placeholder = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("vfx art placeholder"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &placeholder,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[255, 255, 255, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let view = array_view(&placeholder);
        let sampler = |label: &str, filter: wgpu::FilterMode| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(label),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: filter,
                min_filter: filter,
                mipmap_filter: match filter {
                    wgpu::FilterMode::Nearest => wgpu::MipmapFilterMode::Nearest,
                    wgpu::FilterMode::Linear => wgpu::MipmapFilterMode::Linear,
                },
                ..Default::default()
            })
        };
        let rects = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vfx art rects"),
            size: (ART_MAX_RECTS * 16) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            texture: None,
            view,
            linear: sampler("vfx art linear", wgpu::FilterMode::Linear),
            nearest: sampler("vfx art nearest", wgpu::FilterMode::Nearest),
            rects,
            rect_runs: Vec::new(),
            rects_used: 0,
            by_name: HashMap::new(),
            layers_used: 0,
        }
    }

    /// The array view the particle bind group binds (binding 15).
    pub(crate) fn view(&self) -> &wgpu::TextureView {
        &self.view
    }

    /// The linear sampler (binding 16).
    pub(crate) fn linear(&self) -> &wgpu::Sampler {
        &self.linear
    }

    /// The nearest sampler (binding 17).
    pub(crate) fn nearest(&self) -> &wgpu::Sampler {
        &self.nearest
    }

    /// The UV rect table (binding 18).
    pub(crate) fn rects(&self) -> &wgpu::Buffer {
        &self.rects
    }

    /// Layers in use.
    pub(crate) fn layers_used(&self) -> u32 {
        self.layers_used
    }

    /// The layers of the texture registered as `name`, uploading it on first use (or when the
    /// library replaced it). The `bool` is `true` when the array was created by this call (the
    /// caller rebuilds the bind groups that bind the view).
    pub(crate) fn slot(
        &mut self,
        device: &TrackedDevice,
        queue: &wgpu::Queue,
        name: &str,
        texture: &Arc<VfxTexture>,
    ) -> Result<(ArtSlot, bool), VfxArtError> {
        let layers = texture.layer_count();
        let reuse = match self.by_name.get(name) {
            Some(r) if Arc::ptr_eq(&r.source, texture) => return Ok((r.slot, false)),
            Some(r) if r.slot.layers == layers => Some(r.slot),
            _ => None,
        };
        let slot = match reuse {
            Some(slot) => slot,
            None => {
                if self.layers_used + layers > ART_MAX_LAYERS {
                    return Err(VfxArtError::Full(format!(
                        "texture '{name}' needs {layers} layers, {} of {ART_MAX_LAYERS} are free",
                        ART_MAX_LAYERS - self.layers_used
                    )));
                }
                let slot = ArtSlot {
                    first_layer: self.layers_used,
                    layers,
                };
                self.layers_used += layers;
                slot
            }
        };
        let _span = tracing::info_span!("vfx_art_upload", layers).entered();
        let created = if self.texture.is_none() {
            let array = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("vfx art array"),
                size: wgpu::Extent3d {
                    width: ART_SIZE,
                    height: ART_SIZE,
                    depth_or_array_layers: ART_MAX_LAYERS,
                },
                mip_level_count: ART_MIP_LEVELS,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            self.view = array_view(&array);
            self.texture = Some(array);
            true
        } else {
            false
        };
        let Some(array) = self.texture.as_ref() else {
            return Err(VfxArtError::Full("art array missing".into()));
        };
        for layer in 0..layers {
            for (level, data) in texture.layer_mips(layer as usize).iter().enumerate() {
                let side = (ART_SIZE >> level).max(1);
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: array,
                        mip_level: level as u32,
                        origin: wgpu::Origin3d {
                            x: 0,
                            y: 0,
                            z: slot.first_layer + layer,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    data,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(side * 4),
                        rows_per_image: Some(side),
                    },
                    wgpu::Extent3d {
                        width: side,
                        height: side,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        self.by_name.insert(
            name.to_string(),
            Registered {
                source: Arc::clone(texture),
                slot,
            },
        );
        Ok((slot, created))
    }

    /// The run of `rects` in the table, writing it on first use. Identical lists share one run.
    pub(crate) fn rect_run(
        &mut self,
        queue: &wgpu::Queue,
        rects: &[UvRectDef],
    ) -> Result<RectRun, VfxArtError> {
        let packed: Vec<[f32; 4]> = rects.iter().map(|r| [r.u, r.v, r.w, r.h]).collect();
        if let Some((_, run)) = self.rect_runs.iter().find(|(list, _)| *list == packed) {
            return Ok(*run);
        }
        let count = packed.len() as u32;
        if (self.rects_used + count) as usize > ART_MAX_RECTS {
            return Err(VfxArtError::Full(format!(
                "{count} uv rects, {} of {ART_MAX_RECTS} are free",
                ART_MAX_RECTS as u32 - self.rects_used
            )));
        }
        let run = RectRun {
            first: self.rects_used,
            count,
        };
        queue.write_buffer(
            &self.rects,
            u64::from(run.first) * 16,
            bytemuck::cast_slice(&packed),
        );
        self.rects_used += count;
        self.rect_runs.push((packed, run));
        Ok(run)
    }
}

fn array_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        label: Some("vfx art view"),
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    })
}
