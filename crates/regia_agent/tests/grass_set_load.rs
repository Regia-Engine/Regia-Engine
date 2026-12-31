// SPDX-License-Identifier: MPL-2.0
//! `terrain.load_grass_set` and `terrain.grass_set` through the dispatcher, against a grass layer
//! that renders frames: a valid document changes the classes `terrain.grass` reports, and an
//! invalid one leaves the picture and the report as they were and lists every error.

use regia_agent::{AgentPlugin, LocalReply, call_local};
use regia_app::prelude::*;
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabScene, PostSettings, RenderDevice,
    RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::{
    CdlodConfig, GrassLayer, GrassMask, GrassMaskInputs, GrassQuality, GrassRequest, GrassSet, TerrainLayers,
    TerrainMap, TerrainSharedDraw,
};
use serde_json::{Value, json};

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, Some("grass-set-test")) {
        LocalReply::Done(Ok(value)) => value,
        other => panic!("{method}: {other:?}"),
    }
}

/// A flat 64 m field with one material layer under the winter grass set.
struct Field {
    app: App,
    device: RenderDevice,
    renderer: FrameRenderer,
}

impl Field {
    fn new() -> Self {
        let device = RenderDevice::headless().unwrap_or_else(|err| panic!("no GPU: {err}"));
        let map = TerrainMap::from_heights(33, 33, vec![0.0; 33 * 33], 64.0, 1.0, 0.0).expect("map");
        let layers = TerrainLayers::from_ron(
            r#"TerrainLayers(version: 1, wetness_default: 0.0, layers: [
                LayerDesc(name: "ground", albedo: (0.20, 0.16, 0.11), roughness: 0.92, tiling: 2.0,
                    slope_min: 0.0, slope_max: 1.6, altitude_min: -1000.0, altitude_max: 5000.0,
                    blend_sharpness: 0.15, triplanar: false),
            ])"#,
        )
        .expect("layers");
        let set = GrassSet::winter();
        let mask = GrassMask::build(
            &set,
            &GrassMaskInputs {
                layers: Some(&layers),
                texel_m: 1.0,
                ..GrassMaskInputs::new(&map)
            },
        )
        .expect("mask");
        let layer = GrassLayer::new(&device.device, &device.queue, set, mask).expect("grass layer");
        let handle = layer.handle();
        handle.set_request(GrassRequest {
            quality: Some(GrassQuality::High),
            ..GrassRequest::default()
        });
        let mut draw =
            TerrainSharedDraw::new(&device, map, &layers, CdlodConfig::default(), 4).expect("terrain");
        draw.set_grass(Some(layer));
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));

        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AgentPlugin));
        app.insert_resource(handle);
        Self {
            app,
            device,
            renderer,
        }
    }

    /// A frame without the effects that carry history from earlier frames, so an unchanged field
    /// draws the same bytes again.
    fn frame(&mut self) -> Vec<u8> {
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 14.0,
            bloom: false,
            taa: false,
            ..PostSettings::default()
        };
        let lab = LabScene {
            width: 160,
            height: 90,
            eye: [0.0, 1.2, 12.0],
            target: [0.0, 0.2, 0.0],
            fov_y: 0.9,
            near: 0.05,
            far: 500.0,
            depth_prepass: true,
            directional_shadows: true,
            ibl: true,
            exposure_ev: 14.0,
            ambient_lux: 9_000.0,
            double_sided: false,
            post: Some(post.clone()),
            directional: DirectionalLightUniform::new([0.4, -0.7, -0.6], [1.0, 0.95, 0.9], 60_000.0),
            local_lights: Vec::new(),
            materials: Vec::new(),
            meshes: Vec::new(),
        };
        let mut quality =
            FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
        quality.taau = false;
        quality.render_scale_permille = 1000;
        let mut scene = lab.as_frame_scene_with_quality(quality);
        scene.post = Some(&post);
        self.renderer
            .render_camera_window(&self.device, &scene, [0, 0, 160, 90])
            .unwrap_or_else(|err| panic!("frame: {err}"))
            .pixels
    }
}

#[test]
fn a_valid_set_changes_the_classes_and_an_invalid_one_changes_nothing() {
    let mut field = Field::new();
    let _ = field.frame();
    let winter = field.frame();
    let before = call(&mut field.app, "terrain.grass", json!({}));
    assert_eq!(before["report"]["classes"], json!(["dead_grass"]), "{before}");

    // Four mistakes in two classes, one of them the layer the terrain lacks.
    let bad = r#"GrassSet(version: 1, classes: [
        GrassClass(name: "reed", density: -4.0, blades: 99),
        GrassClass(name: "reed", layers: [GrassLayerRule(layer: 7)]),
    ])"#;
    let refused = call(&mut field.app, "terrain.load_grass_set", json!({ "ron": bad }));
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["queued"], false, "{refused}");
    assert_eq!(refused["error_count"], 4, "{refused}");
    let listed = refused["errors"].to_string();
    for part in ["density", "blades", "reed", "layer 7"] {
        assert!(listed.contains(part), "{part} in {listed}");
    }
    assert!(field.frame() == winter, "an invalid set changed the frame");
    let after = call(&mut field.app, "terrain.grass", json!({}));
    for key in ["classes", "mask_generation", "candidates"] {
        assert_eq!(after["report"][key], before["report"][key], "{key}");
    }

    let good = r#"GrassSet(version: 1, classes: [
        GrassClass(name: "reed", density: 6.0, blade_height: (0.7, 1.1)),
        GrassClass(name: "moss", density: 18.0, blade_height: (0.06, 0.12)),
    ])"#;
    let dry = call(
        &mut field.app,
        "terrain.load_grass_set",
        json!({ "ron": good, "dry_run": true }),
    );
    assert_eq!(
        (&dry["ok"], &dry["queued"]),
        (&json!(true), &json!(false)),
        "{dry}"
    );
    assert!(field.frame() == winter, "a dry run changed the frame");

    let loaded = call(&mut field.app, "terrain.load_grass_set", json!({ "ron": good }));
    assert_eq!(loaded["classes"], json!(["reed", "moss"]), "{loaded}");
    let queued = call(&mut field.app, "terrain.grass_set", json!({}));
    assert_eq!(queued["pending"], json!(["reed", "moss"]), "{queued}");
    assert_eq!(queued["classes"], json!(["dead_grass"]), "{queued}");
    assert!(field.frame() != winter, "the loaded set draws on the next frame");
    let report = call(&mut field.app, "terrain.grass", json!({}));
    assert_eq!(report["report"]["classes"], json!(["reed", "moss"]), "{report}");

    // The text read back loads again and names the same set.
    let read = call(&mut field.app, "terrain.grass_set", json!({}));
    assert_eq!(read["pending"], Value::Null, "{read}");
    assert_eq!(read["sets_loaded"], 1, "{read}");
    assert_eq!(read["last_error"], Value::Null, "{read}");
    let again = call(
        &mut field.app,
        "terrain.load_grass_set",
        json!({ "ron": read["ron"], "dry_run": true }),
    );
    assert_eq!(again["classes"], json!(["reed", "moss"]), "{again}");
}
