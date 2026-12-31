// SPDX-License-Identifier: MPL-2.0
//! Runtime block compression of RGBA textures to BC1, BC3, BC4, BC5 and BC6H (ADR-16665).
//!
//! The CPU encoders are the reference. The compute shader
//! `shaders/bcn_encode.wgsl` writes the same layouts into a storage buffer so a later
//! `copy_buffer_to_texture` can fill a BC texture. BC formats are not storage textures.
//! A device without `TEXTURE_COMPRESSION_BC` is reported and left on the caller's
//! uncompressed path; nothing here panics for a missing feature.
//!
//! Algorithms follow the Khronos Data Format Specification (S3TC, RGTC, BPTC) and the
//! endpoint-inset idea in van Waveren's real-time DXT note. Citations are in
//! `docs/provenance.md`. No encoder source from another project is copied.

mod cpu;
mod gpu;

pub use cpu::{
    BcnFormat, EncodeError, channel_psnr, encode_rgba_f32, encode_rgba8, psnr_rgb8, relative_error_rgb,
    row_stride_bytes,
};
pub(crate) use gpu::contract_rows;
pub use gpu::{BcnGpuEncoder, GpuEncodeError, PreparedEncode, padded_bytes};

/// `true` when `features` includes [`wgpu::Features::TEXTURE_COMPRESSION_BC`].
#[must_use]
pub fn device_supports_bc(features: wgpu::Features) -> bool {
    features.contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
}
