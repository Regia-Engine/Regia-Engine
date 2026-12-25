// SPDX-License-Identifier: MPL-2.0
//! Paired software-Vulkan evidence of rule weights through the existing terrain paint path.
use regia_render::RenderDevice;
use regia_terrain::gpu::{TerrainCamera, TerrainFrame, TerrainGpu, TimeOfDay, render_offscreen};
use regia_terrain::rules::{RuleInputs, TerrainRuleSet, bake_layers};
use regia_terrain::{CdlodConfig, LayerDesc, MinMaxPyramid, TerrainLayers, TerrainMap, select_nodes};
#[test]
fn baked_rule_recipe_changes_the_rendered_layer_and_clear_restores_the_base() {
    let device = RenderDevice::shared_headless().expect("software Vulkan");
    let map = TerrainMap::from_heights(33, 33, vec![0.0; 1089], 32.0, 8.0, 0.0).expect("terrain");
    let layers = TerrainLayers {
        layers: vec![
            LayerDesc::ground(),
            LayerDesc {
                name: "rule rock".into(),
                slope_min: 1.0,
                slope_max: 1.5,
                ..LayerDesc::ground()
            },
        ],
        ..Default::default()
    };
    let recipe=TerrainRuleSet::from_ron(r#"(version:1,seed:42,fallback_layer:0,layers:[(name:"flat rock",target_layer:1,ranges:[(input:Slope,min:0.0,max:0.1,falloff:0.0)])],scatter:[])"#).expect("recipe");
    let baked = bake_layers(&map, &recipe, 2, RuleInputs::default()).expect("bake");
    let config = CdlodConfig::with_grid_size(16);
    let camera = TerrainCamera {
        position: [0.0, 10.0, 1.0],
        target: [0.0, 0.0, 0.0],
        fov_y_radians: 0.6,
        aspect: 1.0,
        near: 0.1,
        far: 100.0,
    };
    let nodes = select_nodes(
        &map,
        &MinMaxPyramid::build(&map, 2).expect("pyramid"),
        &config,
        2,
        [0.0, 1.0],
        None,
    );
    let mut frame = TerrainFrame::from_camera(&camera, &TimeOfDay::default(), 0.0, 0.0);
    frame.debug_view = 4;
    let mut gpu = TerrainGpu::new(&device, &map, &layers, &config, 2, None, None).expect("terrain GPU");
    let sample = |gpu: &mut TerrainGpu| {
        render_offscreen(gpu, &device, &frame, &nodes, 32, 32, [0.0; 4]).expect("image")
    };
    let base = sample(&mut gpu);
    gpu.set_painted_weights(Some(&baked.weights))
        .expect("upload rule weights");
    let baked_image = sample(&mut gpu);
    let center = (16 * 32 + 16) * 4;
    assert!(base[center] > 240 && base[center + 1] < 10, "base selects ground");
    assert!(
        baked_image[center] < 10 && baked_image[center + 1] > 240,
        "rule selects rock despite procedural bands"
    );
    assert_ne!(base, baked_image);
    gpu.set_painted_weights(None).expect("clear");
    assert_eq!(sample(&mut gpu), base, "clear restores exact procedural bytes");
    if let Some(directory) = std::env::var_os("REGIA_RULE_ARTIFACT_DIR") {
        let directory = std::path::Path::new(&directory);
        std::fs::create_dir_all(directory).expect("artifact directory");
        for (name, pixels) in [("rules-base.png", base), ("rules-baked.png", baked_image)] {
            let mut data = Vec::new();
            let mut encoder = png::Encoder::new(&mut data, 32, 32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .expect("PNG header")
                .write_image_data(&pixels)
                .expect("PNG pixels");
            let tmp = directory.join(format!("{name}.tmp"));
            std::fs::write(&tmp, data).expect("write artifact");
            std::fs::rename(tmp, directory.join(name)).expect("publish artifact");
        }
    }
}
