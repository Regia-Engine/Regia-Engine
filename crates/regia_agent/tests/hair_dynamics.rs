// SPDX-License-Identifier: MPL-2.0
//! `hair.sim_get` and `hair.sim_set` through the local agent protocol: the simulated guides move
//! the rendered fibers.
use std::sync::Arc;
use std::time::Duration;

use regia_agent::{AgentPlugin, AgentSettings, LocalReply, call_local, play_view::FrameFeed};
use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_framework::hair::HairSimPlugin;
use regia_render::{
    Camera, CpuMaterial, CpuMesh, ExtractedFrame, FrameQuality, FrameRenderer, LabVertex, MeshRenderer,
    RenderDevice, RuntimeRenderer, extract_frame,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

type Reply = Result<Value, regia_agent::protocol::RpcError>;

fn invoke(app: &mut App, method: &str, params: Value) -> Reply {
    match call_local(app.world_mut(), method, params, Some("hair-dynamics")) {
        LocalReply::Done(reply) => reply,
        LocalReply::Pending(wait) => Ok(wait.recv().expect("reply").result.expect("result")),
    }
}

fn code(reply: Reply) -> String {
    let error = reply.expect_err("a refused call");
    error.data.expect("error data")["code"]
        .as_str()
        .expect("error code")
        .to_owned()
}

/// A project with the example groom, and an app with one card entity that carries it.
fn app() -> (regia_test_utils::TempDir, App, Entity) {
    let root = regia_test_utils::TempDir::new("hair-dynamics");
    std::fs::write(
        root.join("test.groom.ron"),
        include_bytes!("../../../docs/formats/groom.example.groom.ron"),
    )
    .expect("test asset");
    let mut app = App::new();
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.add_plugins(MinimalPlugins)
        .insert_resource(fixed)
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )))
        .insert_resource(AgentSettings {
            project_dir: Some(root.to_path_buf()),
        })
        .add_plugins(AgentPlugin);
    let card = CpuMesh {
        vertices: [[-0.04, 1.4, 0.0], [0.07, 1.4, 0.0], [0.02, 1.67, 0.0]]
            .map(|p| LabVertex::from_pos_normal_uv(p, [0., 0., 1.], [0., 0.]))
            .to_vec(),
        indices: vec![0, 1, 2],
    };
    let entity = app
        .world_mut()
        .spawn((
            Transform::default(),
            GlobalTransform::default(),
            MeshRenderer::new(Arc::new(card), Arc::new(CpuMaterial::default())),
        ))
        .id();
    invoke(
        &mut app,
        "render.hair_strands_set",
        json!({"entity": entity.to_bits(), "path": "test.groom.ron"}),
    )
    .expect("attach");
    (root, app, entity)
}

#[test]
fn settings_round_trip_and_bad_calls_change_nothing() {
    let (_root, mut app, entity) = app();
    let id = entity.to_bits();
    let idle = invoke(&mut app, "hair.sim_get", json!({ "entity": id })).expect("get");
    assert_eq!(
        (&idle["installed"], &idle["enabled"]),
        (&json!(false), &json!(false))
    );
    assert_eq!(
        code(invoke(&mut app, "hair.sim_set", json!({ "entity": id }))),
        "hair_sim_not_installed"
    );

    app.add_plugins(HairSimPlugin);
    let set = invoke(
        &mut app,
        "hair.sim_set",
        json!({"entity": id, "stiffness": 0.25, "gravity": [0, -5, 0], "wind_scale": 0.5,
               "colliders": [{"offset": [0, 1.6, 0], "radius": 0.05},
                             {"entity": id, "radius": 0.02, "tail": [0, 0.5, 0]}]}),
    )
    .expect("set");
    assert_eq!(set["enabled"], true);
    assert_eq!(set["stiffness"], 0.25);
    assert_eq!(set["gravity"], json!([0.0, -5.0, 0.0]));
    assert_eq!(set["colliders"][0]["entity"], Value::Null);
    assert_eq!(set["colliders"][1]["tail"], json!([0.0, 0.5, 0.0]));
    app.update();
    app.update();
    let before = invoke(&mut app, "hair.sim_get", json!({ "entity": id })).expect("get");
    assert_eq!(before["running"], true, "{before}");
    assert!(before["guides"].as_u64().expect("guides") > 0);

    for bad in [
        json!({"entity": id, "stiffness": 1.5}),
        json!({"entity": id, "damping": 0.5, "rest_down": [0, 0, 0]}),
        json!({"entity": id, "damping": 0.5, "gravity": [0, 1]}),
        json!({"entity": id, "damping": 0.5, "colliders": [{"offset": [0, 0, 0]}]}),
        json!({"entity": id, "damping": 0.5, "colliders": [{"radius": 0.1, "bone": "head"}]}),
        json!({"entity": id, "enabled": "yes"}),
        json!({"entity": id, "damp": 0.5}),
    ] {
        assert_eq!(
            code(invoke(&mut app, "hair.sim_set", bad.clone())),
            "F0002",
            "{bad}"
        );
    }
    let bare = app.world_mut().spawn_empty().id();
    for bad in [
        json!({"entity": id, "damping": 0.5, "colliders": [{"entity": Entity::PLACEHOLDER.to_bits(), "radius": 0.1}]}),
        json!({"entity": bare.to_bits()}),
    ] {
        assert_eq!(
            code(invoke(&mut app, "hair.sim_set", bad.clone())),
            "F0003",
            "{bad}"
        );
    }
    let after = invoke(&mut app, "hair.sim_get", json!({ "entity": id })).expect("get");
    assert_eq!(before, after, "a refused call changes nothing");
    assert_eq!(
        code(invoke(
            &mut app,
            "hair.sim_get",
            json!({"entity": id, "guide": before["guides"]})
        )),
        "F0002"
    );

    assert_eq!(
        code(invoke(
            &mut app,
            "hair.sim_get",
            json!({"entity": id, "guide": -1})
        )),
        "F0002",
        "a negative guide is refused, not ignored"
    );

    let off = invoke(&mut app, "hair.sim_set", json!({"entity": id, "enabled": false})).expect("off");
    assert_eq!(off["stiffness"], 0.25, "settings survive a stop");
    app.update();
    let off = invoke(&mut app, "hair.sim_get", json!({ "entity": id })).expect("get");
    assert_eq!(off["running"], false);
    assert_eq!(
        code(invoke(
            &mut app,
            "hair.sim_get",
            json!({"entity": id, "guide": 0})
        )),
        "F0003"
    );
}

#[test]
fn simulated_guides_move_the_rendered_fibers() {
    let (_root, mut app, entity) = app();
    let id = entity.to_bits();
    app.add_plugins(HairSimPlugin)
        .init_resource::<ExtractedFrame>()
        .insert_resource(RuntimeRenderer(FrameRenderer::new()))
        .add_systems(Render, extract_frame);
    // The head lies on its side, so gravity pulls across the styled direction.
    let tilt = Transform::from_rotation(Quat::from_rotation_z(std::f32::consts::FRAC_PI_2));
    let eye = Transform {
        translation: tilt.rotation * Vec3::new(0.02, 1.53, 0.15),
        ..tilt
    };
    app.world_mut()
        .entity_mut(entity)
        .insert((tilt, GlobalTransform(tilt.compute_affine())));
    app.world_mut().spawn((
        eye,
        GlobalTransform(eye.compute_affine()),
        Camera {
            near: 0.01,
            fov_y: 0.65,
            ..Default::default()
        },
    ));
    let device = RenderDevice::shared_headless().expect("headless render device");
    let capture = |app: &mut App| -> String {
        app.update();
        let pixels = app
            .world_mut()
            .resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
                let mut scene = world.resource::<ExtractedFrame>().frame_scene(0, 128, 128);
                scene.quality = FrameQuality::LAB;
                scene.post = None;
                scene.directional_shadows = false;
                scene.ibl = false;
                let frame = runtime.0.render_offscreen(&device, &scene).expect("groom frame");
                assert_eq!(runtime.0.visible_hair_strands(), 32);
                frame.pixels
            });
        app.insert_resource(FrameFeed {
            width: 128,
            height: 128,
            rgba: pixels,
        });
        let shot = invoke(app, "play.frame", json!({"max_width": 128, "max_height": 128})).expect("frame");
        shot["png_base64"].as_str().expect("PNG").to_owned()
    };
    let rest = capture(&mut app);
    assert_eq!(rest, capture(&mut app), "a still groom draws the same image");

    invoke(&mut app, "hair.sim_set", json!({ "entity": id })).expect("start");
    app.update();
    let guide = json!({"entity": id, "guide": 0});
    let start = invoke(&mut app, "hair.sim_get", guide.clone()).expect("start");
    for _ in 0..40 {
        app.update();
    }
    let bent = capture(&mut app);
    let now = invoke(&mut app, "hair.sim_get", guide).expect("bent");
    assert!(now["steps"].as_u64() > start["steps"].as_u64());
    assert!(now["max_deflection"].as_f64().expect("number") > 0.005, "{now}");
    assert_ne!(start["points"], now["points"]);
    assert_eq!(
        start["points"][0], now["points"][0],
        "the root stays on the scalp"
    );
    assert_ne!(rest, bent, "the fibers follow the guides");

    invoke(&mut app, "hair.sim_set", json!({"entity": id, "enabled": false})).expect("stop");
    assert_eq!(rest, capture(&mut app), "stopping draws the authored shape again");
}
