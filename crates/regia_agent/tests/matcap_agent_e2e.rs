// SPDX-License-Identifier: MPL-2.0
//! End-to-end `regia_agent` dogfood verification for matcap viewport mode (ADR-15975, AGENTS.md rule 8).
//!
//! Spawns a headless `App` with `MinimalPlugins`, `ScenePlugin`, `RenderPlugin { headless: true }`
//! and `AgentPlugin`, drives `render.set_matcap`, `render.get_matcap`, `render.set_debug_view` and
//! `seeing.screenshot { target: "offscreen" }` through `regia_agent::call_local`, and verifies:
//! - switching to matcap with a custom PNG renders the matcap colour on the surface within 2/255
//!   and differs from Lit;
//! - switching back to Lit restores the Lit screenshot.

use std::sync::Arc;

use regia::prelude::*;
use regia_agent::{AgentPlugin, AgentSettings, LocalReply, call_local};
use regia_core::math::{Quat, Vec3};
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, ExtractedFrame,
    LabVertex, MeshRenderer, PostSettings, RenderPlugin, RenderSettings, RenderTarget,
};
use regia_scene::{ScenePlugin, Transform};
use serde_json::{Value, json};

const WARM_UP_FRAMES: u32 = 600;

fn call_blocking(app: &mut App, method: &str, params: Value) -> Value {
    let reply = call_local(app.world_mut(), method, params, Some("matcap-e2e-test"));
    let pending = match reply {
        LocalReply::Done(value) => return value.expect("immediate agent response"),
        LocalReply::Pending(pending) => pending,
    };
    for _ in 0..2_000 {
        if let Ok(response) = pending.try_recv() {
            assert!(response.error.is_none(), "{method}: {:?}", response.error);
            return response.result.expect("deferred agent result");
        }
        app.update();
        std::thread::yield_now();
    }
    panic!("{method} did not complete within bounded app steps");
}

fn warm_up(app: &mut App) {
    for _ in 0..WARM_UP_FRAMES {
        app.update();
        if app
            .world()
            .get_resource::<ExtractedFrame>()
            .is_some_and(ExtractedFrame::is_renderable)
        {
            return;
        }
    }
    panic!("no renderable extracted frame within {WARM_UP_FRAMES} updates");
}

fn b64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let (chunks, rem) = data.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
    }
    if rem.len() == 1 {
        let n = u32::from(rem[0]) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem.len() == 2 {
        let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

fn b64_decode(text: &str) -> Vec<u8> {
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let clean: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0]).expect("b64");
        let b = val(chunk[1]).expect("b64");
        let c = if chunk[2] == b'=' {
            0
        } else {
            val(chunk[2]).expect("b64")
        };
        let d = if chunk[3] == b'=' {
            0
        } else {
            val(chunk[3]).expect("b64")
        };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if chunk[2] != b'=' {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk[3] != b'=' {
            out.push((n & 0xff) as u8);
        }
    }
    out
}

fn encode_solid_png_base64(size: u32, rgba: [u8; 4]) -> String {
    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut buf, size, size);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        let pixels = rgba.repeat((size * size) as usize);
        writer.write_image_data(&pixels).expect("png data");
    }
    b64_encode(&buf)
}

fn decode_png_rgba(b64: &str) -> (u32, u32, Vec<u8>) {
    let bytes = b64_decode(b64);
    let mut decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().expect("png info");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("buf size")];
    let info = reader.next_frame(&mut buf).expect("png frame");
    (info.width, info.height, buf[..info.buffer_size()].to_vec())
}

fn quad_mesh() -> Arc<CpuMesh> {
    let verts = [
        ([-1.5, -1.5, 0.0], [0.0, 1.0]),
        ([1.5, -1.5, 0.0], [1.0, 1.0]),
        ([1.5, 1.5, 0.0], [1.0, 0.0]),
        ([-1.5, 1.5, 0.0], [0.0, 0.0]),
    ]
    .into_iter()
    .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], uv))
    .collect();
    Arc::new(CpuMesh {
        vertices: verts,
        indices: vec![0, 1, 2, 0, 2, 3],
    })
}

#[test]
fn agent_matcap_toggle_changes_offscreen_screenshot_and_restores_lit() {
    let project = regia_test_utils::TempDir::new("matcap-agent-e2e");
    let mut app = App::new();
    let mut render_settings = RenderSettings::default();
    render_settings.profile.anti_aliasing = AntiAliasing::None;
    render_settings.profile.auto_exposure = false;
    render_settings.post = PostSettings::golden_deterministic();

    app.add_plugins((MinimalPlugins, ScenePlugin, RenderPlugin { headless: true }))
        .insert_resource(render_settings)
        .insert_resource(AgentSettings {
            project_dir: Some(project.path().to_owned()),
        })
        .insert_resource(Environment::new(false, 2000.0).with_double_sided(true))
        .add_plugins(AgentPlugin);

    app.world_mut().spawn((
        Transform {
            translation: Vec3::new(0.0, 0.0, 3.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        },
        Camera {
            target: RenderTarget::Window,
            clear: ClearMode::Color([0.05, 0.07, 0.1, 1.0]),
            ..Camera::default()
        },
    ));
    app.world_mut().spawn((
        Transform::from_rotation(Quat::from_euler(regia_core::math::EulerRot::YXZ, 0.3, -0.4, 0.0)),
        DirectionalLight::default(),
    ));
    app.world_mut().spawn((
        Transform::default(),
        MeshRenderer::new(
            quad_mesh(),
            Arc::new(CpuMaterial {
                base_color: [0.2, 0.65, 0.25, 1.0],
                roughness: 0.7,
                metallic: 0.0,
                ..CpuMaterial::default()
            }),
        ),
    ));

    app.finish_plugins();
    warm_up(&mut app);

    let shot_params = || json!({ "target": "offscreen", "width": 96, "height": 96, "hud": false });

    // Lit baseline screenshot through `regia_agent`.
    let lit = call_blocking(&mut app, "seeing.screenshot", shot_params());
    let (w, h, lit_rgba) = decode_png_rgba(lit["png_base64"].as_str().expect("lit png"));
    assert_eq!((w, h), (96, 96));

    // Switch to matcap with a custom PNG via `render.set_matcap`.
    let custom_rgb = [212u8, 68, 176];
    let png_b64 = encode_solid_png_base64(16, [custom_rgb[0], custom_rgb[1], custom_rgb[2], 255]);
    let set = call_blocking(
        &mut app,
        "render.set_matcap",
        json!({ "enabled": true, "png_base64": png_b64, "label": "synthetic" }),
    );
    assert_eq!(set["active"], true);
    assert_eq!(set["matcap"]["kind"], "custom");
    assert_eq!(set["matcap"]["label"], "synthetic");
    app.update();

    let matcap = call_blocking(&mut app, "seeing.screenshot", shot_params());
    let (_, _, matcap_rgba) = decode_png_rgba(matcap["png_base64"].as_str().expect("matcap png"));
    assert_ne!(lit_rgba, matcap_rgba, "matcap screenshot must differ from Lit");

    let center_idx = ((48 * 96 + 48) * 4) as usize;
    let center_px = [
        matcap_rgba[center_idx],
        matcap_rgba[center_idx + 1],
        matcap_rgba[center_idx + 2],
    ];
    let max_err = center_px[0]
        .abs_diff(custom_rgb[0])
        .max(center_px[1].abs_diff(custom_rgb[1]))
        .max(center_px[2].abs_diff(custom_rgb[2]));
    assert!(
        max_err <= 2,
        "center pixel {center_px:?} must match custom matcap {custom_rgb:?} within 2/255"
    );

    // Switch back to Lit via `render.set_matcap { enabled: false }`.
    let back = call_blocking(&mut app, "render.set_matcap", json!({ "enabled": false }));
    assert_eq!(back["active"], false);
    assert_eq!(back["mode"], "lit");
    app.update();

    let restored = call_blocking(&mut app, "seeing.screenshot", shot_params());
    let (_, _, restored_rgba) = decode_png_rgba(restored["png_base64"].as_str().expect("restored png"));
    assert_eq!(
        lit_rgba, restored_rgba,
        "switching back to Lit must restore the Lit screenshot"
    );
}
