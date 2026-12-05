// SPDX-License-Identifier: MPL-2.0
//! Spec 23 § 3.4 on the runtime `seeing.screenshot` (ADR-9461), headless on lavapipe through the
//! WebSocket dispatcher: the `labels` overlay draws entity names and the `selection` overlay
//! outlines the chosen entities, both diffed against the same capture with overlays off (no
//! golden).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use regia::prelude::*;
use regia_agent::client::Client;
use regia_agent::endpoint;
use regia_core::math::Vec3;
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, Environment, LabVertex, MeshRenderer,
    PostSettings, RenderPlugin, RenderProfilePreset, RenderSettings,
};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

/// Hang guards only: nothing asserts on time.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(300);
const CALL_TIMEOUT_MS: u64 = 120_000;
/// `regia_agent::seeing_marks::SELECTION_COLOR`, inlined so the file does not depend on the
/// module's exports; `colors_match_the_library` in the module's tests pins them.
const SELECTION_COLOR: [u8; 4] = [255, 64, 200, 255];
/// `regia_agent::seeing_marks::LABEL_COLOR`.
const LABEL_COLOR: [u8; 4] = [255, 255, 255, 255];
/// `regia_agent::seeing_marks::LABEL_BACKING`.
const LABEL_BACKING: [u8; 4] = [16, 16, 16, 255];
const W: u32 = 160;
const H: u32 = 120;

fn call(client: &mut Client, method: &str, params: Value) -> Value {
    match client.call(method, params) {
        Ok(value) => value,
        Err(err) => panic!("{method} failed: {err:?}"),
    }
}

fn quad(color: [f32; 4]) -> (Arc<CpuMesh>, Arc<CpuMaterial>) {
    let n = [0.0, 0.0, 1.0];
    let mesh = Arc::new(CpuMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([-0.3, -0.3, 0.0], n, [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([0.3, -0.3, 0.0], n, [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([0.3, 0.3, 0.0], n, [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([-0.3, 0.3, 0.0], n, [0.0, 1.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
    });
    let material = Arc::new(CpuMaterial {
        base_color: color,
        roughness: 0.6,
        metallic: 0.0,
        ..CpuMaterial::default()
    });
    (mesh, material)
}

fn deterministic_settings() -> RenderSettings {
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    settings.profile.depth_prepass = false;
    settings
}

fn decode(shot: &Value) -> Vec<u8> {
    let png = base64_decode(shot["png_base64"].as_str().expect("png_base64")).expect("base64");
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let mut reader = decoder.read_info().expect("png header");
    let mut buf = vec![0; reader.output_buffer_size().expect("size")];
    let info = reader.next_frame(&mut buf).expect("frame");
    buf.truncate(info.buffer_size());
    assert_eq!(buf.len(), (W * H * 4) as usize, "RGBA8 {W}x{H}");
    buf
}

/// Pixels that differ, and the x range of those whose new value is `color`.
fn changes(with: &[u8], without: &[u8], color: [u8; 4]) -> (usize, Option<(u32, u32)>) {
    let mut differ = 0;
    let mut range: Option<(u32, u32)> = None;
    for (i, (p, q)) in with.chunks(4).zip(without.chunks(4)).enumerate() {
        if p != q {
            differ += 1;
            if p == color {
                let x = i as u32 % W;
                range = Some(range.map_or((x, x), |(lo, hi)| (lo.min(x), hi.max(x))));
            }
        }
    }
    (differ, range)
}

/// Every changed pixel is one of `colors`.
fn only_colors(with: &[u8], without: &[u8], colors: &[[u8; 4]]) -> bool {
    with.chunks(4)
        .zip(without.chunks(4))
        .filter(|(p, q)| p != q)
        .all(|(p, _)| colors.iter().any(|c| c.as_slice() == p))
}

#[test]
fn selection_and_labels_overlays_draw_over_the_runtime_capture() {
    let project = regia_test_utils::unique_temp_dir("agent-seeing-marks");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        regia_agent::AgentPlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.clone()),
    })
    .insert_resource(deterministic_settings())
    .insert_resource(Environment {
        ibl: false,
        ambient_lux: 18_000.0,
        double_sided: true,
    });
    let eye = Transform::from_translation(Vec3::new(0.0, 0.0, 3.0));
    app.world_mut().spawn((
        eye,
        GlobalTransform(eye.compute_affine()),
        Camera {
            exposure_ev: Some(14.0),
            clear: ClearMode::Color([0.05, 0.07, 0.12, 1.0]),
            ..Camera::default()
        },
    ));
    // Two named quads, left and right of the center.
    for (name, x, color) in [
        ("Left", -0.8, [0.9, 0.45, 0.1, 1.0]),
        ("Right", 0.8, [0.1, 0.3, 0.9, 1.0]),
    ] {
        let (mesh, material) = quad(color);
        let at = Transform::from_translation(Vec3::new(x, -0.2, 0.0));
        app.world_mut().spawn((
            at,
            GlobalTransform(at.compute_affine()),
            regia_scene::components::Name::new(name),
            MeshRenderer::new(mesh, material),
        ));
    }

    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let agent_dir = endpoint::agent_dir(&project);
    let script = std::thread::spawn(move || {
        let deadline = Instant::now() + SCRIPT_TIMEOUT;
        let mut client = None;
        while Instant::now() < deadline {
            if let Ok((advertised, _)) = endpoint::read(&agent_dir)
                && let Ok(token) = std::fs::read_to_string(agent_dir.join("token"))
                && let Ok(connected) = Client::connect(&advertised.url, token.trim())
            {
                client = Some(connected);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut client = client.expect("agent endpoint");
        call(
            &mut client,
            "play.pause",
            json!({ "timeout_ms": CALL_TIMEOUT_MS }),
        );
        call(
            &mut client,
            "play.step",
            json!({ "frames": 2, "timeout_ms": CALL_TIMEOUT_MS }),
        );
        let shot = |client: &mut Client, extra: Value| -> Value {
            let mut params = json!({
                "target": "offscreen", "width": W, "height": H, "hud": false,
                "calibration": "neutral", "timeout_ms": CALL_TIMEOUT_MS,
            });
            if let (Some(p), Value::Object(extra)) = (params.as_object_mut(), extra) {
                p.extend(extra);
            }
            call(client, "seeing.screenshot", params)
        };
        let plain = decode(&shot(&mut client, json!({})));

        // 1. Labels: both names, white glyphs on dark boxes; nothing else changes.
        let reply = shot(&mut client, json!({ "overlays": ["labels"] }));
        assert_eq!(reply["marks"]["labels"], json!(2), "{reply}");
        let labelled = decode(&reply);
        let (changed, glyphs) = changes(&labelled, &plain, LABEL_COLOR);
        assert!(changed > 100, "labels drew {changed} pixels");
        let written = reply["overlay_pixels"].as_u64().expect("overlay_pixels");
        assert!(
            written >= changed as u64,
            "{written} written, {changed} changed: {reply}"
        );
        let (lo, hi) = glyphs.expect("glyph pixels");
        assert!(lo < W / 2 && hi > W / 2, "a label on each side: {lo}..{hi}");
        assert!(only_colors(&labelled, &plain, &[LABEL_COLOR, LABEL_BACKING]));

        // 2. Selection by name: one outline, right of the center only.
        let reply = shot(
            &mut client,
            json!({ "overlays": ["selection"], "selection": ["Right"] }),
        );
        assert_eq!(reply["marks"]["outlines"], json!(1), "{reply}");
        let selected = decode(&reply);
        let (changed, outline) = changes(&selected, &plain, SELECTION_COLOR);
        assert!(changed > 40, "the outline drew {changed} pixels");
        let (lo, _) = outline.expect("outline pixels");
        assert!(lo > W / 2, "the outline is around Right: from x {lo}");
        assert!(only_colors(&selected, &plain, &[SELECTION_COLOR]));

        // 3. An unknown name is F0003. `grid` is a served runtime overlay (ADR-7217; it answered
        //    F0013 when this test was written) and the marks compose with it: labels over the grid
        //    change only label pixels against the grid alone.
        let missing = client
            .call(
                "seeing.screenshot",
                json!({ "target": "offscreen", "overlays": ["selection"], "selection": ["Nobody"],
                        "timeout_ms": CALL_TIMEOUT_MS }),
            )
            .expect_err("no entity is named Nobody");
        assert!(format!("{missing:?}").contains("F0003"), "{missing:?}");
        let grid_reply = shot(&mut client, json!({ "overlays": ["grid"] }));
        assert!(grid_reply["overlay_pixels"].as_u64().is_some(), "{grid_reply}");
        let grid = decode(&grid_reply);
        let both = shot(&mut client, json!({ "overlays": ["grid", "labels"] }));
        assert_eq!(both["marks"]["labels"], json!(2), "{both}");
        let (changed, _) = changes(&decode(&both), &grid, LABEL_COLOR);
        assert!(changed > 100, "labels over the grid drew {changed} pixels");
        assert!(only_colors(&decode(&both), &grid, &[LABEL_COLOR, LABEL_BACKING]));
        flag.store(true, Ordering::Relaxed);
    });
    app.finish_plugins();
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    while !done.load(Ordering::Relaxed) && !script.is_finished() && Instant::now() < deadline {
        app.update();
    }
    let joined = script.join();
    let _ = std::fs::remove_dir_all(&project);
    joined.expect("script finished");
    assert!(done.load(Ordering::Relaxed), "script timed out");
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a' + 26) as u32,
            b'0'..=b'9' => (c - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let bytes: Vec<u8> = s.bytes().filter(|c| *c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= val(c)? << (18 - 6 * i);
        }
        out.push((acc >> 16) as u8);
        if chunk.len() > 2 {
            out.push((acc >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(acc as u8);
        }
    }
    Some(out)
}
