// SPDX-License-Identifier: MPL-2.0
//! The needs `regia_vfx::coverage` declares are the ones the GPU context has (ADR-16019): a device
//! opened with exactly those limits builds it without a validation error.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_render::{RenderCapabilities, RenderDevice};
use regia_vfx::coverage::{
    SIM_STORAGE_BUFFERS, VfxDeviceOffer, WORKGROUP_BYTES, WORKGROUP_THREADS, largest_buffer_bytes, shortfalls,
};
use regia_vfx::{VfxGpu, VfxProfile};

#[test]
fn a_device_with_exactly_the_declared_limits_builds_the_gpu_context() {
    let profile = VfxProfile::default();
    let largest = largest_buffer_bytes(&profile);
    let full = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let limits = wgpu::Limits {
        max_storage_buffers_per_shader_stage: SIM_STORAGE_BUFFERS,
        max_storage_buffer_binding_size: largest,
        max_buffer_size: largest,
        max_compute_invocations_per_workgroup: WORKGROUP_THREADS,
        max_compute_workgroup_size_x: WORKGROUP_THREADS,
        max_compute_workgroup_storage_size: WORKGROUP_BYTES,
        ..full.adapter.limits()
    };
    let (device, queue) = regia_core::tasks::block_on(full.adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: limits,
        ..Default::default()
    }))
    .expect("a device with the declared limits");
    let capabilities = RenderCapabilities::from_adapter(&full.adapter, &device);
    let device = RenderDevice::from_parts(
        full.instance.clone(),
        full.adapter.clone(),
        device,
        queue,
        capabilities,
    );
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let offer = VfxDeviceOffer::of(&device, &[format]);
    assert_eq!(shortfalls(&profile, &offer), Vec::new());

    let scope = device.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let gpu = VfxGpu::new(&device, profile);
    let error = regia_core::tasks::block_on(scope.pop());
    assert!(error.is_none(), "validation error: {error:?}");
    assert!(gpu.is_ok(), "{:?}", gpu.err());
}
