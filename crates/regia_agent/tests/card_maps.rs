// SPDX-License-Identifier: MPL-2.0
//! Baked card maps through the agent dispatcher, headless renderer and frame capture.
use std::sync::Arc;

use regia_agent::{AgentPlugin, LocalReply, call_local};
use regia_app::prelude::*;
use regia_render::{
    CpuMesh, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    MeshRenderer, RenderDevice, RuntimeRenderer,
};
use serde_json::{Value, json};

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, Some("card-map-test")) {
        LocalReply::Done(Ok(value)) => value,
        LocalReply::Pending(reply) => {
            let response = reply
                .recv_timeout(std::time::Duration::from_secs(60))
                .expect("frame reply");
            assert!(response.error.is_none(), "{method}: {:?}", response.error);
            response.result.expect("frame result")
        }
        other => panic!("{method}: {other:?}"),
    }
}

#[test]
fn card_maps_are_editable_inspectable_and_capturable_through_the_protocol() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AgentPlugin));
    app.insert_resource(RuntimeRenderer(FrameRenderer::new()));
    let mut vertices = Vec::new();
    for (position, uv) in [
        ([-0.5, 0.0, 0.0], [0.0, 0.0]),
        ([0.5, 0.0, 0.0], [1.0, 0.0]),
        ([-0.5, 1.5, 0.0], [0.0, 1.0]),
        ([0.5, 1.5, 0.0], [1.0, 1.0]),
    ] {
        let mut v = LabVertex::from_pos_normal_uv(position, [0.0, 0.0, 1.0], uv);
        v.tangent = [0.0, 1.0, 0.0, 1.0];
        vertices.push(v);
    }
    let mesh = Arc::new(CpuMesh {
        vertices: vertices.clone(),
        indices: vec![0, 1, 2, 1, 3, 2],
    });
    let shared = Arc::new(LabMaterial {
        base_color: [0.3, 0.6, 0.1, 1.0],
        ..Default::default()
    });
    let entity = app
        .world_mut()
        .spawn(MeshRenderer::new(mesh.clone(), shared.clone()))
        .id();
    let edited = call(
        &mut app,
        "render.hair_set",
        json!({"entity": entity.to_bits(), "card_maps": {
            "strand": {"width": 1, "height": 1, "rgba": [100, 64, 160, 128]},
            "flow": {"width": 1, "height": 1, "rgba": [230, 180, 0, 255]}, "channels": 15,
            "root_darkening": 0.2, "depth_scale": 1.0
        }}),
    );
    assert_eq!(edited["after"]["card_maps"]["active_channels"], 31);
    assert_eq!(shared.card_maps.flags(), 0, "shared source is unchanged");
    let got = call(&mut app, "render.hair_get", json!({"entity": entity.to_bits()}));
    assert_eq!(got["card_maps"]["active_channels"], 31);
    call(
        &mut app,
        "material.set_sway",
        json!({"entity": entity.to_bits(), "sway": {"height_m": 1.5, "flutter_m": 0.0}}),
    );
    let material = (*app.world().get::<MeshRenderer>(entity).expect("mesh").material).clone();
    let scene = LabScene {
        width: 64,
        height: 64,
        eye: [0.0, 0.75, 3.0],
        target: [0.0, 0.75, 0.0],
        fov_y: 0.7,
        near: 0.1,
        far: 20.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 1000.0,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new([0.4, -0.2, -0.9], [1.0; 3], 50_000.0),
        local_lights: vec![],
        materials: vec![material],
        meshes: vec![LabMesh {
            vertices,
            indices: mesh.indices.clone(),
            ..LabMesh::unskinned()
        }],
    };
    let device = RenderDevice::shared_headless().expect("lavapipe device");
    let mut renderer = app.world_mut().resource_mut::<RuntimeRenderer>();
    renderer.0.set_foliage_wind(Some([3.0, 0.0]));
    renderer.0.set_material_clock(0.5, 0.5);
    let frame = renderer
        .0
        .render_offscreen(&device, &scene.as_frame_scene_with_quality(FrameQuality::LAB))
        .expect("card frame");
    app.insert_resource(regia_agent::play_view::FrameFeed {
        width: scene.width,
        height: scene.height,
        rgba: frame.pixels,
    });
    let capture = call(&mut app, "play.frame", json!({"max_width":64,"max_height":64}));
    assert!(!capture["png_base64"].as_str().expect("PNG").is_empty());
    let assertions = call(
        &mut app,
        "play.expect",
        json!({"assertions":[{
            "name":"card frame rendered", "condition":{"resource":"RenderStats","path":"screen.frame","op":"gte","value":1}
        }]}),
    );
    assert_eq!(assertions["pass"], true, "{assertions}");
    let LocalReply::Pending(wait) = call_local(
        app.world_mut(),
        "play.wait_until",
        json!({
            "condition":{"resource":"RenderStats","path":"screen.frame","op":"gte","value":1}, "timeout_ms":1000
        }),
        Some("card-map-test"),
    ) else {
        panic!("wait defers");
    };
    app.update();
    let waited = wait
        .try_recv()
        .expect("condition checked in Last")
        .result
        .expect("wait result");
    assert_eq!(waited["satisfied"], true, "{waited}");
}
