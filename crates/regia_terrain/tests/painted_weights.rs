// SPDX-License-Identifier: MPL-2.0
//! Authored weights replace procedural coverage on both GPU material paths (ADR-11347).
//! Pixel assertions use debug weights and CPU blend references; no golden images.

use regia_render::RenderDevice;
use regia_terrain::gpu::{TerrainCamera, TerrainFrame, TerrainGpu, TimeOfDay, render_offscreen};
use regia_terrain::{
    CdlodConfig, LayerDesc, LayerTextures, LayerWeightMap, MinMaxPyramid, Rgba8Image, TerrainLayers,
    TerrainMap, TerrainMaterial, select_nodes,
};

#[test]
fn parity_15_p236_authored_coverage_overrides_bands_on_both_gpu_paths() {
    let device = RenderDevice::shared_headless().expect("headless adapter");
    let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 64.0, 8.0, 0.0).expect("map");
    let layers = TerrainLayers {
        layers: vec![
            LayerDesc {
                albedo: [1.0, 0.0, 0.0],
                ..LayerDesc::ground()
            },
            LayerDesc {
                name: "painted".into(),
                albedo: [0.0, 1.0, 0.0],
                slope_min: 1.0,
                slope_max: 1.5,
                ..LayerDesc::ground()
            },
        ],
        ..Default::default()
    };
    let config = CdlodConfig::with_grid_size(16);
    let camera = TerrainCamera {
        position: [0.0, 20.0, 1.0],
        target: [0.0, 0.0, 0.0],
        fov_y_radians: 0.6,
        aspect: 1.0,
        near: 0.1,
        far: 100.0,
    };
    let selection = select_nodes(
        &map,
        &MinMaxPyramid::build(&map, 2).expect("pyramid"),
        &config,
        2,
        [0.0, 1.0],
        None,
    );
    let mut frame = TerrainFrame::from_camera(&camera, &TimeOfDay::default(), 0.0, 0.0);
    frame.debug_view = 4;
    let mut gpu = TerrainGpu::new(&device, &map, &layers, &config, 2, None, None).expect("gpu");
    let sample = |gpu: &mut TerrainGpu| {
        let pixels = render_offscreen(gpu, &device, &frame, &selection, 32, 32, [0.0; 4]).expect("render");
        let offset = (16 * 32 + 16) * 4;
        [pixels[offset], pixels[offset + 1], pixels[offset + 2]]
    };
    for photoreal in [false, true] {
        if photoreal {
            let textures = || LayerTextures {
                albedo: Rgba8Image::solid(4, 4, [255; 4]),
                normal: Rgba8Image::neutral_normal(4),
                height: Rgba8Image::neutral_height(4),
                orm: Rgba8Image::solid(4, 4, [255, 255, 0, 255]),
                use_orm: false,
            };
            gpu.set_material(
                &TerrainMaterial {
                    layers: vec![Some(textures()), Some(textures())],
                    macro_set: None,
                    params: Default::default(),
                },
                &[],
            )
            .expect("photoreal material");
        }
        gpu.set_painted_weights(None).expect("clear");
        let procedural = sample(&mut gpu);
        assert!(
            procedural[0] > 240 && procedural[1] < 10,
            "base: {procedural:?}, photoreal={photoreal}"
        );
        let mut paint = LayerWeightMap::new(1, 1, 2).expect("paint");
        gpu.set_painted_weights(Some(&paint)).expect("blank");
        assert_eq!(sample(&mut gpu), procedural, "blank preserves procedural");
        for amount in [64, 128, 255] {
            paint.set(1, 0, 0, amount);
            gpu.set_painted_weights(Some(&paint)).expect("paint");
            let pixel = sample(&mut gpu);
            let expected = layers.blend_painted(0.0, 0.0, &[0.0, f32::from(amount) / 255.0]);
            // The target encodes linear debug weights as sRGB bytes. The existing
            // photoreal 0.03 layer cutoff shifts a quarter-weight by about 0.016;
            // the bound includes that shading refinement and byte quantization.
            let linear = |byte: u8| {
                let s = f32::from(byte) / 255.0;
                if s <= 0.04045 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            for (&byte, &weight) in pixel.iter().zip(&expected) {
                assert!(
                    (linear(byte) - weight).abs() < 0.02,
                    "coverage {amount}, photoreal={photoreal}, pixel={pixel:?}, expected={expected:?}"
                );
            }
        }
        paint.set(0, 0, 0, 255);
        gpu.set_painted_weights(Some(&paint)).expect("overfull paint");
        let overfull = sample(&mut gpu);
        assert!(
            overfull[0].abs_diff(overfull[1]) <= 1,
            "overfull channels normalize equally: {overfull:?}"
        );
        let oversized = LayerWeightMap::new(device.device.limits().max_texture_dimension_2d + 1, 1, 1)
            .expect("valid CPU shape above GPU limit");
        assert!(
            gpu.set_painted_weights(Some(&oversized)).is_err(),
            "oversized upload is refused"
        );
        assert_eq!(
            sample(&mut gpu),
            overfull,
            "a refused upload preserves the prior material"
        );
        gpu.set_painted_weights(None).expect("remove");
        assert_eq!(sample(&mut gpu), procedural, "removing restores procedural");
        let cooked = Rgba8Image::solid(1, 1, [0, 255, 0, 0]);
        let zero = Rgba8Image::solid(1, 1, [0; 4]);
        gpu.set_splat_weights(Some([&cooked, &zero]))
            .expect("cooked packs");
        assert_eq!(sample(&mut gpu), procedural, "cooked packs still multiply bands");
    }
}

#[test]
fn parity_15_p236_painted_samples_align_with_heightfield_endpoints() {
    let device = RenderDevice::shared_headless().expect("headless adapter");
    let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 64.0, 8.0, 0.0).expect("map");
    let layers = TerrainLayers {
        layers: vec![
            LayerDesc::ground(),
            LayerDesc {
                name: "rock".into(),
                slope_min: 1.0,
                slope_max: 1.5,
                ..LayerDesc::ground()
            },
        ],
        ..Default::default()
    };
    let config = CdlodConfig::with_grid_size(16);
    let camera = TerrainCamera {
        position: [-16.0, 20.0, 0.0],
        target: [-16.0, 0.0, 0.0],
        fov_y_radians: 0.6,
        aspect: 1.0,
        near: 0.1,
        far: 100.0,
    };
    let selection = select_nodes(
        &map,
        &MinMaxPyramid::build(&map, 2).expect("pyramid"),
        &config,
        2,
        [-16.0, 0.0],
        None,
    );
    let mut frame = TerrainFrame::from_camera(&camera, &TimeOfDay::default(), 0.0, 0.0);
    frame.debug_view = 4;
    let mut gpu = TerrainGpu::new(&device, &map, &layers, &config, 2, None, None).expect("gpu");
    // A non-square grid includes both endpoints. At x=-16, halfway between
    // the left edge (-32) and the center (0), coverage must be one half.
    let mut paint = LayerWeightMap::new(3, 2, 2).expect("paint");
    paint.set(1, 1, 0, 255);
    paint.set(1, 1, 1, 255);
    gpu.set_painted_weights(Some(&paint)).expect("upload");
    let pixels = render_offscreen(&mut gpu, &device, &frame, &selection, 32, 32, [0.0; 4]).expect("render");
    let green = f32::from(pixels[(16 * 32 + 16) * 4 + 1]) / 255.0;
    let linear_green = ((green + 0.055) / 1.055).powf(2.4);
    assert!(
        (linear_green - 0.5).abs() < 0.03,
        "endpoint-aligned half coverage, allowing the center pixel's world footprint: {linear_green}"
    );
}
