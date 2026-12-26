// SPDX-License-Identifier: MPL-2.0
//! Every queue submit while the app is suspended is counted, not only the frame path's (spec 140
//! § 4 rule 1). The gate is process-wide, so this file holds one test: another one in the same
//! process would be counted too.

use regia_render::RenderDevice;

fn copy(device: &wgpu::Device) -> wgpu::CommandBuffer {
    let buffer = |usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("one_off_copy"),
            size: 16,
            usage,
            mapped_at_creation: false,
        })
    };
    let from = buffer(wgpu::BufferUsages::COPY_SRC);
    let to = buffer(wgpu::BufferUsages::COPY_DST);
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_buffer_to_buffer(&from, 0, &to, 0, 16);
    encoder.finish()
}

#[test]
fn kib_ios_lifecycle_platform_one_off_submits_while_suspended_are_counted() {
    let render = RenderDevice::headless().expect("headless device (lavapipe)");
    let (device, queue) = (&render.device, &render.queue);
    let before = regia_platform::submits_while_suspended();
    queue.submit([copy(device)]);
    assert_eq!(
        regia_platform::submits_while_suspended(),
        before,
        "a submit while running is not a violation"
    );

    // A bake or a readback submits straight to the wgpu queue, past the renderer's frame path.
    regia_platform::set_gpu_suspended(true);
    queue.submit([copy(device)]);
    let one_off = regia_platform::submits_while_suspended() - before;
    queue.submit([copy(device), copy(device)]);
    let two_calls = regia_platform::submits_while_suspended() - before;
    regia_platform::set_gpu_suspended(false);
    queue.submit([copy(device)]);
    let after_resume = regia_platform::submits_while_suspended() - before;

    assert_eq!(one_off, 1, "a one-off submit while suspended is counted");
    assert_eq!(two_calls, 2, "one count per submit call, not per command buffer");
    assert_eq!(after_resume, 2, "a submit after the resume is not");
}
