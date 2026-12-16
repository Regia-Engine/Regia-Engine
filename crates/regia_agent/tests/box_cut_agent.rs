// SPDX-License-Identifier: MPL-2.0
//! Headless agent-protocol check for runtime box-cut chunks: spawns a broken unit with no cooked
//! fracture set, waits via `play.wait_until` until the background cut set is cached, verifies
//! `destruction.box_cut_stats` and `physics.destruction_draw`, and captures an offscreen screenshot.

use std::sync::Arc;
use std::time::Duration;

use regia::prelude::*;
use regia_agent::{AgentPlugin, AgentSettings, LocalReply, call_local};
use regia_core::math::{Quat, Vec3};
use regia_framework::destruction_draw::{
    BoxCutCache, BoxCutPart, BreakHeat, DestructionDrawPlugin, HeatSteps, HostChunk, HostChunkHeat, PieceBox,
};
use regia_render::{
    Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, Environment, ExtractedFrame, LabVertex,
    MeshRenderer, RenderPlugin, RenderTarget,
};
use regia_scene::{ScenePlugin, Transform};
use serde_json::{Value, json};

/// Most app updates before the first renderable extracted frame (it comes within a few).
const WARM_UP_FRAMES: u32 = 600;

fn call_blocking(app: &mut App, method: &str, params: Value) -> Value {
    let reply = call_local(app.world_mut(), method, params, Some("box-cut-agent-test"));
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

fn intact_hull_mesh() -> Arc<CpuMesh> {
    let lo = Vec3::new(-1.0, -0.5, -0.8);
    let hi = Vec3::new(1.0, 0.5, 0.8);
    let faces: [([Vec3; 4], Vec3); 6] = [
        (
            [
                Vec3::new(lo.x, lo.y, hi.z),
                Vec3::new(hi.x, lo.y, hi.z),
                Vec3::new(hi.x, hi.y, hi.z),
                Vec3::new(lo.x, hi.y, hi.z),
            ],
            Vec3::Z,
        ),
        (
            [
                Vec3::new(hi.x, lo.y, lo.z),
                Vec3::new(lo.x, lo.y, lo.z),
                Vec3::new(lo.x, hi.y, lo.z),
                Vec3::new(hi.x, hi.y, lo.z),
            ],
            Vec3::NEG_Z,
        ),
        (
            [
                Vec3::new(hi.x, lo.y, hi.z),
                Vec3::new(hi.x, lo.y, lo.z),
                Vec3::new(hi.x, hi.y, lo.z),
                Vec3::new(hi.x, hi.y, hi.z),
            ],
            Vec3::X,
        ),
        (
            [
                Vec3::new(lo.x, lo.y, lo.z),
                Vec3::new(lo.x, lo.y, hi.z),
                Vec3::new(lo.x, hi.y, hi.z),
                Vec3::new(lo.x, hi.y, lo.z),
            ],
            Vec3::NEG_X,
        ),
        (
            [
                Vec3::new(lo.x, hi.y, hi.z),
                Vec3::new(hi.x, hi.y, hi.z),
                Vec3::new(hi.x, hi.y, lo.z),
                Vec3::new(lo.x, hi.y, lo.z),
            ],
            Vec3::Y,
        ),
        (
            [
                Vec3::new(lo.x, lo.y, lo.z),
                Vec3::new(hi.x, lo.y, lo.z),
                Vec3::new(hi.x, lo.y, hi.z),
                Vec3::new(lo.x, lo.y, hi.z),
            ],
            Vec3::NEG_Y,
        ),
    ];
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    for (quad, normal) in faces {
        let base = vertices.len() as u32;
        for (i, &pos) in quad.iter().enumerate() {
            vertices.push(LabVertex::from_pos_normal_uv(
                pos.to_array(),
                normal.to_array(),
                uvs[i],
            ));
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    Arc::new(CpuMesh { vertices, indices })
}

/// An upward-facing floor quad below the hull, so the frame before the cut has a mesh to draw:
/// offscreen capture answers `F0011` for a frame with no extracted mesh.
fn floor_mesh() -> Arc<CpuMesh> {
    let y = -0.6;
    let corners = [
        Vec3::new(-4.0, y, 2.0),
        Vec3::new(4.0, y, 2.0),
        Vec3::new(4.0, y, -4.0),
        Vec3::new(-4.0, y, -4.0),
    ];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let vertices = corners
        .iter()
        .zip(uvs)
        .map(|(pos, uv)| LabVertex::from_pos_normal_uv(pos.to_array(), Vec3::Y.to_array(), uv))
        .collect();
    Arc::new(CpuMesh {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
    })
}

/// Steps the app until extraction has produced a frame with a view and a mesh.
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

#[test]
fn headless_agent_waits_for_box_cut_cache_and_screenshots_unit() {
    let project = regia_test_utils::TempDir::new("box-cut-agent");
    let mut app = App::new();
    // ScenePlugin propagates `GlobalTransform`, which extraction reads for the camera and for the
    // chunk draws spawned as children of each `HostChunk`.
    app.add_plugins((MinimalPlugins, ScenePlugin, RenderPlugin { headless: true }))
        .insert_resource(AgentSettings {
            project_dir: Some(project.path().to_owned()),
        })
        .insert_resource(HeatSteps { levels: 8 })
        .insert_resource(Environment::new(false, 2000.0).with_double_sided(false))
        .add_plugins((AgentPlugin, DestructionDrawPlugin));

    app.world_mut().spawn((
        Transform {
            translation: Vec3::new(0.0, 0.8, 4.2),
            rotation: Quat::from_rotation_x(-0.18),
            scale: Vec3::ONE,
        },
        Camera {
            target: RenderTarget::Window,
            clear: ClearMode::Color([0.05, 0.07, 0.1, 1.0]),
            ..Camera::default()
        },
    ));
    app.world_mut().spawn((
        Transform::from_rotation(Quat::from_euler(regia_core::math::EulerRot::YXZ, 0.5, -0.7, 0.0)),
        DirectionalLight::default(),
    ));
    app.world_mut().spawn((
        Transform::default(),
        MeshRenderer::new(
            floor_mesh(),
            Arc::new(CpuMaterial {
                base_color: [0.35, 0.35, 0.33, 1.0],
                roughness: 0.9,
                ..CpuMaterial::default()
            }),
        ),
    ));

    // Spawn two broken host chunks with no cooked fracture set registered yet. `MinimalPlugins`
    // runs on wall-clock time, so the cooling window is long enough to outlast warm-up and the
    // background cut on a slow software rasterizer; `hot_cuts` below counts still-hot cut draws.
    app.world_mut().resource_mut::<HostChunkHeat>().0.insert(
        "unit_box_cut".into(),
        BreakHeat {
            heat_emissive: [1.0, 0.3, 0.04],
            heat_seconds: 600.0,
        },
    );
    app.world_mut().spawn((
        HostChunk {
            asset: "unit_box_cut".into(),
            chunk: 0,
            lod: 0,
            broken_at: Duration::ZERO,
        },
        Transform {
            translation: Vec3::new(-0.35, 0.0, 0.0),
            rotation: Quat::from_rotation_y(0.35),
            scale: Vec3::ONE,
        },
    ));
    app.world_mut().spawn((
        HostChunk {
            asset: "unit_box_cut".into(),
            chunk: 1,
            lod: 0,
            broken_at: Duration::ZERO,
        },
        Transform {
            translation: Vec3::new(0.35, 0.0, 0.0),
            rotation: Quat::from_rotation_y(-0.35),
            scale: Vec3::ONE,
        },
    ));

    app.finish_plugins();
    // Before requesting the cut, the scene renders only the floor and the background.
    warm_up(&mut app);
    let before = call_blocking(
        &mut app,
        "seeing.screenshot",
        json!({ "target": "offscreen", "width": 160, "height": 90, "hud": false }),
    );
    let before_png = before["png_base64"].as_str().expect("before png").to_owned();

    // Queue the box cut on the background worker for the unit with no fracture set.
    let hull_mat = Arc::new(CpuMaterial {
        base_color: [0.2, 0.55, 0.85, 1.0],
        roughness: 0.45,
        ..CpuMaterial::default()
    });
    let parts = vec![BoxCutPart::new(intact_hull_mesh(), hull_mat)];
    let boxes = vec![
        PieceBox::axis_aligned(Vec3::new(-0.5, 0.0, 0.0), Vec3::new(0.5, 0.6, 0.9)),
        PieceBox::axis_aligned(Vec3::new(0.5, 0.0, 0.0), Vec3::new(0.5, 0.6, 0.9)),
    ];
    app.world_mut().resource_mut::<BoxCutCache>().request_for_asset(
        "unit_box_cut",
        "hull_intact",
        0,
        parts,
        boxes,
    );

    // Wait over the agent protocol until the set lands in BoxCutCache.
    let waited = call_blocking(
        &mut app,
        "play.wait_until",
        json!({
            "condition": {
                "all": [
                    { "resource": "BoxCutCache", "path": "sets_cached", "op": "gte", "value": 1 },
                    { "resource": "BoxCutCache", "path": "pending", "op": "eq", "value": 0 }
                ]
            }
        }),
    );
    assert_eq!(waited["satisfied"], true, "{waited}");

    let stats = call_blocking(&mut app, "destruction.box_cut_stats", json!({}));
    assert_eq!(stats["sets_cached"], 1, "{stats}");
    assert_eq!(stats["pending"], 0, "{stats}");
    assert!(stats["triangles"].as_u64().is_some_and(|t| t > 0), "{stats}");
    assert!(
        stats["last_cut_ms"].as_f64().is_some_and(|ms| ms >= 0.0),
        "{stats}"
    );
    assert!(stats["pinned_keys"].as_u64().is_some_and(|k| k > 0), "{stats}");

    // Advance one frame so spawned HostChunkDraw entities are extracted cleanly.
    app.update();
    let draw = call_blocking(&mut app, "physics.destruction_draw", json!({}));
    assert_eq!(draw["host"]["chunks"], 2, "{draw}");
    assert_eq!(draw["host"]["surface_draws"], 2, "{draw}");
    assert_eq!(draw["host"]["cut_draws"], 2, "{draw}");
    assert_eq!(draw["host"]["hot_cuts"], 2, "{draw}");

    let after = call_blocking(
        &mut app,
        "seeing.screenshot",
        json!({ "target": "offscreen", "width": 160, "height": 90, "hud": false }),
    );
    assert_eq!(after["width"], 160);
    assert_eq!(after["height"], 90);
    let after_png = after["png_base64"].as_str().expect("after png");
    assert!(!after_png.is_empty());
    assert_ne!(
        before_png, after_png,
        "box-cut chunks must render visibly into the offscreen frame"
    );
}
