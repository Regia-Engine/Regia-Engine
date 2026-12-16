// SPDX-License-Identifier: MPL-2.0
//! A fixed-root clip and held-screen diagnostics through the agent dispatcher.

#[path = "../../regia_render/tests/held_skin_cache/fixture.rs"]
mod fixture;

use regia_agent::{AgentPlugin, LocalReply, call_local};
use regia_animation::clip::{JointTrack, TrackCurve};
use regia_animation::{AnimationClip, Pose};
use regia_app::prelude::*;
use regia_core::glam::{Quat, Vec3};
use regia_render::{FrameRenderer, JointMatrix, RenderDevice, RuntimeRenderer};
use serde_json::{Value, json};

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, Some("held-skin-test")) {
        LocalReply::Done(Ok(value)) => value,
        LocalReply::Pending(reply) => {
            let response = reply
                .recv_timeout(std::time::Duration::from_secs(120))
                .expect("capture completion");
            assert!(response.error.is_none(), "{method}: {:?}", response.error);
            response.result.expect("capture result")
        }
        other => panic!("{method}: {other:?}"),
    }
}

fn expect_screen(app: &mut App, fields: &[(&str, Value)]) {
    let assertions: Vec<_> = fields
        .iter()
        .map(|(path, value)| {
            json!({
                "name": path, "condition": {"resource": "RenderStats",
                    "path": format!("screen.{path}"), "op": "eq", "value": value}
            })
        })
        .collect();
    let result = call(app, "play.expect", json!({"assertions": assertions}));
    assert_eq!(result["pass"], true, "{result}");
}

fn log_capture(name: &str, capture: &Value) {
    if std::env::var_os("REGIA_HELD_SKIN_CAPTURE_LOG").is_some() {
        eprintln!(
            "held_skin_capture: {}",
            json!({"name": name, "png_base64": capture["png_base64"]})
        );
    }
}

#[test]
fn fixed_root_clip_invalidates_only_changed_palette_content() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AgentPlugin));
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.insert_resource(RuntimeRenderer(FrameRenderer::new()));
    let initial = call(&mut app, "render.stats", json!({}));
    assert!(initial["screen"]["skin_content_key"].is_string(), "{initial}");

    let device = RenderDevice::headless().expect("headless GPU");
    let mut scene = fixture::fixture(false);
    let mut clip = AnimationClip::empty("in_place", 1.0);
    clip.tracks.push(JointTrack {
        joint: 1,
        translations: TrackCurve::Animated {
            times: vec![0.0, 1.0],
            values: vec![Vec3::ZERO, Vec3::new(0.0, 0.5, 0.0)],
            exact_rotation: false,
        },
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });
    let mut pose = Pose::from_identity(2);
    let before = fixture::hold(
        &mut app.world_mut().resource_mut::<RuntimeRenderer>().0,
        &device,
        &scene,
        true,
    );
    fixture::capture("agent-held", &scene, &before);
    let held = call(&mut app, "render.stats", json!({}));
    eprintln!("held_skin_stats: {}", held["screen"]);
    expect_screen(
        &mut app,
        &[("resolve_frozen", json!(true)), ("ssao", json!(false))],
    );
    app.insert_resource(regia_agent::play_view::FrameFeed {
        width: scene.width,
        height: scene.height,
        rgba: before.clone(),
    });
    let capture = call(&mut app, "play.frame", json!({"max_width":96,"max_height":64}));
    log_capture("agent-held", &capture);
    let mut previous_png = capture["png_base64"].as_str().expect("held PNG").to_owned();
    let mut previous = before;
    for tick in 1..=3 {
        let current_frame = call(&mut app, "render.stats", json!({}))["screen"]["frame"]
            .as_u64()
            .expect("frame");
        let LocalReply::Pending(wait) = call_local(
            app.world_mut(),
            "play.wait_until",
            json!({
                "condition": {"resource": "RenderStats", "path": "screen.frame", "op": "gt", "value": current_frame},
                "timeout_ms": 120000
            }),
            Some("held-skin-test"),
        ) else {
            panic!("wait must defer");
        };
        clip.sample_pose(tick as f32 / 4.0, &mut pose);
        let p = pose.translations[1];
        scene.meshes[0].joints[1] = JointMatrix::translation(p.x, p.y, p.z);
        let image = {
            let mut renderer = app.world_mut().resource_mut::<RuntimeRenderer>();
            let image = fixture::render(&mut renderer.0, &device, &scene, true, true);
            fixture::assert_passes_refresh(&renderer.0);
            image
        };
        app.update();
        let reply = wait
            .try_recv()
            .expect("frame counter wait answered after one fixed step");
        assert_eq!(reply.result.expect("wait result")["satisfied"], true);
        expect_screen(
            &mut app,
            &[
                ("resolve_frozen", json!(false)),
                ("held_frames", json!(0)),
                ("ssao", json!(true)),
                ("ssgi_gather", json!(true)),
                ("ssr", json!(true)),
            ],
        );
        let changed = call(&mut app, "render.stats", json!({}));
        eprintln!("held_skin_stats: {}", changed["screen"]);
        assert_ne!(
            changed["screen"]["skin_content_key"],
            held["screen"]["skin_content_key"]
        );
        fixture::assert_posed_region_changed(&previous, &image, &scene);
        fixture::capture(&format!("agent-tick-{tick}"), &scene, &image);
        app.insert_resource(regia_agent::play_view::FrameFeed {
            width: scene.width,
            height: scene.height,
            rgba: image,
        });
        let capture = call(&mut app, "play.frame", json!({"max_width":96,"max_height":64}));
        log_capture(&format!("agent-tick-{tick}"), &capture);
        let png = capture["png_base64"].as_str().expect("pose PNG");
        assert!(!png.is_empty());
        assert_ne!(previous_png, png, "agent capture must show the advancing pose");
        previous_png = png.to_owned();
        previous = fixture::hold(
            &mut app.world_mut().resource_mut::<RuntimeRenderer>().0,
            &device,
            &scene,
            true,
        );
        scene.meshes[0].joints = scene.meshes[0].joints.clone();
        let unchanged = fixture::render(
            &mut app.world_mut().resource_mut::<RuntimeRenderer>().0,
            &device,
            &scene,
            true,
            true,
        );
        assert_eq!(
            previous, unchanged,
            "identical palette allocation must retain the held image"
        );
        expect_screen(
            &mut app,
            &[
                ("resolve_frozen", json!(true)),
                ("skin_content_key", changed["screen"]["skin_content_key"].clone()),
            ],
        );
    }
}
