// SPDX-License-Identifier: MPL-2.0
//! The far grass field's GPU side (ADR-16655, [`crate::grass::far`]): the mipped mask the terrain
//! samples at group 1 binding 26, and the switch between the shared colour pipelines with and
//! without the `@grass-far` code.

use crate::grass::GrassMask;
use crate::grass::far::{FarMask, GrassFarRows, TexelRect};

use super::TerrainGpu;

/// Group 1 binding of the far field's mask.
pub(super) const GRASS_FAR_BINDING: u32 = 26;

/// Sampled textures per fragment stage a device needs for [`GRASS_FAR_BINDING`]: the terrain's
/// colour pass already fills the 32 of the minimum device (the engine's blue-noise table asks
/// for the same room).
const GRASS_FAR_MIN_SAMPLED_TEXTURES: u32 = 48;

/// Whether a device's terrain layout carries the far field's mask.
pub(super) fn supported(limits: &wgpu::Limits) -> bool {
    limits.max_sampled_textures_per_shader_stage >= GRASS_FAR_MIN_SAMPLED_TEXTURES
}

/// The mask binding of a device that has it: the 1×1 stand-in and the field's own while it is on.
pub(super) struct GrassFarBinding {
    pub off: wgpu::TextureView,
    pub on: Option<wgpu::TextureView>,
}

impl GrassFarBinding {
    pub fn view(&self) -> &wgpu::TextureView {
        self.on.as_ref().unwrap_or(&self.off)
    }
}

/// The uploaded [`FarMask`] of a bound grass layer.
pub(super) struct GrassFarTexture {
    mask: FarMask,
    generation: u64,
    texture: wgpu::Texture,
    pub view: wgpu::TextureView,
}

impl GrassFarTexture {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, mask: &GrassMask) -> Self {
        let _span = tracing::info_span!("grass_far_mask_build").entered();
        let far = FarMask::build(mask);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("grass far mask"),
            size: wgpu::Extent3d {
                width: far.side(),
                height: far.side(),
                depth_or_array_layers: (far.classes() as u32).max(1),
            },
            mip_level_count: far.mips(),
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        let new = Self {
            generation: mask.generation(),
            texture,
            view,
            mask: far,
        };
        new.upload(queue, new.mask.full_rect());
        new
    }

    /// Follows `mask`: the texels of `discs` (map-local centre x, z and radius) when only those
    /// changed since the last call, else all of them.
    pub fn follow(
        &mut self,
        queue: &wgpu::Queue,
        mask: &GrassMask,
        discs: Option<&[[f32; 3]]>,
        extent: [f32; 2],
    ) {
        if self.generation == mask.generation() {
            return;
        }
        let _span = tracing::info_span!("grass_far_mask_refresh").entered();
        self.generation = mask.generation();
        match discs {
            Some(discs) => {
                for &[x, z, radius] in discs {
                    if let Some(rect) = self.mask.rect_of_disc([x, z], radius, extent) {
                        self.mask.refresh(mask, rect);
                        self.upload(queue, rect);
                    }
                }
            }
            None => {
                self.mask.refresh(mask, self.mask.full_rect());
                self.upload(queue, self.mask.full_rect());
            }
        }
    }

    fn upload(&self, queue: &wgpu::Queue, rect: TexelRect) {
        for class in 0..self.mask.classes() {
            for level in 0..self.mask.mips() {
                let Some(texels) = self.mask.level(class, level) else {
                    continue;
                };
                let side = self.mask.side() >> level;
                let r = FarMask::rect_at(rect, level);
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &self.texture,
                        mip_level: level,
                        origin: wgpu::Origin3d {
                            x: r.x[0],
                            y: r.z[0],
                            z: class as u32,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    texels,
                    wgpu::TexelCopyBufferLayout {
                        offset: (u64::from(r.z[0]) * u64::from(side) + u64::from(r.x[0])) * 4,
                        bytes_per_row: Some(side * 4),
                        rows_per_image: Some(side),
                    },
                    wgpu::Extent3d {
                        width: r.x[1] - r.x[0],
                        height: r.z[1] - r.z[0],
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
    }
}

impl TerrainGpu {
    /// Whether this device can carry a grass field past its blades (ADR-16655).
    #[must_use]
    pub fn grass_far_supported(&self) -> bool {
        self.material_textures.grass_far.is_some()
    }

    /// Whether the shared colour pipelines run the `@grass-far` code ([`super::without_grass_far`]
    /// strips it otherwise).
    #[must_use]
    pub fn grass_far_on(&self) -> bool {
        self.shared_grass_far
    }

    /// Selects the shared colour pipelines with or without the far field, ahead of their build.
    pub(super) fn select_grass_far(&mut self, on: bool) {
        let on = on && self.grass_far_supported();
        if on != self.shared_grass_far {
            self.shared_grass_far = on;
            self.rebuild_ground_look_variant();
        }
    }

    /// The far field of the next colour pass: its mask and rows, `None` when off.
    pub(super) fn set_grass_far(&mut self, field: Option<(&wgpu::TextureView, GrassFarRows)>) {
        let Some(binding) = self.material_textures.grass_far.as_mut() else {
            return;
        };
        let view = field.as_ref().map(|(view, _)| *view);
        if binding.on.as_ref() != view {
            binding.on = view.cloned();
            self.terrain_bind = self.build_terrain_bind();
        }
        self.select_grass_far(field.is_some());
        if let Some((_, rows)) = field
            && self.material_state.grass_far != rows.0
        {
            self.material_state.grass_far = rows.0;
            self.queue
                .write_buffer(&self.material_buffer, 0, bytemuck::bytes_of(&self.material_state));
        }
    }
}
