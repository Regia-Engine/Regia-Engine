// SPDX-License-Identifier: MPL-2.0
//! CPU time of the per-frame prep work before `render_into`.
//!
//! The rows are the prep costs a render performance review found: `extract_frame` (meshes,
//! skin palettes, lights, the enclosure copy), `ExtractedFrame::frame_scene` per view (with the
//! enclosure trace), the window-view lookups, `gi_proxy_disabled_keys`, the froxel overflow scan
//! and the outdoor `Debug` key. Only public API is used, so the same file times the base and the
//! fix: build it in both trees and run the two binaries interleaved on one machine.
//!
//! The test always checks the answers (mesh count, keys, view order, overflow), so a debug
//! `cargo test` run proves the fixes keep them. The timing loop only runs when
//! `REGIA_PREP_BENCH=1` (one short iteration otherwise), and it prints the timings: no
//! wall-clock budget is asserted.
//!
//! ```text
//! REGIA_PREP_BENCH=1 cargo test --release -p regia_render --test prep_cpu_bench -- --nocapture
//! ```
//!
//! No GPU.

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_render::{
    Camera, CpuMaterial, CpuMesh, DirectionalLight, EnclosureScene, ExtractedFrame, ExtractedTarget,
    FogVolume, JointMatrix, LabLocalLight, LabVertex, LightDropWarnings, LightView, LodViewport,
    MeshRenderer, PointLight, RenderProfilePreset, RenderSettings, RenderTarget, SkinJoints, SpotLight,
    VolumetricFogSettings, assign_clusters, extract_frame, hollow_box,
};
use regia_scene::Transform;
use regia_scene::propagate::propagate_transforms;

/// Draws in the mesh world (a 4096-draw scene).
const DRAWS: usize = 4096;
/// Distinct mesh `Arc`s among them (instances share one, as kit pieces do).
const DISTINCT_MESHES: usize = 512;
/// Distinct material `Arc`s.
const DISTINCT_MATERIALS: usize = 64;
/// Skinned characters and their joints (a full character palette).
const SKINS: usize = 64;
const JOINTS: usize = 48;
/// Point and spot lights of the light world.
const POINTS: usize = 128;
const SPOTS: usize = 64;
/// Uploaded lights and the mobile per-cluster cap of the froxel scan row.
const CLUSTER_LIGHTS: usize = 160;
const MAX_PER_CLUSTER: u32 = 16;

fn timing_on() -> bool {
    std::env::var_os("REGIA_PREP_BENCH").is_some_and(|v| v == "1")
}

/// Median, p10 and p90 of `samples` samples of `inner` calls of `f`, in ns per call.
fn bench(name: &str, inner: usize, mut f: impl FnMut()) {
    let samples = if timing_on() { 41 } else { 1 };
    let inner = if timing_on() { inner } else { 1 };
    // Warm caches and allocator size classes.
    for _ in 0..inner.min(8) {
        f();
    }
    let mut per_call: Vec<f64> = (0..samples)
        .map(|_| {
            let started = Instant::now();
            for _ in 0..inner {
                f();
            }
            started.elapsed().as_nanos() as f64 / inner as f64
        })
        .collect();
    per_call.sort_by(f64::total_cmp);
    let at = |q: f64| per_call[((per_call.len() - 1) as f64 * q).round() as usize];
    eprintln!(
        "prep_cpu_bench {name} median_ns={:.0} p10_ns={:.0} p90_ns={:.0} samples={samples} inner={inner}",
        at(0.5),
        at(0.1),
        at(0.9)
    );
}

/// A unit cube, `salt` nudging one vertex so each distinct mesh has its own data.
fn cube(salt: usize) -> CpuMesh {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]),
    ];
    for (n, u, v) in faces {
        let base = vertices.len() as u32;
        for (su, sv) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            let p = [
                0.5 * (n[0] + su * u[0] + sv * v[0]),
                0.5 * (n[1] + su * u[1] + sv * v[1]),
                0.5 * (n[2] + su * u[2] + sv * v[2]) + salt as f32 * 1e-6,
            ];
            vertices.push(LabVertex::from_pos_normal_uv(
                p,
                n,
                [0.5 * (su + 1.0), 0.5 * (sv + 1.0)],
            ));
        }
        indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    CpuMesh { vertices, indices }
}

fn base_app() -> App {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopHigh));
    app.insert_resource(LodViewport {
        width: 1920,
        height: 1080,
    });
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_systems(Render, extract_frame);
    app
}

/// Two window cameras (split screen, orders 1 and 0) and one texture camera.
fn spawn_cameras(app: &mut App) {
    for (x, order) in [(0.0f32, 1), (4.0, 0)] {
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(x, 2.0, 30.0)),
            Camera {
                order,
                ..Camera::default()
            },
        ));
    }
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 10.0, 10.0)),
        Camera {
            target: RenderTarget::Texture { asset_id: 7 },
            ..Camera::default()
        },
    ));
}

fn mesh_app() -> App {
    let mut app = base_app();
    spawn_cameras(&mut app);
    let meshes: Vec<Arc<CpuMesh>> = (0..DISTINCT_MESHES).map(|i| Arc::new(cube(i))).collect();
    let materials: Vec<Arc<CpuMaterial>> = (0..DISTINCT_MATERIALS)
        .map(|i| {
            Arc::new(CpuMaterial {
                base_color: [0.2 + i as f32 / 100.0, 0.5, 0.5, 1.0],
                ..CpuMaterial::default()
            })
        })
        .collect();
    for index in 0..DRAWS {
        let (x, z) = ((index % 64) as f32 * 2.0, (index / 64) as f32 * -2.0);
        let mut renderer = MeshRenderer::new(
            Arc::clone(&meshes[index % DISTINCT_MESHES]),
            Arc::clone(&materials[index % DISTINCT_MATERIALS]),
        );
        // Layer 1 on every eighth draw: the second view's mask still sees it (default mask).
        renderer.layer = u32::from(index % 8 == 0);
        app.world_mut()
            .spawn((Transform::from_translation(Vec3::new(x, 0.0, z)), renderer));
    }
    app
}

fn skin_app() -> App {
    let mut app = base_app();
    spawn_cameras(&mut app);
    let mesh = Arc::new(cube(0));
    let material = Arc::new(CpuMaterial::default());
    for skin in 0..SKINS {
        let palette = (0..JOINTS)
            .map(|joint| JointMatrix::translation(skin as f32, joint as f32 * 0.01, 0.0))
            .collect();
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(skin as f32, 0.0, 0.0)),
            MeshRenderer::new(Arc::clone(&mesh), Arc::clone(&material)),
            SkinJoints { palette },
        ));
    }
    app
}

fn light_app() -> App {
    let mut app = base_app();
    spawn_cameras(&mut app);
    app.world_mut().spawn((
        Transform::default(),
        MeshRenderer::new(Arc::new(cube(0)), Arc::new(CpuMaterial::default())),
    ));
    for index in 0..POINTS {
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(
                (index % 16) as f32 * 3.0,
                2.0,
                (index / 16) as f32 * -3.0,
            )),
            PointLight {
                color: [1.0, 0.9, 0.8],
                intensity: 800.0,
                radius: 10.0,
                ..PointLight::default()
            },
        ));
    }
    for index in 0..SPOTS {
        app.world_mut().spawn((
            Transform {
                translation: Vec3::new((index % 8) as f32 * 4.0, 4.0, (index / 8) as f32 * -4.0),
                rotation: Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2),
                ..Transform::default()
            },
            SpotLight {
                intensity: 2000.0,
                range: 12.0,
                inner_angle: 0.3,
                outer_angle: 0.6,
                ..SpotLight::default()
            },
        ));
    }
    app.insert_resource(VolumetricFogSettings {
        density: 0.02,
        ..VolumetricFogSettings::default()
    });
    app
}

/// A shell the eyes are outside of: every `frame_scene` traces its six rays.
fn enclosure_app() -> App {
    let mut app = mesh_app();
    app.insert_resource(EnclosureScene {
        scene: hollow_box([0.0, 2.0, -40.0], [8.0, 3.0, 12.0], 0.4, [0.5; 3]),
        reach: 40.0,
    });
    app
}

/// One full update (propagation), then extraction alone is the steady work.
fn warmed(mut app: App) -> App {
    app.update();
    app.world_mut().run_schedule(Render);
    app
}

fn time_extract(name: &str, app: &mut App) {
    bench(name, 20, || app.world_mut().run_schedule(Render));
}

fn frame(app: &App) -> &ExtractedFrame {
    app.world().resource::<ExtractedFrame>()
}

/// Draws every window view the way `render_windows` does: `has_window_view`, then
/// `window_view_refs` (borrowed, same order as `window_views`), the primary eye, then one
/// `frame_scene` per window view.
///
/// The ADR-10803 window-frame row was timed with `window_views()` (the cloning list) in this
/// helper, so that row is two `frame_scene` calls. This helper is the production path.
fn draw_window_views(frame: &ExtractedFrame) -> usize {
    let mut drawn = 0;
    if frame.has_window_view() {
        let eye = frame.primary_view().map(|view| view.camera.eye);
        std::hint::black_box(eye);
        for (index, _) in frame.window_view_refs() {
            let scene = frame.frame_scene(index, 960, 1080);
            drawn += scene.meshes.len();
            std::hint::black_box(&scene);
        }
    }
    drawn
}

fn outdoor_debug_key(params: &regia_render::OutdoorParams) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    format!("{params:?}").hash(&mut hasher);
    hasher.finish()
}

fn cluster_lights() -> Vec<LabLocalLight> {
    (0..CLUSTER_LIGHTS)
        .map(|index| {
            LabLocalLight::Point(regia_render::LabPointLight {
                position: [(index % 16) as f32 * 2.0 - 16.0, 2.0, (index / 16) as f32 * 2.0],
                color: [1.0, 0.95, 0.9],
                intensity: 1200.0,
                radius: 18.0,
                cast_shadows: false,
                source_radius: None,
            })
        })
        .collect()
}

#[test]
fn prep_cpu_bench_times_frame_prep() {
    // ---- Meshes: extract, then the two window views ----
    let mut app = warmed(mesh_app());
    let frame0 = frame(&app);
    assert_eq!(frame0.meshes.len(), DRAWS);
    let windows = frame0.window_views();
    assert_eq!(windows.len(), 2, "two window views");
    assert!(
        windows[0].1.order <= windows[1].1.order,
        "window views in draw order"
    );
    assert!(matches!(
        frame0.views[windows[0].0].target,
        ExtractedTarget::Window
    ));
    assert_eq!(
        frame0.primary_view().map(|v| v.camera.eye),
        Some(windows[0].1.camera.eye),
        "the primary view is the first window view"
    );
    let keys: Vec<(u64, u64)> = frame0
        .frame_scene(windows[0].0, 960, 1080)
        .meshes
        .iter()
        .map(|m| (m.mesh_key, m.material_key))
        .collect();
    assert_eq!(keys.len(), DRAWS);
    let distinct: std::collections::HashSet<u64> = keys.iter().map(|(mesh, _)| *mesh).collect();
    assert_eq!(distinct.len(), DISTINCT_MESHES, "one key per mesh Arc");
    assert_eq!(draw_window_views(frame0), 2 * DRAWS);
    assert_eq!(frame0.gi_proxy_disabled_keys().count(), 0);
    time_extract("extract meshes=4096", &mut app);
    let again: Vec<(u64, u64)> = frame(&app)
        .frame_scene(windows[0].0, 960, 1080)
        .meshes
        .iter()
        .map(|m| (m.mesh_key, m.material_key))
        .collect();
    assert_eq!(again, keys, "keys are stable across frames");
    let frame0 = frame(&app);
    bench("frame_scene meshes=4096 view=1", 20, || {
        std::hint::black_box(frame0.frame_scene(0, 960, 1080));
    });
    bench("window_frame views=2 meshes=4096", 10, || {
        std::hint::black_box(draw_window_views(frame0));
    });
    // The production window path (`has_window_view`, `window_view_refs`, `primary_view`), not
    // the cloning `window_views` list. The published lookup row called `window_views` twice.
    bench("window_view_lookups views=3", 2000, || {
        std::hint::black_box(frame0.has_window_view());
        std::hint::black_box(frame0.window_view_refs().len());
        std::hint::black_box(frame0.primary_view().map(|v| v.camera.eye));
    });
    bench("gi_proxy_disabled_keys meshes=4096", 200, || {
        std::hint::black_box(frame0.gi_proxy_disabled_keys().count());
    });

    // ---- Enclosure: the frame_scene of each view traces the shell ----
    let mut app = warmed(enclosure_app());
    assert!(frame(&app).enclosure.is_some());
    let shade_ref = frame(&app).frame_scene(0, 960, 1080).ibl;
    time_extract("extract meshes=4096 enclosure", &mut app);
    let frame0 = frame(&app);
    assert_eq!(frame0.frame_scene(0, 960, 1080).ibl, shade_ref);
    bench("window_frame views=2 meshes=4096 enclosure", 10, || {
        std::hint::black_box(draw_window_views(frame0));
    });

    // ---- Skins ----
    let mut app = warmed(skin_app());
    assert_eq!(frame(&app).meshes.len(), SKINS);
    assert!(frame(&app).meshes.iter().all(|m| m.joints.len() == JOINTS));
    let first = frame(&app).meshes[1].joints[3];
    time_extract("extract skins=64 joints=48", &mut app);
    assert_eq!(frame(&app).meshes[1].joints[3].m, first.m);

    // ---- Lights ----
    let mut app = warmed(light_app());
    assert_eq!(frame(&app).local_lights.len(), POINTS + SPOTS);
    let order: Vec<u64> = frame(&app)
        .local_light_entities
        .iter()
        .map(|e| e.to_bits())
        .collect();
    assert!(
        order[..POINTS].is_sorted() && order[POINTS..].is_sorted(),
        "entity order"
    );
    time_extract("extract points=128 spots=64", &mut app);
    let after: Vec<u64> = frame(&app)
        .local_light_entities
        .iter()
        .map(|e| e.to_bits())
        .collect();
    assert_eq!(after, order);
    let params = frame(&app).outdoor.clone();
    let key = outdoor_debug_key(&params);
    bench("outdoor_debug_key", 200, || {
        std::hint::black_box(outdoor_debug_key(std::hint::black_box(&params)));
    });
    assert_eq!(key, outdoor_debug_key(&params));
    let mut with_volumes = params.clone();
    with_volumes.volumes = (0..8)
        .map(|index| FogVolume::Sphere {
            center: [index as f32 * 6.0, 1.5, 0.0],
            radius: 4.0,
            density: 0.02,
        })
        .collect();
    bench("outdoor_debug_key volumes=8", 200, || {
        std::hint::black_box(outdoor_debug_key(std::hint::black_box(&with_volumes)));
    });

    // ---- Froxel overflow scan (the frame path's call) ----
    let lights = cluster_lights();
    let still = LightView::new([0.0, 2.0, 12.0], [0.0, 1.0, 0.0], 1.0, 16.0 / 9.0, 0.1, 200.0);
    let (_, overflow) = assign_clusters(&lights, &still, MAX_PER_CLUSTER);
    assert!(overflow > 0, "the scan row overflows");
    bench("cluster_overflow lights=160 cap=16 still", 200, || {
        std::hint::black_box(frame_path_overflow(&lights, &still));
    });
    assert_eq!(frame_path_overflow(&lights, &still), overflow);
    let mut flip = false;
    bench("cluster_overflow lights=160 cap=16 moving", 20, || {
        flip = !flip;
        let eye_x = if flip { 0.0 } else { 0.05 };
        let view = LightView::new([eye_x, 2.0, 12.0], [0.0, 1.0, 0.0], 1.0, 16.0 / 9.0, 0.1, 200.0);
        std::hint::black_box(frame_path_overflow(&lights, &view));
    });
}

/// What the frame path computes for `LightUploadReport::cluster_overflow`. On the base (before
/// ADR-10803) that was `assign_clusters(..).1`, which the base run of this bench calls instead.
fn frame_path_overflow(lights: &[LabLocalLight], view: &LightView) -> u32 {
    static WARNINGS: LightDropWarnings = LightDropWarnings::new();
    WARNINGS.cluster_overflow(lights, view, MAX_PER_CLUSTER)
}

/// The pooled palettes (ADR-10803) hold each frame's own joints: a changed palette, a removed
/// skin and a new longer one all extract what their `SkinJoints` say.
#[test]
fn extract_copies_each_frames_palettes() {
    let mut app = warmed(skin_app());
    let skinned: Vec<Entity> = app
        .world_mut()
        .query_filtered::<Entity, With<SkinJoints>>()
        .iter(app.world())
        .collect();
    assert_eq!(skinned.len(), SKINS);
    // Change one palette, drop one skin, give one a longer palette.
    app.world_mut()
        .get_mut::<SkinJoints>(skinned[0])
        .expect("skin")
        .palette[2] = JointMatrix::translation(9.0, 9.0, 9.0);
    app.world_mut().entity_mut(skinned[1]).remove::<SkinJoints>();
    app.world_mut()
        .get_mut::<SkinJoints>(skinned[2])
        .expect("skin")
        .palette = vec![JointMatrix::translation(1.0, 2.0, 3.0); JOINTS * 2];
    app.world_mut().run_schedule(Render);
    let frame = frame(&app);
    let by_entity: std::collections::HashMap<Entity, &Vec<JointMatrix>> = frame
        .meshes
        .iter()
        .map(|mesh| (mesh.entity, &mesh.joints))
        .collect();
    for entity in &skinned {
        let expected: Vec<[[f32; 4]; 3]> = app
            .world()
            .get::<SkinJoints>(*entity)
            .map(|skin| skin.palette.iter().map(|joint| joint.m).collect())
            .unwrap_or_default();
        let got: Vec<[[f32; 4]; 3]> = by_entity[entity].iter().map(|joint| joint.m).collect();
        assert_eq!(got, expected, "entity {entity:?}");
    }
    assert!(
        by_entity[&skinned[1]].is_empty(),
        "a mesh without SkinJoints is rigid"
    );
    assert_eq!(by_entity[&skinned[2]].len(), JOINTS * 2);
}

/// The extracted enclosure follows the resource: the same shell stays, a changed one is copied,
/// a removed one is gone.
#[test]
fn extract_follows_the_enclosure_resource() {
    let mut app = warmed(enclosure_app());
    let first = frame(&app).enclosure.clone().expect("enclosure");
    assert!(
        !frame(&app).frame_scene(0, 960, 1080).quality.interior_ambient,
        "the eyes are outside the first shell"
    );
    app.world_mut().run_schedule(Render);
    assert_eq!(frame(&app).enclosure.as_ref(), Some(&first));
    let moved = hollow_box([0.0, 2.0, 30.0], [8.0, 3.0, 12.0], 0.4, [0.5; 3]);
    app.world_mut().resource_mut::<EnclosureScene>().scene = moved.clone();
    app.world_mut().run_schedule(Render);
    assert_eq!(frame(&app).enclosure.as_ref(), Some(&moved));
    assert_ne!(moved, first);
    // The eyes (z = 30) are inside the moved shell now: frame_scene shades the view as interior.
    assert!(
        frame(&app).frame_scene(0, 960, 1080).quality.interior_ambient,
        "inside the shell shades as interior"
    );
    app.world_mut().remove_resource::<EnclosureScene>();
    app.world_mut().run_schedule(Render);
    assert!(frame(&app).enclosure.is_none());
    assert_eq!(frame(&app).enclosure_reach, 0.0);
}

/// Equal `order`s: the primary view and the first listed window view are the earlier one in
/// `views`, and the borrowed list matches the cloned one.
#[test]
fn window_view_lookups_agree_on_ties() {
    let mut app = base_app();
    for x in [0.0f32, 1.0, 2.0] {
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(x, 2.0, 30.0)),
            Camera::default(),
        ));
    }
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(5.0, 2.0, 30.0)),
        Camera {
            order: -1,
            target: RenderTarget::Texture { asset_id: 3 },
            ..Camera::default()
        },
    ));
    app.world_mut().spawn((
        Transform::default(),
        MeshRenderer::new(Arc::new(cube(0)), Arc::new(CpuMaterial::default())),
    ));
    let app = warmed(app);
    let frame = frame(&app);
    let cloned = frame.window_views();
    let borrowed = frame.window_view_refs();
    assert_eq!(cloned.len(), 3);
    assert!(frame.has_window_view());
    assert_eq!(
        cloned.iter().map(|(i, v)| (*i, v.camera.eye)).collect::<Vec<_>>(),
        borrowed
            .iter()
            .map(|(i, v)| (*i, v.camera.eye))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        frame.primary_view().map(|v| v.camera.eye),
        Some(cloned[0].1.camera.eye)
    );
    let mut none = frame.clone();
    none.views
        .retain(|view| !matches!(view.target, ExtractedTarget::Window));
    assert!(!none.has_window_view());
    assert!(none.primary_view().is_none());
    assert!(none.window_view_refs().is_empty());
}

/// The frame path's overflow is `assign_clusters`' overflow, still and moving, and a repeated
/// view answers the same.
#[test]
fn cluster_overflow_matches_assign_clusters() {
    let lights = cluster_lights();
    let warnings = LightDropWarnings::new();
    for eye_x in [0.0f32, 0.05, 0.05, -3.0, 0.0] {
        let view = LightView::new([eye_x, 2.0, 12.0], [0.0, 1.0, 0.0], 1.0, 16.0 / 9.0, 0.1, 200.0);
        let (_, expected) = assign_clusters(&lights, &view, MAX_PER_CLUSTER);
        assert_eq!(
            warnings.cluster_overflow(&lights, &view, MAX_PER_CLUSTER),
            expected
        );
        assert_eq!(
            warnings.assign_clusters(&lights, &view, MAX_PER_CLUSTER).1,
            expected
        );
    }
}

/// A pooled palette that gets shorter must not keep the previous frame's tail. The pool
/// reuses capacity; the length and the matrices are this frame's `SkinJoints`.
#[test]
fn extract_shrinks_a_palette_without_keeping_the_old_joints() {
    let mut app = warmed(skin_app());
    let entity = app
        .world_mut()
        .query_filtered::<Entity, With<SkinJoints>>()
        .iter(app.world())
        .next()
        .expect("a skin");
    let short = vec![JointMatrix::translation(4.0, 5.0, 6.0); 4];
    app.world_mut()
        .get_mut::<SkinJoints>(entity)
        .expect("skin")
        .palette = short.clone();
    app.world_mut().run_schedule(Render);
    let got: Vec<[[f32; 4]; 3]> = frame(&app)
        .meshes
        .iter()
        .find(|mesh| mesh.entity == entity)
        .expect("extracted skin")
        .joints
        .iter()
        .map(|joint| joint.m)
        .collect();
    let expected: Vec<[[f32; 4]; 3]> = short.iter().map(|joint| joint.m).collect();
    assert_eq!(got, expected);
}

/// Fewer lights than last frame replace the lists. `reset` plus `extend` must not append
/// onto the previous frame, and a shadow bit must not stay set after that light is gone.
#[test]
fn extract_drops_lights_instead_of_appending_when_the_frame_shrinks() {
    let mut app = warmed(light_app());
    assert_eq!(frame(&app).local_lights.len(), POINTS + SPOTS);
    let spots: Vec<Entity> = app
        .world_mut()
        .query_filtered::<Entity, With<SpotLight>>()
        .iter(app.world())
        .collect();
    assert_eq!(spots.len(), SPOTS);
    for entity in spots {
        app.world_mut().entity_mut(entity).despawn();
    }
    let points: Vec<Entity> = app
        .world_mut()
        .query_filtered::<Entity, With<PointLight>>()
        .iter(app.world())
        .collect();
    for entity in points.iter().skip(POINTS / 2) {
        app.world_mut().entity_mut(*entity).despawn();
    }
    app.world_mut().run_schedule(Render);
    assert_eq!(frame(&app).local_lights.len(), POINTS / 2);
    assert_eq!(frame(&app).local_light_entities.len(), POINTS / 2);
    let ids: Vec<u64> = frame(&app)
        .local_light_entities
        .iter()
        .map(|entity| entity.to_bits())
        .collect();
    assert!(ids.is_sorted());
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        ids.len()
    );

    let mut app = base_app();
    for index in 0..3 {
        app.world_mut().spawn(DirectionalLight {
            direction: [0.0, -1.0, index as f32 * 0.01],
            color: [1.0, 1.0, 1.0],
            illuminance: 10_000.0,
            cast_shadows: true,
            ..DirectionalLight::default()
        });
    }
    app.world_mut().run_schedule(Render);
    assert!(frame(&app).directional.is_some());
    assert_eq!(frame(&app).lights_views.extra_directional.len(), 2);
    assert!(
        frame(&app).lights_views.extra_shadows[..2]
            .iter()
            .all(|casts| *casts)
    );
    let mut suns: Vec<Entity> = app
        .world_mut()
        .query_filtered::<Entity, With<DirectionalLight>>()
        .iter(app.world())
        .collect();
    suns.sort_by_key(|entity| entity.to_bits());
    // Lowest entity stays the sun. The two extras go away.
    for entity in suns.iter().skip(1) {
        app.world_mut().entity_mut(*entity).despawn();
    }
    app.world_mut().run_schedule(Render);
    assert!(frame(&app).directional.is_some());
    assert_eq!(frame(&app).lights_views.extra_directional.len(), 0);
    assert_eq!(frame(&app).lights_views.refused_directional, 0);
    assert!(frame(&app).lights_views.extra_shadows.iter().all(|casts| !*casts));
    assert!(frame(&app).lights_views.ambient_volumes.is_empty());
}

/// A new reach with the same shell updates the reach and keeps the shell. Removing the
/// resource clears both, including after a frame that only changed the reach.
#[test]
fn extract_updates_enclosure_reach_when_the_shell_is_unchanged() {
    let mut app = warmed(enclosure_app());
    let shell = frame(&app).enclosure.clone().expect("enclosure");
    app.world_mut().resource_mut::<EnclosureScene>().reach = 12.5;
    app.world_mut().run_schedule(Render);
    assert_eq!(frame(&app).enclosure_reach, 12.5);
    assert_eq!(frame(&app).enclosure.as_ref(), Some(&shell));
    app.world_mut().remove_resource::<EnclosureScene>();
    app.world_mut().run_schedule(Render);
    assert!(frame(&app).enclosure.is_none());
    assert_eq!(frame(&app).enclosure_reach, 0.0);
}

/// An empty upload, then a full one, then a short one, then empty again. The cache's
/// reused buffers must not keep the previous mask or the previous overflow.
#[test]
fn cluster_overflow_after_an_empty_scan_matches_a_fresh_assign() {
    let view = LightView::new([0.0, 2.0, 12.0], [0.0, 1.0, 0.0], 1.0, 16.0 / 9.0, 0.1, 200.0);
    let lights = cluster_lights();
    let warnings = LightDropWarnings::new();
    assert_eq!(warnings.cluster_overflow(&[], &view, MAX_PER_CLUSTER), 0);
    let (empty_mask, empty_overflow) = warnings.assign_clusters(&[], &view, MAX_PER_CLUSTER);
    assert!(empty_mask.is_empty());
    assert_eq!(empty_overflow, 0);

    let fresh = LightDropWarnings::new();
    let (expect_mask, expect_overflow) = fresh.assign_clusters(&lights, &view, MAX_PER_CLUSTER);
    let (mask, overflow) = warnings.assign_clusters(&lights, &view, MAX_PER_CLUSTER);
    assert_eq!(overflow, expect_overflow);
    assert_eq!(mask, expect_mask);
    assert_eq!(
        warnings.cluster_overflow(&lights, &view, MAX_PER_CLUSTER),
        expect_overflow
    );

    let short = &lights[..3];
    let fresh_short = LightDropWarnings::new();
    let (expect_short, expect_short_overflow) = fresh_short.assign_clusters(short, &view, MAX_PER_CLUSTER);
    let (short_mask, short_overflow) = warnings.assign_clusters(short, &view, MAX_PER_CLUSTER);
    assert_eq!(short_overflow, expect_short_overflow);
    assert_eq!(short_mask, expect_short);

    assert_eq!(warnings.cluster_overflow(&[], &view, MAX_PER_CLUSTER), 0);
    let (gone, gone_overflow) = warnings.assign_clusters(&[], &view, 1);
    assert!(gone.is_empty());
    assert_eq!(gone_overflow, 0);
}

/// A layer mask that hides every mesh still builds a scene, and a mask that hides a
/// layer keeps one key per remaining mesh `Arc`.
#[test]
fn frame_scene_hides_meshes_the_mask_excludes() {
    let mut app = warmed(mesh_app());
    let cameras: Vec<Entity> = app
        .world_mut()
        .query_filtered::<Entity, With<Camera>>()
        .iter(app.world())
        .collect();
    for entity in &cameras {
        app.world_mut()
            .get_mut::<Camera>(*entity)
            .expect("camera")
            .layer_mask = 1;
    }
    app.world_mut().run_schedule(Render);
    let shown = frame(&app);
    let window = shown.window_views();
    assert_eq!(window.len(), 2);
    let scene = shown.frame_scene(window[0].0, 960, 1080);
    // Draws whose index is a multiple of 8 are layer 1. 512 is a multiple of 8, so a mesh
    // `Arc` is either always layer 1 or always layer 0.
    assert_eq!(scene.meshes.len(), DRAWS - DRAWS / 8);
    let distinct: std::collections::HashSet<u64> = scene.meshes.iter().map(|mesh| mesh.mesh_key).collect();
    assert_eq!(distinct.len(), DISTINCT_MESHES - DISTINCT_MESHES / 8);

    for entity in &cameras {
        app.world_mut()
            .get_mut::<Camera>(*entity)
            .expect("camera")
            .layer_mask = 0;
    }
    app.world_mut().run_schedule(Render);
    let hidden = frame(&app);
    assert!(hidden.has_window_view());
    let window = hidden.window_views();
    assert!(hidden.frame_scene(window[0].0, 960, 1080).meshes.is_empty());
    assert!(hidden.frame_scene(window[0].0, 960, 1080).meshes.is_empty());
    assert!(hidden.primary_view().is_some());
}
