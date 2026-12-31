// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol acceptance tests for tier-1 GPU physics render-fallback, platform picker,
//! lockstep `play.expect` guard, and zero-readback instanced debris `seeing.screenshot`
//! (`docs/specs/146-gpu-physics.md` §§ 1, 7, 8; `docs/specs/23-agent-native.md`; ADR-15690, ADR-15780).

use regia_agent::gpu_physics::GpuPhysicsResource;
use regia_agent::protocol::RpcError;
use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_app::prelude::*;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(res) => res,
        LocalReply::Pending(_) => panic!("dispatcher deferred immediate method {method}"),
    }
}

fn error_code(res: &Result<Value, RpcError>) -> String {
    res.as_ref()
        .err()
        .and_then(|e| e.data.as_ref())
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn agent_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins).insert_resource(AgentPermissions {
        config: AgentConfig {
            rate_limit_per_second: 10_000,
            heavy_rate_limit_per_second: 10_000,
            ..AgentConfig::default()
        },
        source: None,
    });
    app
}

/// Lockstep guard + `play.expect` row on `Mode::Strict`, `regia_detsim`, and `partner_game_sim`
/// worlds (spec 146 § 1, § 8; ADR-15780).
#[test]
fn agent_expect_row_covers_lockstep_refusal_on_all_lockstep_worlds() {
    let cases = [
        ("strict", GpuPhysicsResource::lockstep_strict()),
        ("detsim", GpuPhysicsResource::lockstep_detsim()),
        (
            "partner_game_sim",
            GpuPhysicsResource::lockstep_partner_game_sim(),
        ),
    ];

    for (label, resource) in cases {
        let mut app = agent_app();
        app.insert_resource(resource);

        // `gpu_physics.status` returns off / lockstep_refused without error.
        let status = match call(app.world_mut(), "gpu_physics.status", json!({})) {
            Ok(v) => v,
            Err(err) => panic!("{label}: gpu_physics.status errored: {err:?}"),
        };
        assert_eq!(status["mode"], json!("off"), "{label}: {status}");
        assert_eq!(status["reason"], json!("lockstep_refused"), "{label}: {status}");
        assert_eq!(status["body_cap"], json!(0), "{label}: {status}");
        assert_eq!(status["solver"], json!("xpbd_colored_gs"), "{label}: {status}");

        // Every mutating method fails with typed error code `lockstep_refused`.
        for (method, params) in [
            ("gpu_physics.set_mode", json!({ "mode": "gpu" })),
            ("gpu_physics.tag_body", json!({ "body": 0, "generation": 0 })),
            ("gpu_physics.untag_body", json!({ "body": 0, "generation": 0 })),
        ] {
            let resp = call(app.world_mut(), method, params);
            assert_eq!(
                error_code(&resp),
                "lockstep_refused",
                "{label}: {method} must fail with lockstep_refused, got {resp:?}"
            );
        }

        // `play.expect` row asserts lockstep refusal and zero GPU buffer allocations.
        let expect_val = match call(
            app.world_mut(),
            "play.expect",
            json!({
                "assertions": [
                    {
                        "name": "lockstep_mode_is_off",
                        "condition": { "resource": "GpuPhysics", "path": "mode", "op": "eq", "value": "off" }
                    },
                    {
                        "name": "lockstep_reason_is_refused",
                        "condition": { "resource": "GpuPhysics", "path": "reason", "op": "eq", "value": "lockstep_refused" }
                    },
                    {
                        "name": "lockstep_flag_is_true",
                        "condition": { "resource": "GpuPhysics", "path": "lockstep_refused", "op": "eq", "value": true }
                    },
                    {
                        "name": "lockstep_body_cap_is_zero",
                        "condition": { "resource": "GpuPhysics", "path": "body_cap", "op": "eq", "value": 0 }
                    },
                    {
                        "name": "lockstep_allocates_zero_buffers",
                        "condition": { "resource": "GpuPhysics", "path": "buffer_creations", "op": "eq", "value": 0 }
                    }
                ]
            }),
        ) {
            Ok(v) => v,
            Err(err) => panic!("{label}: play.expect errored: {err:?}"),
        };
        assert_eq!(
            expect_val["pass"],
            json!(true),
            "{label}: play.expect lockstep row failed: {expect_val}"
        );
        assert_eq!(expect_val["passed"], json!(5), "{label}: {expect_val}");
        assert_eq!(expect_val["failed"], json!(0), "{label}: {expect_val}");
    }
}

/// CPU fallback agent surface: without compute, `status` reports `cpu` / `compute_unavailable`,
/// forcing `gpu` fails with `compute_unavailable`, and forcing `cpu` succeeds with `forced`.
#[test]
fn agent_gpu_physics_cpu_fallback_and_config_query() {
    let mut app = agent_app();
    app.insert_resource(GpuPhysicsResource::fast_no_compute());

    let status = match call(app.world_mut(), "gpu_physics.status", json!({})) {
        Ok(v) => v,
        Err(err) => panic!("gpu_physics.status failed: {err:?}"),
    };
    assert_eq!(status["mode"], json!("cpu"), "{status}");
    assert_eq!(status["reason"], json!("compute_unavailable"), "{status}");
    assert_eq!(status["solver"], json!("xpbd_colored_gs"), "{status}");
    assert!(status["platform"].is_string(), "{status}");
    assert_eq!(status["pipeline"], json!("baseline"), "{status}");

    let gpu_err = call(app.world_mut(), "gpu_physics.set_mode", json!({ "mode": "gpu" }));
    assert_eq!(error_code(&gpu_err), "compute_unavailable");

    let cpu_ok = match call(app.world_mut(), "gpu_physics.set_mode", json!({ "mode": "cpu" })) {
        Ok(v) => v,
        Err(err) => panic!("set_mode(cpu) failed: {err:?}"),
    };
    assert_eq!(cpu_ok["mode"], json!("cpu"));
    assert_eq!(cpu_ok["reason"], json!("forced"));
}

#[cfg(feature = "experimental_gpu_physics")]
mod gpu_screenshot_tests {
    use std::sync::Arc;

    use regia_core::math::Vec3;
    use regia_phys_core::linalg::Vec3 as PhysVec3;
    use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World as PhysWorld, WorldDef};
    use regia_phys_gpu::gpu::{GpuBudget, GpuPhysicsDevice};
    use regia_phys_gpu::{GpuPhysicsTier, PickerConfig, WorldAuthority};
    use regia_render::{
        AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, LabVertex,
        MeshRenderer, PoseDrawConfig, PoseInstancedHandle, PostSettings, RenderDevice, RenderPlugin,
        RenderProfilePreset, RenderSettings, RuntimeRenderer,
    };
    use regia_scene::{GlobalTransform, Transform};
    use serde_json::{Value, json};

    use super::*;

    const W: u32 = 160;
    const H: u32 = 120;

    fn deterministic_settings() -> RenderSettings {
        let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
        settings.post = PostSettings::golden_deterministic();
        settings.profile.anti_aliasing = AntiAliasing::None;
        settings.profile.auto_exposure = false;
        settings.profile.bloom = false;
        settings.profile.depth_prepass = false;
        settings.profile.physical_atmosphere = false;
        settings.profile.volumetric_clouds = false;
        settings.profile.volumetric_fog = false;
        settings
    }

    fn decode_rgba(shot: &Value) -> Vec<u8> {
        let b64 = match shot["png_base64"].as_str() {
            Some(s) => s,
            None => panic!("missing png_base64 in screenshot: {shot}"),
        };
        let png = match base64_decode(b64) {
            Some(bytes) => bytes,
            None => panic!("invalid base64 in screenshot"),
        };
        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let mut reader = match decoder.read_info() {
            Ok(r) => r,
            Err(err) => panic!("png header: {err}"),
        };
        let buf_len = match reader.output_buffer_size() {
            Some(n) => n,
            None => panic!("png buffer size overflow"),
        };
        let mut buf = vec![0u8; buf_len];
        let info = match reader.next_frame(&mut buf) {
            Ok(i) => i,
            Err(err) => panic!("png decode: {err}"),
        };
        buf.truncate(info.buffer_size());
        assert_eq!(buf.len(), (W * H * 4) as usize);
        buf
    }

    fn base64_decode(input: &str) -> Option<Vec<u8>> {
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
        let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        if !bytes.len().is_multiple_of(4) {
            return None;
        }
        let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
        let (chunks, _) = bytes.as_chunks::<4>();
        for c in chunks {
            let a = val(c[0])?;
            let b = val(c[1])?;
            out.push((a << 2) | (b >> 4));
            if c[2] != b'=' {
                let d = val(c[2])?;
                out.push((b << 4) | (d >> 2));
                if c[3] != b'=' {
                    let e = val(c[3])?;
                    out.push((d << 6) | e);
                }
            }
        }
        Some(out)
    }

    fn differing_pixels(a: &[u8], b: &[u8]) -> usize {
        let (pa, _) = a.as_chunks::<4>();
        let (pb, _) = b.as_chunks::<4>();
        pa.iter().zip(pb.iter()).filter(|(x, y)| x != y).count()
    }

    fn take_screenshot(world: &mut World) -> Vec<u8> {
        let val = match call(
            world,
            "seeing.screenshot",
            json!({
                "target": "offscreen",
                "width": W,
                "height": H,
                "calibration": "neutral",
                "hud": false
            }),
        ) {
            Ok(v) => v,
            Err(err) => panic!("seeing.screenshot failed: {err:?}"),
        };
        decode_rgba(&val)
    }

    /// End-to-end screenshot check through `regia_agent`:
    /// 64 GPU-integrated debris bodies render directly from `GpuBodyBuffers` via
    /// `PoseInstancedPass` with ZERO GPU->CPU pose copies per frame, and visibly move across
    /// frames as GPU integration advances them.
    #[test]
    fn agent_screenshot_renders_gpu_debris_with_zero_pose_readbacks() {
        let mut app = agent_app();
        app.add_plugins(RenderPlugin { headless: true })
            .insert_resource(deterministic_settings())
            .insert_resource(Environment::new(false, 18_000.0).with_double_sided(true));

        let cam_tf = Transform::from_translation(Vec3::new(0.0, 0.0, 10.0));
        app.world_mut().spawn((
            cam_tf,
            GlobalTransform(cam_tf.compute_affine()),
            Camera {
                exposure_ev: Some(14.0),
                clear: ClearMode::Color([0.04, 0.06, 0.10, 1.0]),
                ..Camera::default()
            },
        ));
        let sun_tf = Transform::default();
        app.world_mut().spawn((
            sun_tf,
            GlobalTransform(sun_tf.compute_affine()),
            DirectionalLight {
                direction: [0.3, -0.8, -0.5],
                color: [1.0; 3],
                illuminance: 80_000.0,
                cast_shadows: false,
                static_shadow: false,
            },
        ));
        // Static backdrop mesh behind the debris plane so ExtractedFrame::is_renderable() is true.
        let backdrop_mesh = Arc::new(CpuMesh {
            vertices: [
                ([-12.0, -12.0, 0.0], [0.0, 1.0]),
                ([12.0, -12.0, 0.0], [1.0, 1.0]),
                ([12.0, 12.0, 0.0], [1.0, 0.0]),
                ([-12.0, 12.0, 0.0], [0.0, 0.0]),
            ]
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], uv))
            .to_vec(),
            indices: vec![0, 1, 2, 0, 2, 3],
        });
        let backdrop_tf = Transform::from_translation(Vec3::new(0.0, 0.0, -12.0));
        app.world_mut().spawn((
            backdrop_tf,
            GlobalTransform(backdrop_tf.compute_affine()),
            MeshRenderer::new(
                backdrop_mesh,
                Arc::new(CpuMaterial {
                    base_color: [0.02, 0.03, 0.05, 1.0],
                    unlit: true,
                    fog: false,
                    ..CpuMaterial::default()
                }),
            ),
        ));

        // Register PoseInstancedPass on the app's RuntimeRenderer (zero instances initially).
        let pose_handle = PoseInstancedHandle::new();
        {
            let mut runtime = app.world_mut().resource_mut::<RuntimeRenderer>();
            assert!(
                runtime.0.enable_pose_instanced(&pose_handle),
                "register pose_instanced pass"
            );
        }
        app.update();

        // Control screenshot with 0 debris instances.
        let control_img = take_screenshot(app.world_mut());

        // Share the exact RenderDevice between RenderPlugin and GpuPhysicsDevice.
        let shared_render_dev = app.world().resource::<RenderDevice>().clone();
        let gpu_dev = match GpuPhysicsDevice::from_render_device(shared_render_dev, GpuBudget::default()) {
            Ok(d) => d,
            Err(err) => panic!("GpuPhysicsDevice::from_render_device: {err}"),
        };

        let mut phys_world = PhysWorld::new(WorldDef {
            mode: Mode::Fast,
            gravity: PhysVec3::new(0.0, -25.0, 0.0),
            substeps: 1,
            ..WorldDef::default()
        });
        let mut bodies = Vec::with_capacity(64);
        for i in 0..64u32 {
            let col = (i % 8) as f32 - 3.5;
            let row = (i / 8) as f32 - 1.5;
            let id = match phys_world.create_body(&BodyDef::new(
                BodyType::Dynamic,
                PhysVec3::new(col * 0.9, row * 0.8 + 1.2, 0.0),
                ShapeDef::new(Shape::sphere(PhysVec3::ZERO, 0.25)),
            )) {
                Ok(id) => id,
                Err(err) => panic!("create debris body {i}: {err:?}"),
            };
            let generation = phys_world.body_generation(id).unwrap_or(0);
            bodies.push((id, generation));
        }

        let tier = GpuPhysicsTier::with_gpu_device(
            WorldAuthority::for_core_world(&phys_world),
            PickerConfig {
                substeps: 1,
                ..PickerConfig::default()
            },
            gpu_dev,
        );
        let draw_cfg = PoseDrawConfig {
            base_color: [0.95, 0.45, 0.12, 1.0],
            scale: [0.45, 0.45, 0.45],
            ..PoseDrawConfig::default()
        };
        app.insert_resource(GpuPhysicsResource::with_live_gpu(
            phys_world,
            tier,
            Some(pose_handle.clone()),
            draw_cfg,
        ));

        // Force GPU mode via agent protocol (runs on both lavapipe and discrete GPUs).
        let mode_val = match call(app.world_mut(), "gpu_physics.set_mode", json!({ "mode": "gpu" })) {
            Ok(v) => v,
            Err(err) => panic!("agent gpu_physics.set_mode(gpu) failed: {err:?}"),
        };
        assert_eq!(mode_val["mode"], json!("gpu"));
        assert_eq!(mode_val["reason"], json!("forced"));

        // Tag all 64 bodies through the agent protocol.
        for (slot_expected, &(id, generation)) in bodies.iter().enumerate() {
            let tag_val = match call(
                app.world_mut(),
                "gpu_physics.tag_body",
                json!({ "body": id.index(), "generation": generation }),
            ) {
                Ok(v) => v,
                Err(err) => panic!("agent gpu_physics.tag_body failed: {err:?}"),
            };
            assert_eq!(tag_val["slot"], json!(slot_expected));
        }

        // Step 1 GPU frame and bind pose buffers straight into PoseInstancedPass (no readback).
        {
            let mut res = app.world_mut().resource_mut::<GpuPhysicsResource>();
            if let Err(err) = res.step_and_bind(1.0 / 60.0) {
                panic!("step_and_bind frame 1: {err}");
            }
        }
        let frame1_img = take_screenshot(app.world_mut());

        // Verify zero GPU->CPU pose copies and 64 drawn instances via both handles and play.expect.
        let render_stats = pose_handle.stats();
        assert_eq!(
            render_stats.staging_copies, 0,
            "draw path staging_copies must be 0"
        );
        assert_eq!(render_stats.last_instance_count, 64, "all 64 debris slots drawn");
        assert!(render_stats.frames_drawn >= 1);

        let expect_val = match call(
            app.world_mut(),
            "play.expect",
            json!({
                "assertions": [
                    {
                        "name": "gpu_mode_active",
                        "condition": { "resource": "GpuPhysics", "path": "mode", "op": "eq", "value": "gpu" }
                    },
                    {
                        "name": "zero_pose_readback_copies",
                        "condition": { "resource": "GpuPhysics", "path": "staging_copies", "op": "eq", "value": 0 }
                    },
                    {
                        "name": "zero_double_stepped",
                        "condition": { "resource": "GpuPhysics", "path": "double_stepped", "op": "eq", "value": 0 }
                    }
                ]
            }),
        ) {
            Ok(v) => v,
            Err(err) => panic!("play.expect gpu check failed: {err:?}"),
        };
        assert_eq!(expect_val["pass"], json!(true), "{expect_val}");

        let diff_from_empty = differing_pixels(&control_img, &frame1_img);
        assert!(
            diff_from_empty >= 100,
            "expected >= 100 debris pixels vs empty control frame, got {diff_from_empty}"
        );

        // Advance 20 GPU frames under gravity: debris must visibly fall in the screenshot,
        // STILL with zero GPU->CPU pose readbacks.
        {
            let mut res = app.world_mut().resource_mut::<GpuPhysicsResource>();
            for _ in 0..20 {
                if let Err(err) = res.step_and_bind(1.0 / 60.0) {
                    panic!("step_and_bind fall: {err}");
                }
            }
        }
        let frame21_img = take_screenshot(app.world_mut());
        let diff_after_fall = differing_pixels(&frame1_img, &frame21_img);
        assert!(
            diff_after_fall >= 50,
            "expected debris to visibly move after 20 GPU steps, got {diff_after_fall} differing pixels"
        );
        assert_eq!(
            pose_handle.stats().staging_copies,
            0,
            "zero staging copies across 21 frames + screenshots"
        );
        let final_status = match call(app.world_mut(), "gpu_physics.status", json!({})) {
            Ok(v) => v,
            Err(err) => panic!("final status failed: {err:?}"),
        };
        assert_eq!(final_status["staging_copies"], json!(0), "{final_status}");
    }
}
