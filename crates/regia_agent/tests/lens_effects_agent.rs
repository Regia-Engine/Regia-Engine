// SPDX-License-Identifier: MPL-2.0
//! Lens effects through the agent protocol (ADR-1863, `book/agents/lens-effects.md`): a headless
//! app with the runtime renderer, a bright lamp in a dark frame. `render.set_lens_effects` turns
//! the flare, dirt and chromatic aberration on, the next offscreen screenshot differs and is not
//! darker, `render.lens_effects` reports the pass recording and the effective strengths, and a
//! preset without the pass turns them off. Lavapipe is the reference; no golden image.
//!
//! The script runs on the app's own thread through [`call_local`], the dispatcher route a client
//! request takes (envelope, permission, parameter gate, handler), and counts `app.update()` steps:
//! a deferred call (`play.step`) must answer within the frames it asks for plus the frame it was
//! dispatched on, and an offscreen screenshot answers in the call, without a step. PO-175: over a
//! socket with a 60 s call timeout the screenshot ran out of time on a loaded lavapipe host (65 s);
//! a step count does not depend on how loaded the host is.

use std::sync::Arc;

use regia::prelude::*;
use regia_agent::{LocalReply, call_local};
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, Environment, LabVertex, MeshRenderer,
    PostSettings, RenderPlugin, RenderProfilePreset, RenderSettings,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

/// The frames the script steps: `play.step` 2, then 1.
const SCRIPTED_FRAMES: u32 = 3;

/// One call through the dispatcher on the app thread. A deferred answer gets at most the frames
/// the call asks for plus one (the frame it was dispatched on), counted in `steps`.
fn call(app: &mut App, steps: &mut u32, method: &str, params: Value) -> Value {
    let frames = params.get("frames").and_then(Value::as_u64).unwrap_or(0) as u32;
    let rx = match call_local(app.world_mut(), method, params, Some("lens-effects-test")) {
        LocalReply::Done(Ok(value)) => return value,
        LocalReply::Done(Err(error)) => panic!("{method} failed: {error:?}"),
        LocalReply::Pending(rx) => rx,
    };
    let limit = frames + 1;
    let mut taken = 0;
    loop {
        if let Ok(response) = rx.try_recv() {
            return response
                .result
                .unwrap_or_else(|| panic!("{method} failed: {:?}", response.error));
        }
        assert!(
            taken < limit,
            "{method} was not answered after {taken} app updates (it asked for {frames} frames)"
        );
        app.update();
        taken += 1;
        *steps += 1;
    }
}

/// A square of half-size `h` centred at `(x, y)` in the plane z = 0, facing +z.
fn square(x: f32, y: f32, h: f32) -> Arc<CpuMesh> {
    Arc::new(CpuMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([x - h, y - h, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([x + h, y - h, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([x + h, y + h, 0.0], [0.0, 0.0, 1.0], [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([x - h, y + h, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
    })
}

fn settings() -> RenderSettings {
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    // A dark frame: no physical sky (its daylight would blow the frame out at EV 0), clouds or fog.
    settings.profile.physical_atmosphere = false;
    settings.profile.volumetric_clouds = false;
    settings.profile.volumetric_fog = false;
    settings
}

/// An offscreen screenshot: rendered and answered in the call, with no app update.
fn screenshot(app: &mut App, steps: &mut u32) -> Vec<u8> {
    let before = *steps;
    let shot = call(
        app,
        steps,
        "seeing.screenshot",
        json!({ "target": "offscreen", "width": 128, "height": 72 }),
    );
    assert_eq!(
        *steps, before,
        "the offscreen screenshot answered without a frame step"
    );
    let b64 = shot["png_base64"].as_str().expect("png_base64");
    decode_rgba(&base64_decode(b64).expect("decode png"))
}

fn mean_luma(rgba: &[u8]) -> f64 {
    let n = rgba.len() / 4;
    let sum: f64 = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| 0.2126 * f64::from(p[0]) + 0.7152 * f64::from(p[1]) + 0.0722 * f64::from(p[2]))
        .sum();
    sum / n.max(1) as f64
}

#[test]
fn lens_effects_agent_screenshot_finishes_in_fixed_steps() {
    let project = regia_test_utils::unique_temp_dir("agent-lens-effects");

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        regia_agent::AgentPlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.clone()),
    });
    let mut time = Time::default();
    time.paused = true;
    app.insert_resource(time);
    app.insert_resource(settings());
    app.insert_resource(Environment::new(false, 0.0).with_double_sided(true));
    let camera = Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, 3.0));
    app.world_mut().spawn((
        camera,
        GlobalTransform(camera.compute_affine()),
        Camera {
            exposure_ev: Some(0.0),
            fov_y: 0.9,
            clear: ClearMode::Color([0.01, 0.01, 0.012, 1.0]),
            ..Camera::default()
        },
    ));
    let lamp = Transform::default();
    app.world_mut().spawn((
        lamp,
        GlobalTransform(lamp.compute_affine()),
        MeshRenderer::new(
            square(0.9, 0.5, 0.06),
            Arc::new(CpuMaterial {
                base_color: [0.0, 0.0, 0.0, 1.0],
                emissive: [1.0, 0.9, 0.75],
                emissive_intensity: 3000.0,
                ..CpuMaterial::default()
            }),
        ),
    ));

    app.finish_plugins();
    // Startup: the plugins' first frame, before the script (not counted).
    app.update();
    let mut steps = 0u32;
    let _ = call(&mut app, &mut steps, "play.pause", json!({}));
    let _ = call(&mut app, &mut steps, "play.step", json!({ "frames": 2 }));

    let before = call(&mut app, &mut steps, "render.lens_effects", json!({}));
    assert_eq!(before["pass"]["registered"], true, "{before}");
    assert_eq!(before["effective"]["active"], false, "{before}");
    assert_eq!(before["preset_allows"], true, "{before}");
    let recorded_before = before["counters"]["views_recorded"].as_u64().unwrap_or(0);
    let plain = screenshot(&mut app, &mut steps);

    let set = call(
        &mut app,
        &mut steps,
        "render.set_lens_effects",
        json!({
            "flare_intensity": 400.0,
            "flare_threshold": 0.5,
            "dirt_intensity": 1.0,
            "chromatic_aberration": 0.01,
        }),
    );
    assert_eq!(set["created"], true, "{set}");
    let _ = call(&mut app, &mut steps, "play.step", json!({ "frames": 1 }));
    let lensed = screenshot(&mut app, &mut steps);
    let after = call(&mut app, &mut steps, "render.lens_effects", json!({}));
    assert_eq!(after["effective"]["flare"], true, "{after}");
    assert_eq!(after["effective"]["dirt"], true, "{after}");
    assert_eq!(after["effective"]["aberration"], true, "{after}");
    assert_eq!(after["pass"]["failures"], 0, "{after}");
    assert!(
        after["counters"]["views_recorded"].as_u64().unwrap_or(0) > recorded_before,
        "the pass recorded no view: {after}"
    );
    assert!(
        after["counters"]["targets_built"].as_u64().unwrap_or(0) >= 1,
        "the recorded view built no targets: {after}"
    );
    assert!(
        after["counters"]["tables_traced"].as_u64().is_some(),
        "no trace counter: {after}"
    );
    assert_eq!(plain.len(), lensed.len());
    assert!(
        mean_luma(&plain) < 128.0,
        "the frame is not dark: {}",
        mean_luma(&plain)
    );
    assert!(
        plain != lensed,
        "the lens effects did not change the frame (luma {} vs {}; {after})",
        mean_luma(&plain),
        mean_luma(&lensed)
    );
    assert!(
        mean_luma(&lensed) >= mean_luma(&plain),
        "flare and dirt only add light: {} < {}",
        mean_luma(&lensed),
        mean_luma(&plain)
    );

    // A preset without the pass: requested stays, effective goes off.
    let _ = call(
        &mut app,
        &mut steps,
        "render.set_profile",
        json!({ "preset": "MobileLow" }),
    );
    let gated = call(&mut app, &mut steps, "render.lens_effects", json!({}));
    assert_eq!(gated["preset_allows"], false, "{gated}");
    assert_eq!(gated["requested"]["active"], true, "{gated}");
    assert_eq!(gated["effective"]["active"], false, "{gated}");

    let removed = call(
        &mut app,
        &mut steps,
        "render.set_lens_effects",
        json!({ "remove": true }),
    );
    assert_eq!(removed["removed"], true, "{removed}");
    assert_eq!(
        steps, SCRIPTED_FRAMES,
        "the script took {steps} app updates for {SCRIPTED_FRAMES} scripted frames"
    );
    let _ = std::fs::remove_dir_all(&project);
}

/// Each effect alone, through `render.set_lens_effects`: the effective strengths report exactly
/// what was asked (and nothing else), and `scene.serialize` writes the component into the scene
/// file, so a saved scene round-trips the strengths.
#[test]
fn each_effect_alone_and_a_saved_scene_round_trip() {
    let project = regia_test_utils::unique_temp_dir("agent-lens-effects-accept");

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        regia_agent::AgentPlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.clone()),
    });
    let mut time = Time::default();
    time.paused = true;
    app.insert_resource(time);
    app.insert_resource(settings());
    app.insert_resource(Environment::new(false, 0.0).with_double_sided(true));
    let camera = Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, 3.0));
    app.world_mut().spawn((
        camera,
        GlobalTransform(camera.compute_affine()),
        Camera {
            exposure_ev: Some(0.0),
            fov_y: 0.9,
            clear: ClearMode::Color([0.01, 0.01, 0.012, 1.0]),
            ..Camera::default()
        },
    ));
    let lamp = Transform::default();
    app.world_mut().spawn((
        lamp,
        GlobalTransform(lamp.compute_affine()),
        MeshRenderer::new(
            square(0.9, 0.5, 0.06),
            Arc::new(CpuMaterial {
                base_color: [0.0, 0.0, 0.0, 1.0],
                emissive: [1.0, 0.9, 0.75],
                emissive_intensity: 3000.0,
                ..CpuMaterial::default()
            }),
        ),
    ));

    app.finish_plugins();
    app.update();
    let mut steps = 0u32;
    let _ = call(&mut app, &mut steps, "play.pause", json!({}));
    let _ = call(&mut app, &mut steps, "play.step", json!({ "frames": 2 }));

    // Each effect alone: the effective report names exactly it.
    let alone = [
        (
            "flare",
            json!({ "flare_intensity": 400.0, "flare_threshold": 0.5 }),
        ),
        ("dirt", json!({ "dirt_intensity": 1.0 })),
        ("aberration", json!({ "chromatic_aberration": 0.01 })),
        ("starburst", json!({ "starburst": 4.0 })),
    ];
    let mut has_component = false;
    for (name, params) in alone {
        if has_component {
            let _ = call(
                &mut app,
                &mut steps,
                "render.set_lens_effects",
                json!({ "remove": true }),
            );
        }
        let set = call(&mut app, &mut steps, "render.set_lens_effects", params);
        assert_eq!(set["created"], true, "{name}: {set}");
        has_component = true;
        let got = call(&mut app, &mut steps, "render.lens_effects", json!({}));
        assert_eq!(got["effective"]["active"], true, "{name}: {got}");
        assert_eq!(got["effective"]["flare"], name == "flare", "{name}: {got}");
        assert_eq!(got["effective"]["dirt"], name == "dirt", "{name}: {got}");
        assert_eq!(
            got["effective"]["aberration"],
            name == "aberration",
            "{name}: {got}"
        );
        assert_eq!(
            got["effective"]["starburst_active"],
            name == "starburst",
            "{name}: {got}"
        );
    }

    // A saved scene carries the component with the strengths a camera was given.
    let _ = call(
        &mut app,
        &mut steps,
        "render.set_lens_effects",
        json!({ "remove": true }),
    );
    let _ = call(
        &mut app,
        &mut steps,
        "render.set_lens_effects",
        json!({
            "flare_intensity": 400.0,
            "flare_threshold": 0.5,
            "dirt_intensity": 1.0,
            "chromatic_aberration": 0.01,
            "starburst": 4.0,
            "after_dof": true,
        }),
    );
    let saved = call(&mut app, &mut steps, "scene.serialize", json!({}));
    let ron = saved["ron"].as_str().expect("scene ron");
    assert!(
        ron.contains("LensEffects"),
        "the saved scene lacks the LensEffects component: {ron}"
    );
    assert!(
        ron.contains("flare_intensity: 400.0"),
        "the saved flare strength is wrong: {ron}"
    );
    assert!(ron.contains("dirt_intensity: 1.0"), "dirt not saved: {ron}");
    assert!(ron.contains("starburst: 4.0"), "starburst not saved: {ron}");
    assert!(ron.contains("after_dof: true"), "after_dof not saved: {ron}");

    let _ = std::fs::remove_dir_all(&project);
}

fn decode_rgba(bytes: &[u8]) -> Vec<u8> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("png header");
    let mut buf = vec![0; reader.output_buffer_size().expect("png output size")];
    let info = reader.next_frame(&mut buf).expect("png frame");
    buf.truncate(info.buffer_size());
    buf
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let bytes: Vec<u8> = s.bytes().filter(|c| *c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}
