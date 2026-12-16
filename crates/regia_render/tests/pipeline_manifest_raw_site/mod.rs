// SPDX-License-Identifier: MPL-2.0
//! A raw-device pipeline creation in its own source file.
//!
//! The pipeline manifest pairs a descriptor with a pending `cache_for` creation only when both come
//! from the same source file, so a raw creation that a later uncached site must not absorb lives here,
//! apart from the test that makes the uncached creation.

/// This file's path as `file!()` and the manifest's site strings spell it.
pub const FILE: &str = file!();

/// Creates a compute pipeline from `module`'s `main` on the raw device after noting the creation
/// site through `cache_for`, so the manifest sees the site but never the descriptor.
pub fn create_raw_compute(device: &wgpu::Device, module: &wgpu::ShaderModule) -> wgpu::ComputePipeline {
    let cache = regia_render::pipeline_cache::cache_for(device);
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("manifest raw site probe"),
        layout: None,
        module,
        entry_point: Some("main"),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: cache.as_deref(),
    })
}
