// SPDX-License-Identifier: MPL-2.0
//! Attaching a groom changes one card entity through the local agent protocol.
use std::sync::Arc;

use regia_agent::{AgentConfig, AgentPermissions, AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use regia_render::{CpuMaterial, CpuMesh, MeshRenderer};
use serde_json::{Value, json};

fn project() -> regia_test_utils::TempDir {
    let root = regia_test_utils::TempDir::new("strand-agent");
    std::fs::write(
        root.join("test.groom.ron"),
        include_bytes!("../../../docs/formats/groom.example.groom.ron"),
    )
    .expect("test asset");
    root
}

#[test]
fn strands_attach_inspect_reject_and_detach() {
    let mut world = World::new();
    world.init_resource::<Time>();
    world.insert_resource(AgentPermissions {
        config: AgentConfig::default(),
        source: None,
    });
    let root = project();
    world.insert_resource(AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    let card = MeshRenderer::new(
        Arc::new(CpuMesh {
            vertices: vec![],
            indices: vec![],
        }),
        Arc::new(CpuMaterial::default()),
    );
    let id = world.spawn(card.clone()).id().to_bits();
    let other = world.spawn(card).id().to_bits();
    let mut call =
        |method: &str, params: Value| match call_local(&mut world, method, params, Some("strand-test")) {
            LocalReply::Done(result) => result,
            LocalReply::Pending(_) => panic!("synchronous groom attachment"),
        };
    let attach = "render.hair_strands_set";
    let inspect = "render.hair_strands_get";
    assert_eq!(
        call(attach, json!({"entity":id,"path":"test.groom.ron"})).expect("attach")["strands"],
        32
    );
    let active = call(inspect, json!({"entity":id})).expect("read back");
    assert_eq!(active["enabled"], true);
    assert_eq!(
        call(inspect, json!({"entity":other})).expect("other")["enabled"],
        false
    );
    assert!(call(attach, json!({"entity":id,"path":"missing.groom.ron"})).is_err());
    assert_eq!(call(inspect, json!({"entity":id})).expect("retained"), active);
    assert_eq!(
        call(attach, json!({"entity":id,"path":null})).expect("detach")["enabled"],
        false
    );
}

#[test]
fn attached_groom_reaches_extraction_render_and_frame_capture() {
    use regia_agent::{AgentPlugin, play_view::FrameFeed};
    use regia_core::math::Vec3;
    use regia_render::{
        Camera, ExtractedFrame, FrameQuality, FrameRenderer, LabVertex, RenderDevice, RuntimeRenderer,
        extract_frame,
    };
    use regia_scene::{GlobalTransform, Transform};

    let root = project();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(AgentSettings {
            project_dir: Some(root.to_path_buf()),
        })
        .add_plugins(AgentPlugin)
        .init_resource::<ExtractedFrame>()
        .insert_resource(RuntimeRenderer(FrameRenderer::new()))
        .add_systems(Render, extract_frame);
    let camera = Transform::from_translation(Vec3::new(0.02, 1.53, 0.15));
    app.world_mut().spawn((
        camera,
        GlobalTransform(camera.compute_affine()),
        Camera {
            near: 0.01,
            fov_y: 0.65,
            ..Default::default()
        },
    ));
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
    let invoke = |app: &mut App, method: &str, params| -> Value {
        match call_local(app.world_mut(), method, params, Some("strand-frame")) {
            LocalReply::Done(reply) => reply.expect("agent method"),
            LocalReply::Pending(wait) => wait.recv().expect("frame reply").result.expect("frame result"),
        }
    };
    let device = RenderDevice::shared_headless().expect("headless render device");
    let mut captures = Vec::new();
    for (path, expected) in [(json!("test.groom.ron"), 32), (Value::Null, 0)] {
        invoke(
            &mut app,
            "render.hair_strands_set",
            json!({"entity":entity.to_bits(),"path":path}),
        );
        app.update();
        let pixels = app
            .world_mut()
            .resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
                let extracted = world.resource::<ExtractedFrame>();
                assert!(extracted.is_renderable());
                let mut scene = extracted.frame_scene(0, 128, 128);
                scene.quality = FrameQuality::LAB;
                scene.post = None;
                scene.directional_shadows = false;
                scene.ibl = false;
                let frame = runtime
                    .0
                    .render_offscreen(&device, &scene)
                    .expect("extracted groom frame");
                assert_eq!(runtime.0.visible_hair_strands(), expected);
                frame.pixels
            });
        app.insert_resource(FrameFeed {
            width: 128,
            height: 128,
            rgba: pixels,
        });
        let shot = invoke(&mut app, "play.frame", json!({"max_width":128,"max_height":128}));
        captures.push(shot["png_base64"].as_str().expect("captured PNG").to_owned());
    }
    assert_ne!(captures[0], captures[1], "attachment changes the captured image");
    let checked = invoke(
        &mut app,
        "play.expect",
        json!({"assertions":[{
            "name":"groom rendered","condition":{"resource":"RenderStats","path":"screen.frame","op":"gte","value":1}
        }]}),
    );
    assert_eq!(checked["pass"], true, "{checked}");
}
