// SPDX-License-Identifier: MPL-2.0
//! GPU texture and sampler management for [`crate::DebugViewMode::Matcap`] (ADR-15975).
//!
//! Keeps the currently selected [`crate::MatcapSource`], lazily uploads it as an
//! `Rgba8UnormSrgb` texture (skipping re-upload when the cache key matches), and tracks a
//! generation counter so cached view bind groups rebuild whenever the texture changes.

use std::sync::Arc;

use super::FrameRenderer;
use crate::device::TrackedQueue;
use crate::matcap::{MatcapImage, MatcapPreset, MatcapSource};
use crate::{RenderDevice, RenderError, TrackedDevice};

impl FrameRenderer {
    /// Installs a custom RGBA8 sRGB matcap image for [`crate::DebugViewMode::Matcap`] and uploads
    /// it to the GPU immediately (ADR-15975).
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] if the image dimensions or byte count are invalid.
    pub fn set_matcap(&mut self, device: &RenderDevice, image: &MatcapImage) -> Result<(), RenderError> {
        let validated = MatcapImage::new(image.width, image.height, image.rgba8.clone())
            .map_err(|err| RenderError::Encode(err.to_string()))?;
        let source = MatcapSource::custom("custom", Arc::new(validated));
        self.set_matcap_source(device, &source)
    }

    /// Selects one of the built-in procedural matcap presets and uploads it to the GPU when it
    /// differs from the currently uploaded matcap (ADR-15975).
    ///
    /// # Errors
    ///
    /// Currently infallible; returns `Result` for symmetry with [`Self::set_matcap`].
    pub fn set_matcap_preset(
        &mut self,
        device: &RenderDevice,
        preset: MatcapPreset,
    ) -> Result<(), RenderError> {
        self.set_matcap_source(device, &MatcapSource::Builtin(preset))
    }

    /// Selects `source` (built-in preset or session-custom image) and uploads it to the GPU when
    /// its pixels differ from the currently uploaded matcap (ADR-15975).
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] if a custom image has invalid dimensions or byte count.
    pub fn set_matcap_source(
        &mut self,
        device: &RenderDevice,
        source: &MatcapSource,
    ) -> Result<(), RenderError> {
        if let MatcapSource::Custom { image, .. } = source {
            MatcapImage::new(image.width, image.height, image.rgba8.clone())
                .map_err(|err| RenderError::Encode(err.to_string()))?;
        }
        self.matcap.set_source_now(&device.device, &device.queue, source);
        self.screen_cache_key = None;
        Ok(())
    }

    /// Records `source` for subsequent matcap frames without uploading immediately; the GPU
    /// texture is uploaded lazily on the next frame rendered in [`crate::DebugViewMode::Matcap`].
    pub fn set_matcap_source_deferred(&mut self, source: &MatcapSource) {
        if !self.matcap.source().same_pixels(source) {
            self.matcap.set_source_deferred(source);
            self.screen_cache_key = None;
        }
    }

    /// Returns the currently selected matcap source.
    #[must_use]
    pub fn matcap_source(&self) -> &MatcapSource {
        self.matcap.source()
    }
}

/// Renderer-owned GPU state for matcap shading.
#[derive(Default)]
pub(super) struct MatcapGpuState {
    source: MatcapSource,
    uploaded_source: Option<MatcapSource>,
    texture: Option<(wgpu::Texture, wgpu::TextureView)>,
    sampler: Option<wgpu::Sampler>,
    generation: u64,
    view_gen: u64,
}

impl MatcapGpuState {
    /// Returns the currently selected matcap source.
    pub(super) fn source(&self) -> &MatcapSource {
        &self.source
    }

    /// Updates the pending source without touching the GPU; uploaded lazily on the next matcap
    /// frame if its pixels changed.
    pub(super) fn set_source_deferred(&mut self, source: &MatcapSource) {
        if !self.source.same_pixels(source) {
            self.source = source.clone();
        }
    }

    /// Sets `source` and uploads it immediately when its pixels differ from what is on the GPU.
    pub(super) fn set_source_now(&mut self, d: &wgpu::Device, q: &wgpu::Queue, source: &MatcapSource) {
        self.source = source.clone();
        self.ensure_uploaded_raw(d, q);
    }

    /// Ensures the active matcap texture and clamp-to-edge linear sampler exist on the GPU.
    pub(super) fn ensure_gpu(&mut self, d: &TrackedDevice, q: &TrackedQueue) {
        self.ensure_uploaded_raw(d, q.untracked());
    }

    /// Uploads the active matcap texture lazily, on frames that render the matcap view (ADR-15975).
    pub(super) fn ensure_for_view(&mut self, matcap_view: bool, d: &TrackedDevice, q: &TrackedQueue) {
        if matcap_view {
            self.ensure_gpu(d, q);
        }
    }

    /// Returns `true` once after the GPU texture has changed since the last view bind group check.
    pub(super) fn take_view_dirty(&mut self) -> bool {
        if self.generation != self.view_gen {
            self.view_gen = self.generation;
            true
        } else {
            false
        }
    }

    /// Active `(texture_view, sampler)` pair once uploaded.
    pub(super) fn bindings(&self) -> Option<(&wgpu::TextureView, &wgpu::Sampler)> {
        let (_, view) = self.texture.as_ref()?;
        let sampler = self.sampler.as_ref()?;
        Some((view, sampler))
    }

    fn ensure_uploaded_raw(&mut self, d: &wgpu::Device, q: &wgpu::Queue) {
        if self.sampler.is_none() {
            self.sampler = Some(d.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("matcap linear clamp"),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                mipmap_filter: wgpu::MipmapFilterMode::Nearest,
                ..Default::default()
            }));
        }
        if self.texture.is_some()
            && self
                .uploaded_source
                .as_ref()
                .is_some_and(|uploaded| uploaded.same_pixels(&self.source))
        {
            return;
        }
        let _span = tracing::debug_span!("matcap_upload").entered();
        let image = self.source.image();
        let uploaded = upload_matcap_texture(d, q, &image);
        self.texture = Some(uploaded);
        self.uploaded_source = Some(self.source.clone());
        self.generation = self.generation.wrapping_add(1);
    }
}

fn upload_matcap_texture(
    d: &wgpu::Device,
    q: &wgpu::Queue,
    image: &MatcapImage,
) -> (wgpu::Texture, wgpu::TextureView) {
    let size = wgpu::Extent3d {
        width: image.width,
        height: image.height,
        depth_or_array_layers: 1,
    };
    let texture = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("matcap texture"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    q.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &image.rgba8,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(image.width * 4),
            rows_per_image: Some(image.height),
        },
        size,
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}
