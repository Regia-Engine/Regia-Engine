// SPDX-License-Identifier: MPL-2.0
//! A texture over the readback cap (256 MiB of pixels) is refused before a readback buffer is
//! made, and the device still serves the next capture.

use regia_render::RenderDevice;
use regia_render::screenshot::{self, ReadbackBuffers};

#[test]
fn an_oversized_readback_is_refused_and_the_next_one_works() {
    let device = RenderDevice::headless()
        .unwrap_or_else(|err| panic!("the readback needs a GPU (lavapipe is one): {err}"));
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let texture = |width, height| {
        device.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("capture source"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    };
    // One row over 256 MiB at 4 bytes per pixel.
    let (width, height) = (16_384, 4_097);
    assert!(
        device.device.limits().max_texture_dimension_2d >= width,
        "the adapter allows textures {width} pixels wide"
    );
    let mut buffers = ReadbackBuffers::new();
    let refused = screenshot::read_texture_rgba(&device, &texture(width, height), format, &mut buffers);
    let error = refused
        .expect_err("a readback over the cap is refused")
        .to_string();
    assert!(error.contains("16384 x 4097"), "{error}");

    let image = screenshot::read_texture_rgba(&device, &texture(16, 16), format, &mut buffers)
        .expect("a small capture still works");
    assert_eq!((image.width, image.height), (16, 16));
}
