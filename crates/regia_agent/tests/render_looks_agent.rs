// SPDX-License-Identifier: MPL-2.0
//! Look edits through the real dispatcher and offscreen capture, in fixed app steps.
//! Controlled before/after/restored comparisons need no reference golden images.

use std::sync::Arc;

use regia::prelude::*;
use regia_agent::{LocalReply, call_local};
use regia_core::math::Vec3;
use regia_render::{
    ALPHA_BLEND, AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, Environment, LabVertex, MeshRenderer,
    PointLight, PostSettings, RenderPlugin, RenderProfilePreset, RenderSettings, SpotLight,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

fn call(app: &mut App, method: &str, params: Value) -> Value {
    let reply = call_local(app.world_mut(), method, params, Some("render-looks-test"));
    let pending = match reply {
        LocalReply::Done(value) => return value.expect("dispatcher response"),
        LocalReply::Pending(pending) => pending,
    };
    for _ in 0..=3 {
        if let Ok(response) = pending.try_recv() {
            assert!(response.error.is_none(), "{method}: {:?}", response.error);
            return response.result.expect("result");
        }
        app.update();
    }
    panic!("{method} did not answer within fixed app steps");
}

fn screenshot(app: &mut App) -> String {
    let image = call(
        app,
        "seeing.screenshot",
        json!({ "target": "offscreen", "width": 48, "height": 48 }),
    );
    assert_eq!(image["width"], 48);
    assert_eq!(image["height"], 48);
    image["png_base64"].as_str().expect("PNG").to_owned()
}

fn at(z: f32) -> (Transform, GlobalTransform) {
    let transform = Transform::from_translation(Vec3::new(0.0, 0.0, z));
    (transform, GlobalTransform(transform.compute_affine()))
}

fn step(app: &mut App) {
    call(app, "play.step", json!({ "frames": 1 }));
}

#[test]
fn authored_looks_reach_offscreen_agent_captures() {
    let project = regia_test_utils::TempDir::new("agent-render-looks");
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        regia_agent::AgentPlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.path().to_owned()),
    });
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    settings.profile.physical_atmosphere = false;
    settings.profile.volumetric_clouds = false;
    settings.profile.volumetric_fog = false;
    app.insert_resource(settings).insert_resource(Environment {
        ibl: false,
        ambient_lux: 0.0,
        double_sided: true,
    });
    app.world_mut().spawn((
        at(5.0),
        Camera {
            exposure_ev: Some(0.0),
            fov_y: 0.8,
            clear: ClearMode::Color([0.01, 0.01, 0.01, 1.0]),
            ..Camera::default()
        },
    ));
    let mesh = Arc::new(CpuMesh {
        vertices: [
            ([-2.0, -2.0, 0.0], [0.0, 1.0]),
            ([2.0, -2.0, 0.0], [1.0, 1.0]),
            ([2.0, 2.0, 0.0], [1.0, 0.0]),
            ([-2.0, 2.0, 0.0], [0.0, 0.0]),
        ]
        .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], uv))
        .to_vec(),
        indices: vec![0, 1, 2, 0, 2, 3],
    });
    let red = app
        .world_mut()
        .spawn((
            at(1.0),
            MeshRenderer::new(
                Arc::clone(&mesh),
                Arc::new(CpuMaterial {
                    base_color: [1.0, 0.0, 0.0, 0.6],
                    unlit: true,
                    fog: false,
                    alpha_mode: ALPHA_BLEND,
                    ..CpuMaterial::default()
                }),
            ),
        ))
        .id();
    let green = app
        .world_mut()
        .spawn((
            at(0.0),
            MeshRenderer::new(
                Arc::clone(&mesh),
                Arc::new(CpuMaterial {
                    base_color: [0.0, 1.0, 0.0, 0.6],
                    unlit: true,
                    fog: false,
                    alpha_mode: ALPHA_BLEND,
                    ..CpuMaterial::default()
                }),
            ),
        ))
        .id();
    app.finish_plugins();
    app.update();
    call(&mut app, "play.pause", json!({}));
    let condition = json!({ "resource": "Time", "path": "paused", "op": "eq", "value": true });
    assert_eq!(
        call(&mut app, "play.wait_until", json!({ "condition": condition }))["satisfied"],
        true
    );
    assert_eq!(
        call(
            &mut app,
            "play.expect",
            json!({ "assertions": [
        { "name": "fixed capture state", "condition": condition }
    ] })
        )["pass"],
        true
    );

    let plain = screenshot(&mut app);
    call(
        &mut app,
        "render.set_looks",
        json!({ "entity": red.to_bits(), "sort_bias": -1 }),
    );
    step(&mut app);
    assert_eq!(
        call(&mut app, "render.looks", json!({ "entity": red.to_bits() }))["sort_bias"],
        -1
    );
    assert_ne!(
        plain,
        screenshot(&mut app),
        "agent blend order must reach capture"
    );
    call(
        &mut app,
        "render.set_looks",
        json!({ "entity": red.to_bits(), "sort_bias": 0 }),
    );
    step(&mut app);
    assert_eq!(plain, screenshot(&mut app), "clearing restores depth order");

    // Isolate light edits on the same device and renderer, with one white opaque receiver.
    app.world_mut().despawn(green);
    app.world_mut().entity_mut(red).insert((
        at(0.0),
        MeshRenderer::new(
            mesh,
            Arc::new(CpuMaterial {
                base_color: [1.0; 4],
                roughness: 0.45,
                fog: false,
                ..CpuMaterial::default()
            }),
        ),
    ));
    let spot = app
        .world_mut()
        .spawn((
            at(3.0),
            SpotLight {
                intensity: 4.0,
                cast_shadows: false,
                inner_angle: 0.1,
                outer_angle: 0.8,
                range: 100.0,
                ..SpotLight::default()
            },
        ))
        .id();
    step(&mut app);
    let physical_spot = screenshot(&mut app);
    call(
        &mut app,
        "render.set_looks",
        json!({ "entity": spot.to_bits(), "spot_lobes": {
        "diffuse_color": [1, 0, 0], "specular_color": [0, 0, 1], "cone_falloff": 4
    } }),
    );
    step(&mut app);
    assert_ne!(
        physical_spot,
        screenshot(&mut app),
        "agent spot lobes must reach capture"
    );
    call(
        &mut app,
        "render.set_looks",
        json!({ "entity": spot.to_bits(), "spot_lobes": null }),
    );
    step(&mut app);
    assert_eq!(physical_spot, screenshot(&mut app));
    app.world_mut().despawn(spot);
    let point = app
        .world_mut()
        .spawn((
            at(3.0),
            PointLight {
                intensity: 4.0,
                radius: 100.0,
                cast_shadows: false,
                ..PointLight::default()
            },
        ))
        .id();
    step(&mut app);
    let physical_point = screenshot(&mut app);
    call(
        &mut app,
        "render.set_looks",
        json!({ "entity": point.to_bits(), "point_falloff": {
        "coefficients": [1, 0, 0], "reference_distance": 1
    } }),
    );
    step(&mut app);
    assert_ne!(
        physical_point,
        screenshot(&mut app),
        "agent polynomial must reach capture"
    );
    call(
        &mut app,
        "render.set_looks",
        json!({ "entity": point.to_bits(), "point_falloff": null }),
    );
    step(&mut app);
    assert_eq!(physical_point, screenshot(&mut app));
    drop(app);
}
