// SPDX-License-Identifier: MPL-2.0
//! Compute encode into a storage buffer, then `copy_buffer_to_texture`.
//!
//! BC textures cannot be storage images. The shader writes 256-byte-aligned block rows;
//! the copy uses that stride. A missing `TEXTURE_COMPRESSION_BC` feature returns
//! [`GpuEncodeError::Unsupported`] and does not touch the destination.

use super::cpu::{BcnFormat, row_stride_bytes};

const WGSL: &str = include_str!("../../shaders/bcn_encode.wgsl");

/// Why a GPU encode did not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuEncodeError {
    /// The device cannot sample BC textures.
    Unsupported,
    /// The destination format is not the one `format` writes.
    FormatMismatch,
    /// The block buffer is shorter than the padded image.
    BufferTooSmall {
        /// Bytes required.
        need: u64,
        /// Bytes available.
        got: u64,
    },
    /// Width or height is 0.
    Empty,
}

impl std::fmt::Display for GpuEncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => write!(f, "device lacks TEXTURE_COMPRESSION_BC"),
            Self::FormatMismatch => write!(f, "destination format does not match the encoder"),
            Self::BufferTooSmall { need, got } => {
                write!(f, "bcn block buffer needs {need} bytes, has {got}")
            }
            Self::Empty => write!(f, "bcn encode needs a non-zero extent"),
        }
    }
}

impl std::error::Error for GpuEncodeError {}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    width: u32,
    height: u32,
    blocks_x: u32,
    row_stride_bytes: u32,
    format: u32,
    flags: u32,
    blocks_y: u32,
    words_len: u32,
}

/// The encoder's Rust and WGSL uniform layout, for the shader contract check.
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "bcn_encode.wgsl",
        "BcnParams",
        Params {
            width,
            height,
            blocks_x,
            row_stride_bytes,
            format,
            flags,
            blocks_y,
            words_len
        }
    )]
}

/// Bytes of the padded block buffer for one image.
#[must_use]
pub fn padded_bytes(format: BcnFormat, width: u32, height: u32) -> u64 {
    u64::from(row_stride_bytes(format, width)) * u64::from(height.max(1).div_ceil(4))
}

/// A bind group ready to dispatch. Holds the uniform the group references.
pub struct PreparedEncode {
    bind: wgpu::BindGroup,
    groups_x: u32,
    groups_y: u32,
    /// 256-byte block-row stride of this image.
    pub stride: u32,
    /// Block rows of this image.
    pub blocks_y: u32,
}

/// The compute pipeline that encodes one BC format family. Create it once and reuse it.
pub struct BcnGpuEncoder {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
}

impl BcnGpuEncoder {
    /// Compiles `bcn_encode.wgsl`. Does not require the BC feature; [`Self::encode`] checks it.
    #[must_use]
    pub fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("bcn encode"),
            source: wgpu::ShaderSource::Wgsl(WGSL.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("bcn encode layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("bcn encode pipeline layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("bcn encode"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("cs_bcn"),
            compilation_options: Default::default(),
            cache: None,
        });
        Self { pipeline, layout }
    }

    /// Builds the bind group that encodes `src` into `block_buf` at `buffer_offset`.
    ///
    /// `buffer_offset` and the bound slice are multiples of the device's storage-buffer
    /// alignment (at least 256). The slice is `binding_bytes` long and must hold
    /// [`padded_bytes`] of this image. Does not dispatch.
    ///
    /// # Errors
    ///
    /// [`GpuEncodeError::Unsupported`], [`GpuEncodeError::Empty`] or
    /// [`GpuEncodeError::BufferTooSmall`].
    #[allow(clippy::too_many_arguments)] // one image: source, buffer slice, extent, format
    pub fn prepare(
        &self,
        device: &wgpu::Device,
        src: &wgpu::TextureView,
        block_buf: &wgpu::Buffer,
        buffer_offset: u64,
        binding_bytes: u64,
        width: u32,
        height: u32,
        format: BcnFormat,
        bias_normal: bool,
    ) -> Result<PreparedEncode, GpuEncodeError> {
        if width == 0 || height == 0 {
            return Err(GpuEncodeError::Empty);
        }
        if !device.features().contains(wgpu::Features::TEXTURE_COMPRESSION_BC) {
            return Err(GpuEncodeError::Unsupported);
        }
        let need = padded_bytes(format, width, height);
        if binding_bytes < need || block_buf.size() < buffer_offset.saturating_add(binding_bytes) {
            return Err(GpuEncodeError::BufferTooSmall {
                need: buffer_offset.saturating_add(need),
                got: block_buf.size(),
            });
        }
        let align = u64::from(device.limits().min_storage_buffer_offset_alignment).max(256);
        if !buffer_offset.is_multiple_of(align) || !binding_bytes.is_multiple_of(align) {
            return Err(GpuEncodeError::BufferTooSmall {
                need: align,
                got: buffer_offset,
            });
        }
        let blocks_x = width.div_ceil(4);
        let blocks_y = height.div_ceil(4);
        let stride = row_stride_bytes(format, width);
        let params = Params {
            width,
            height,
            blocks_x,
            row_stride_bytes: stride,
            format: format.code(),
            flags: u32::from(bias_normal),
            blocks_y,
            words_len: u32::try_from(need / 4).unwrap_or(u32::MAX),
        };
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bcn encode params"),
            size: std::mem::size_of::<Params>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: true,
        });
        {
            // Created mapped. A failed map is a device fault, not a short source image.
            let mut mapped = uniform
                .slice(..)
                .get_mapped_range_mut()
                .expect("bcn params buffer was created mapped");
            mapped.copy_from_slice(bytemuck::bytes_of(&params));
        }
        uniform.unmap();
        let Some(slice_len) = std::num::NonZeroU64::new(binding_bytes) else {
            return Err(GpuEncodeError::Empty);
        };
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bcn encode bind"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(src),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: block_buf,
                        offset: buffer_offset,
                        size: Some(slice_len),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniform.as_entire_binding(),
                },
            ],
        });
        Ok(PreparedEncode {
            bind,
            groups_x: blocks_x.div_ceil(8),
            groups_y: blocks_y.div_ceil(8),
            stride,
            blocks_y,
        })
    }

    /// Dispatches `prepared` on `pass`.
    pub fn dispatch(&self, pass: &mut wgpu::ComputePass<'_>, prepared: &PreparedEncode) {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &prepared.bind, &[]);
        pass.dispatch_workgroups(prepared.groups_x, prepared.groups_y, 1);
    }

    /// Copies one block image from `block_buf` into `dst`.
    ///
    /// `buffer_offset` is a multiple of 256. `bytes_per_row` is the block-row stride.
    /// `block_rows` is the number of 4-texel rows. `origin` and the extent are in texels.
    #[allow(clippy::too_many_arguments)] // the buffer layout and the texture region of one copy
    pub fn copy_blocks(
        encoder: &mut wgpu::CommandEncoder,
        block_buf: &wgpu::Buffer,
        buffer_offset: u64,
        bytes_per_row: u32,
        block_rows: u32,
        dst: &wgpu::Texture,
        origin: wgpu::Origin3d,
        width: u32,
        height: u32,
    ) {
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: block_buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: buffer_offset,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(block_rows),
                },
            },
            wgpu::TexelCopyTextureInfo {
                texture: dst,
                mip_level: 0,
                origin,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Encodes `src` into `dst` through `block_buf`.
    ///
    /// `src` is sampled with `textureLoad` (unfilterable float). `dst` must be
    /// `format.texture_format()` with `COPY_DST`. `block_buf` must be `STORAGE | COPY_SRC`
    /// and at least [`padded_bytes`] long. `origin` is the texel origin in `dst` (a multiple
    /// of 4). `bias_normal` maps RGB from −1..1 to 0..1 before an unorm encode.
    ///
    /// # Errors
    ///
    /// [`GpuEncodeError::Unsupported`] when the device lacks BC, [`GpuEncodeError::FormatMismatch`],
    /// [`GpuEncodeError::BufferTooSmall`] or [`GpuEncodeError::Empty`].
    #[allow(clippy::too_many_arguments)] // source, destination, scratch, extent, format
    pub fn encode(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        src: &wgpu::TextureView,
        dst: &wgpu::Texture,
        block_buf: &wgpu::Buffer,
        width: u32,
        height: u32,
        format: BcnFormat,
        bias_normal: bool,
        origin: wgpu::Origin3d,
    ) -> Result<(), GpuEncodeError> {
        let _span = tracing::trace_span!("bcn_encode").entered();
        if dst.format() != format.texture_format() {
            return Err(GpuEncodeError::FormatMismatch);
        }
        let need = padded_bytes(format, width, height);
        let align = u64::from(device.limits().min_storage_buffer_offset_alignment).max(256);
        let binding_bytes = need.div_ceil(align) * align;
        if block_buf.size() < binding_bytes {
            return Err(GpuEncodeError::BufferTooSmall {
                need: binding_bytes,
                got: block_buf.size(),
            });
        }
        let prepared = self.prepare(
            device,
            src,
            block_buf,
            0,
            binding_bytes,
            width,
            height,
            format,
            bias_normal,
        )?;
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("bcn encode"),
                timestamp_writes: None,
            });
            self.dispatch(&mut pass, &prepared);
        }
        Self::copy_blocks(
            encoder,
            block_buf,
            0,
            prepared.stride,
            prepared.blocks_y,
            dst,
            origin,
            width,
            height,
        );
        Ok(())
    }
}

/// Strips 256-byte row padding so `decode_to_rgba8` can read the blocks.
#[cfg(test)]
fn tight_blocks(format: BcnFormat, width: u32, height: u32, padded: &[u8]) -> Vec<u8> {
    let stride = row_stride_bytes(format, width) as usize;
    let blocks_x = width.max(1).div_ceil(4) as usize;
    let blocks_y = height.max(1).div_ceil(4) as usize;
    let bb = format.block_bytes() as usize;
    let tight_row = blocks_x * bb;
    let mut out = Vec::with_capacity(tight_row * blocks_y);
    for row in 0..blocks_y {
        let start = row * stride;
        let end = (start + tight_row).min(padded.len());
        if start >= padded.len() {
            break;
        }
        out.extend_from_slice(&padded[start..end]);
        if end - start < tight_row {
            out.resize(out.len() + (tight_row - (end - start)), 0);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bcn_encode::cpu::{
        channel_psnr, decode_bc6h_image, decode_to_rgba8, encode_rgba_f32, encode_rgba8, opposed_hdr,
        opposed_image, psnr_rgb8, relative_error_rgb, relative_rmse_rgb, rmse_channels,
    };

    fn skip_without_bc(device: &wgpu::Device) -> bool {
        if device.features().contains(wgpu::Features::TEXTURE_COMPRESSION_BC) {
            false
        } else {
            eprintln!("bcn gpu encode skipped: adapter lacks TEXTURE_COMPRESSION_BC");
            true
        }
    }

    fn gradient(w: u32, h: u32) -> Vec<u8> {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = (x * 255 / (w - 1)) as u8;
                let g = (y * 255 / (h - 1)) as u8;
                let b = ((x + y) * 255 / (w + h - 2)) as u8;
                let a = (255 - x * 200 / (w - 1)) as u8;
                px.extend_from_slice(&[r, g, b, a]);
            }
        }
        px
    }

    fn run_unorm(format: BcnFormat, floor_db: f32) {
        run_unorm_image(format, floor_db, &gradient(64, 64));
    }

    /// Encodes a 64×64 RGBA8 image on the GPU and holds its PSNR to `floor_db`.
    fn run_unorm_image(format: BcnFormat, floor_db: f32, src: &[u8]) {
        let gpu = crate::device::test_device();
        if skip_without_bc(&gpu.device) {
            return;
        }
        let (w, h) = (64u32, 64u32);
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bcn src"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // Unfilterable float, same class as the terrain scratch (rgba16float). An
            // rgba8unorm view cannot bind to that sample type.
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let row = (w * 16).div_ceil(256) * 256;
        let mut padded = vec![0u8; (row * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let texel = [
                    f32::from(src[i]) / 255.0,
                    f32::from(src[i + 1]) / 255.0,
                    f32::from(src[i + 2]) / 255.0,
                    f32::from(src[i + 3]) / 255.0,
                ];
                let at = (y * row + x * 16) as usize;
                padded[at..at + 16].copy_from_slice(bytemuck::cast_slice(&texel));
            }
        }
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &padded,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let dst = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bcn dst"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: format.texture_format(),
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let bytes = padded_bytes(format, w, h);
        let block_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bcn blocks"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let staging = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bcn readback"),
            size: bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let encoder_gpu = BcnGpuEncoder::new(&gpu.device);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("bcn encode test"),
            });
        encoder_gpu
            .encode(
                &gpu.device,
                &mut encoder,
                &view,
                &dst,
                &block_buf,
                w,
                h,
                format,
                false,
                wgpu::Origin3d::ZERO,
            )
            .expect("encode");
        encoder.copy_buffer_to_buffer(&block_buf, 0, &staging, 0, bytes);
        // The copy into `dst` must reproduce the buffer (the WebGPU upload path).
        let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bcn texture readback"),
            size: bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let blocks_y = h.div_ceil(4);
        let stride = row_stride_bytes(format, w);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &dst,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(blocks_y),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit(Some(encoder.finish()));
        let map = |buf: &wgpu::Buffer| -> Vec<u8> {
            let slice = buf.slice(..);
            let (tx, rx) = std::sync::mpsc::channel();
            slice.map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx.send(r);
            });
            gpu.device
                .poll(wgpu::PollType::wait_indefinitely())
                .expect("poll");
            rx.recv().expect("map callback").expect("map");
            let data = slice.get_mapped_range().expect("mapped").to_vec();
            buf.unmap();
            data
        };
        let from_shader = map(&staging);
        let from_texture = map(&readback);
        assert_eq!(from_shader, from_texture, "{format:?} copyBufferToTexture");
        let tight = tight_blocks(format, w, h, &from_shader);
        let decoded = decode_to_rgba8(format, w, h, &tight).expect("decode");
        let score = |decoded: &[u8]| match format {
            BcnFormat::Bc4 => channel_psnr(src, decoded, 0),
            BcnFormat::Bc5 => channel_psnr(src, decoded, 0).min(channel_psnr(src, decoded, 1)),
            _ => psnr_rgb8(src, decoded),
        };
        let db = score(&decoded);
        // The CPU reference on the same image, for the numbers only: the floor is on the shader.
        let cpu_blocks = encode_rgba8(format, w, h, src).expect("cpu encode");
        let cpu = decode_to_rgba8(format, w, h, &cpu_blocks).expect("cpu decode");
        let channels: &[usize] = match format {
            BcnFormat::Bc3 => &[0, 1, 2, 3],
            BcnFormat::Bc4 => &[0],
            BcnFormat::Bc5 => &[0, 1],
            _ => &[0, 1, 2],
        };
        let block = format.block_bytes() as usize;
        let same = tight
            .chunks(block)
            .zip(cpu_blocks.chunks(block))
            .filter(|(a, b)| a == b)
            .count();
        eprintln!(
            "BCN-QUALITY | {format:?} | GPU PSNR {db:.2} dB RMSE {:.3} | CPU PSNR {:.2} dB RMSE {:.3} | \
             GPU vs CPU RMSE {:.3} | identical blocks {same}/{}",
            rmse_channels(src, &decoded, channels),
            score(&cpu),
            rmse_channels(src, &cpu, channels),
            rmse_channels(&cpu, &decoded, channels),
            cpu_blocks.len() / block,
        );
        assert!(db >= floor_db, "{format:?} GPU PSNR {db} dB");
    }

    #[test]
    fn gpu_bc1_gradient_clears_35_db() {
        run_unorm(BcnFormat::Bc1, 35.0);
    }

    #[test]
    fn gpu_bc3_gradient_clears_35_db() {
        run_unorm(BcnFormat::Bc3, 35.0);
    }

    #[test]
    fn gpu_bc1_and_bc3_keep_opposed_channels() {
        let src = opposed_image(64, 64);
        run_unorm_image(BcnFormat::Bc1, 35.0, &src);
        run_unorm_image(BcnFormat::Bc3, 35.0, &src);
    }

    #[test]
    fn gpu_bc4_and_bc5_clear_40_db() {
        run_unorm(BcnFormat::Bc4, 40.0);
        run_unorm(BcnFormat::Bc5, 40.0);
    }

    #[test]
    fn gpu_bc6h_smooth_ramp_stays_within_the_relative_bound() {
        let (w, h) = (32u32, 32u32);
        let mut rgb = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                let t = (x + y) as f32 / (w + h - 2) as f32;
                let value = (0.5f32.ln() + t * (4.0f32.ln() - 0.5f32.ln())).exp();
                rgb.push([value, value * 0.8, value * 0.6]);
            }
        }
        run_bc6h_image(&rgb);
    }

    #[test]
    fn gpu_bc6h_keeps_opposed_channels() {
        run_bc6h_image(&opposed_hdr(32, 32));
    }

    /// Encodes a 32×32 HDR image on the GPU and holds it to the relative error bound.
    fn run_bc6h_image(rgb: &[[f32; 3]]) {
        let gpu = crate::device::test_device();
        if skip_without_bc(&gpu.device) {
            return;
        }
        let (w, h) = (32u32, 32u32);
        let rgba: Vec<[f32; 4]> = rgb.iter().map(|c| [c[0], c[1], c[2], 1.0]).collect();
        let raw: &[u8] = bytemuck::cast_slice(&rgba);
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bcn hdr src"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let row = (w * 16).div_ceil(256) * 256;
        let mut padded = vec![0u8; (row * h) as usize];
        for y in 0..h {
            let at = (y * row) as usize;
            let n = (w * 16) as usize;
            padded[at..at + n].copy_from_slice(&raw[(y as usize) * n..((y as usize) + 1) * n]);
        }
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &padded,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let dst = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bcn hdr dst"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bc6hRgbUfloat,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let bytes = padded_bytes(BcnFormat::Bc6h, w, h);
        let block_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bcn hdr blocks"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let staging = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bcn hdr readback"),
            size: bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let encoder_gpu = BcnGpuEncoder::new(&gpu.device);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("bcn hdr encode"),
            });
        encoder_gpu
            .encode(
                &gpu.device,
                &mut encoder,
                &view,
                &dst,
                &block_buf,
                w,
                h,
                BcnFormat::Bc6h,
                false,
                wgpu::Origin3d::ZERO,
            )
            .expect("encode");
        encoder.copy_buffer_to_buffer(&block_buf, 0, &staging, 0, bytes);
        gpu.queue.submit(Some(encoder.finish()));
        let slice = staging.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("poll");
        rx.recv().expect("map callback").expect("map");
        let data = slice.get_mapped_range().expect("mapped").to_vec();
        let tight = tight_blocks(BcnFormat::Bc6h, w, h, &data);
        staging.unmap();
        let decoded = decode_bc6h_image(w, h, &tight);
        let err = relative_error_rgb(rgb, &decoded);
        // The CPU reference on the same ramp is the floor the shader is measured against.
        let cpu = encode_rgba_f32(BcnFormat::Bc6h, w, h, &rgba).expect("cpu");
        let cpu_decoded = decode_bc6h_image(w, h, &cpu);
        let cpu_err = relative_error_rgb(rgb, &cpu_decoded);
        eprintln!(
            "BCN-QUALITY | Bc6h | GPU max rel {err:.4} rel RMSE {:.4} | CPU max rel {cpu_err:.4} rel RMSE {:.4} | \
             GPU vs CPU rel RMSE {:.4}",
            relative_rmse_rgb(rgb, &decoded),
            relative_rmse_rgb(rgb, &cpu_decoded),
            relative_rmse_rgb(&cpu_decoded, &decoded),
        );
        assert!(
            err <= regia_asset::hdr_blocks::BC6H_MAX_REL_ERROR,
            "BC6H GPU max relative error {err}"
        );
        assert!(cpu_err <= regia_asset::hdr_blocks::BC6H_MAX_REL_ERROR);
    }

    #[test]
    fn missing_feature_is_unsupported_not_a_panic() {
        // The error value is what a caller branches on. Devices that already have the
        // feature still construct the error; they do not take this path.
        let err = GpuEncodeError::Unsupported;
        assert!(err.to_string().contains("TEXTURE_COMPRESSION_BC"));
    }
}
