// SPDX-License-Identifier: MPL-2.0
//! End-to-end agent-protocol and headless lavapipe rendering test for playable multirotor drones
//! (ADR-15927):
//! - Spawns a quad-X drone through `drone.spawn` with camera and procedural 3D model.
//! - Exercises hover, boost, flip-and-burn, shock-wave tumble (`drone.apply_impulse`) and recovery
//!   via `drone.command` and `drone.state`.
//! - Renders headless offscreen frames on lavapipe in `first_person` (model hidden) and after
//!   toggling to `third_person` (`camera_view: "toggle"`), verifying the rendered center pixels
//!   display the drone airframe and reporting measured lavapipe ms/frame.

use std::sync::Arc;
use std::time::{Duration, Instant};

use regia::prelude::*;
use regia_agent::{AgentPlugin, AgentSettings, LocalReply, call_local};
use regia_framework::drone::DronePlugin;
use regia_physics::PhysicsPlugin;
use regia_render::{
    ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, ExtractedFrame, LabVertex, MeshRenderer,
    RenderPlugin, RenderTarget,
};
use regia_scene::{ScenePlugin, Transform};
use serde_json::{Value, json};

fn call_now(app: &mut App, method: &str, params: Value) -> Value {
    let reply = call_local(app.world_mut(), method, params, Some("drone-e2e"));
    let pending = match reply {
        LocalReply::Done(res) => return res.unwrap_or_else(|e| panic!("{method} failed: {e:?}")),
        LocalReply::Pending(p) => p,
    };
    for _ in 0..2_000 {
        if let Ok(resp) = pending.try_recv() {
            assert!(resp.error.is_none(), "{method}: {:?}", resp.error);
            return resp.result.expect("deferred result");
        }
        app.update();
        std::thread::yield_now();
    }
    panic!("{method} timed out");
}

fn decode_base64(input: &str) -> Vec<u8> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for b in input.bytes() {
        if b == b'=' {
            break;
        }
        if let Some(v) = val(b) {
            buf = (buf << 6) | u32::from(v);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push(((buf >> bits) & 0xff) as u8);
            }
        }
    }
    out
}

#[test]
fn agent_drone_lifecycle_hover_boost_flip_impulse_and_recovery() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, PhysicsPlugin, DronePlugin));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));

    let spawned = call_now(
        &mut app,
        "drone.spawn",
        json!({
            "layout": "quad_x",
            "position": [0.0, 150.0, 0.0],
            "with_camera": true,
            "view_mode": "first_person"
        }),
    );
    let id = spawned["entity"].as_u64().expect("entity id");
    assert_eq!(spawned["view_mode"], "first_person");
    assert_eq!(spawned["model_visible"], false);

    // 1. Boost chase to >= 120 m/s.
    call_now(
        &mut app,
        "drone.command",
        json!({
            "entity": id,
            "mode": "stabilized",
            "target_altitude": 150.0,
            "boost": 1.0
        }),
    );
    let mut peak_speed = 0.0_f64;
    for _ in 0..240 {
        app.update();
        let st = call_now(&mut app, "drone.state", json!({ "entity": id }));
        peak_speed = peak_speed.max(st["drones"][0]["speed"].as_f64().expect("speed"));
    }
    assert!(
        peak_speed >= 120.0,
        "agent-driven boost chase reached only {peak_speed:.1} m/s"
    );

    // 2. Flip-and-burn deceleration.
    let before_flip = call_now(&mut app, "drone.state", json!({ "entity": id }));
    let v_before = before_flip["drones"][0]["speed"].as_f64().expect("speed");
    call_now(
        &mut app,
        "drone.command",
        json!({ "entity": id, "boost": 0.0, "flip_and_burn": true }),
    );
    for _ in 0..180 {
        app.update();
    }
    let after_flip = call_now(&mut app, "drone.state", json!({ "entity": id }));
    let flip_s = after_flip["drones"][0]["last_flip_duration_s"]
        .as_f64()
        .expect("flip duration recorded");
    assert!(flip_s < 1.5, "flip took {flip_s:.3} s");
    let v_after = after_flip["drones"][0]["speed"].as_f64().expect("speed");
    assert!(
        v_after < v_before - 40.0,
        "flip-and-burn should decelerate: {v_before:.1} -> {v_after:.1} m/s"
    );

    // 3. Shock-wave impulse tumble + automatic recovery within 5 s.
    call_now(
        &mut app,
        "drone.apply_impulse",
        json!({
            "entity": id,
            "impulse": [20.0, 15.0, 180.0],
            "torque_impulse": [2.8, 1.2, 2.2]
        }),
    );
    let mut recovered = false;
    for _ in 0..300 {
        app.update();
        let st = call_now(&mut app, "drone.state", json!({ "entity": id }));
        if st["drones"][0]["last_recovery_duration_s"].is_number() {
            recovered = true;
            break;
        }
    }
    assert!(recovered, "drone did not recover within 5 s after shock impulse");
    let final_state = call_now(&mut app, "drone.state", json!({ "entity": id }));
    let d = &final_state["drones"][0];
    let rec_s = d["last_recovery_duration_s"].as_f64().expect("recovery s");
    let turns = d["tumble_rotations"].as_f64().expect("tumble turns");
    assert!(turns >= 2.0, "expected >= 2 tumble rotations, got {turns:.2}");
    assert!(rec_s <= 5.0, "recovery took {rec_s:.2} s");
    assert_eq!(d["phase"], "normal");
}

#[test]
fn third_person_toggle_renders_drone_model_on_lavapipe() {
    let temp = regia_test_utils::unique_temp_dir("drone-e2e-render");
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        ScenePlugin,
        PhysicsPlugin,
        DronePlugin,
        RenderPlugin { headless: true },
    ))
    .insert_resource(AgentSettings {
        project_dir: Some(temp.clone()),
    })
    .insert_resource(Environment::new(false, 2000.0).with_double_sided(false))
    .add_plugins(AgentPlugin);
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.world_mut().spawn((
        DirectionalLight {
            direction: [-0.3, -1.0, -0.4],
            color: [1.0, 0.96, 0.9],
            illuminance: 25_000.0,
            cast_shadows: false,
            static_shadow: false,
        },
        Transform::default(),
    ));

    // Reference ground backdrop plane below the drone so offscreen capture always has a valid
    // renderable frame in first-person mode (when the drone's own model is hidden).
    let backdrop_mesh = Arc::new(CpuMesh {
        vertices: vec![
            LabVertex {
                position: [-200.0, 0.0, -200.0],
                normal: [0.0, 1.0, 0.0],
                uv: [0.0, 0.0],
                tangent: [1.0, 0.0, 0.0, 1.0],
                color: [1.0; 4],
                joints: [0; 4],
                weights: [0.0; 4],
            },
            LabVertex {
                position: [200.0, 0.0, -200.0],
                normal: [0.0, 1.0, 0.0],
                uv: [1.0, 0.0],
                tangent: [1.0, 0.0, 0.0, 1.0],
                color: [1.0; 4],
                joints: [0; 4],
                weights: [0.0; 4],
            },
            LabVertex {
                position: [200.0, 0.0, 200.0],
                normal: [0.0, 1.0, 0.0],
                uv: [1.0, 1.0],
                tangent: [1.0, 0.0, 0.0, 1.0],
                color: [1.0; 4],
                joints: [0; 4],
                weights: [0.0; 4],
            },
            LabVertex {
                position: [-200.0, 0.0, 200.0],
                normal: [0.0, 1.0, 0.0],
                uv: [0.0, 1.0],
                tangent: [1.0, 0.0, 0.0, 1.0],
                color: [1.0; 4],
                joints: [0; 4],
                weights: [0.0; 4],
            },
        ],
        indices: vec![0, 2, 1, 0, 3, 2],
    });
    let backdrop_mat = Arc::new(CpuMaterial {
        base_color: [0.22, 0.34, 0.20, 1.0],
        metallic: 0.0,
        roughness: 0.9,
        ..CpuMaterial::default()
    });
    app.world_mut().spawn((
        Transform::default(),
        MeshRenderer::new(backdrop_mesh, backdrop_mat),
    ));

    let spawned = call_now(
        &mut app,
        "drone.spawn",
        json!({
            "layout": "quad_x",
            "position": [0.0, 30.0, 0.0],
            "with_camera": true,
            "view_mode": "first_person"
        }),
    );
    let drone_id = spawned["entity"].as_u64().expect("drone id");
    let cam_entity =
        Entity::try_from_bits(spawned["camera_entity"].as_u64().expect("cam id")).expect("cam entity");
    if let Some(mut cam) = app.world_mut().get_mut::<regia_render::Camera>(cam_entity) {
        cam.target = RenderTarget::Window;
        cam.clear = ClearMode::Color([0.65, 0.80, 0.95, 1.0]);
        cam.exposure_ev = Some(12.5);
    }

    app.finish_plugins();
    for _ in 0..10 {
        app.update();
    }
    let fp_extracted = app
        .world()
        .get_resource::<ExtractedFrame>()
        .map_or(0, |f| f.meshes.len());
    assert_eq!(
        fp_extracted, 1,
        "first-person gimbal view must extract only the ground backdrop and hide drone meshes (got {fp_extracted})"
    );

    let fp_shot = call_now(
        &mut app,
        "seeing.screenshot",
        json!({ "target": "offscreen", "width": 256, "height": 144, "hud": false }),
    );
    let fp_b64 = fp_shot["png_base64"].as_str().expect("fp png_base64");

    // Toggle to third-person chase view (drone model visible).
    let toggled = call_now(
        &mut app,
        "drone.command",
        json!({ "entity": drone_id, "camera_view": "toggle" }),
    );
    assert_eq!(toggled["view_mode"], "third_person");
    assert_eq!(toggled["model_visible"], true);

    for _ in 0..4 {
        app.update();
    }
    let tp_extracted = app
        .world()
        .get_resource::<ExtractedFrame>()
        .map_or(0, |f| f.meshes.len());
    assert!(
        tp_extracted >= 6,
        "third-person frame must extract backdrop + airframe + 4 rotor meshes (got {tp_extracted})"
    );

    let t0 = Instant::now();
    let mut tp_b64 = String::new();
    let measure_shots = 5;
    for _ in 0..measure_shots {
        let shot = call_now(
            &mut app,
            "seeing.screenshot",
            json!({ "target": "offscreen", "width": 256, "height": 144, "hud": false }),
        );
        tp_b64 = shot["png_base64"].as_str().expect("tp png_base64").to_owned();
    }
    let shot_ms = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(measure_shots);

    let fp_bytes = decode_base64(fp_b64);
    let tp_bytes = decode_base64(&tp_b64);
    assert_ne!(
        fp_bytes, tp_bytes,
        "third-person chase toggle must produce a visibly different rendered image showing the drone model"
    );

    let decode_png = |bytes: &[u8]| -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut reader = decoder.read_info().expect("png info");
        let mut buf = vec![0u8; reader.output_buffer_size().expect("buf size")];
        let info = reader.next_frame(&mut buf).expect("png frame");
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    };
    let (w, h, fp_rgb) = decode_png(&fp_bytes);
    let (_, _, tp_rgb) = decode_png(&tp_bytes);
    let stride = tp_rgb.len() / (w as usize * h as usize);
    let mut changed_center_pixels = 0usize;
    for y in (h / 4)..(3 * h / 4) {
        for x in (w / 4)..(3 * w / 4) {
            let idx = ((y * w + x) as usize) * stride;
            let diff = (i32::from(fp_rgb[idx]) - i32::from(tp_rgb[idx])).abs()
                + (i32::from(fp_rgb[idx + 1]) - i32::from(tp_rgb[idx + 1])).abs()
                + (i32::from(fp_rgb[idx + 2]) - i32::from(tp_rgb[idx + 2])).abs();
            if diff > 30 {
                changed_center_pixels += 1;
            }
        }
    }
    eprintln!(
        "DRONE_LAVAPIPE_METRICS offscreen_shot_ms={shot_ms:.2} fp_meshes={fp_extracted} tp_meshes={tp_extracted} center_diff_px={changed_center_pixels}"
    );
    assert!(
        changed_center_pixels >= 40,
        "expected visible drone silhouette in third-person center frame, only {changed_center_pixels} pixels differed"
    );
    let _ = std::fs::remove_dir_all(&temp);
}
