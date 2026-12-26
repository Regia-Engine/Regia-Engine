// SPDX-License-Identifier: MPL-2.0
//! Heap cost of the CPU work that runs before `render_into`.
//!
//! `frame_alloc_steady` counts a warmed `LabScene` encode. It does not call
//! [`ExtractedFrame::frame_scene`], [`ExtractedFrame::window_views`],
//! [`ExtractedFrame::gi_proxy_disabled_keys`], [`assign_clusters`], or the
//! `format!("{params:?}")` hash in `FrameRenderer::set_outdoor`. This binary counts those.
//!
//! The counts are printed (`--nocapture`). The asserts check the answers (mesh count, stable
//! keys, a repeated outdoor hash, a repeated cluster mask). They do not require the current
//! allocation count, so a later change that allocates less still passes.
//!
//! No GPU. No wall-clock budget.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use regia_ecs::prelude::Entity;
use regia_render::{
    CpuMaterial, CpuMesh, ExtractedCamera, ExtractedFrame, ExtractedMesh, ExtractedTarget, ExtractedView,
    FogVolume, JointMatrix, LabLocalLight, LabPointLight, LabVertex, LightView, OutdoorParams, PostSettings,
    ShadowCast, assign_clusters,
};
use regia_test_utils::alloc_counter::{self, AllocStats};

#[global_allocator]
static A: alloc_counter::CountingAlloc = alloc_counter::CountingAlloc::new();

/// Instances in the probed frame. One shared mesh, so the registry work is per draw, not per asset.
const MESHES: usize = 4096;
/// Skinned instances whose palettes are cloned the way `extract_frame` clones `SkinJoints`.
const SKINS: usize = 16;
/// Joints per probed skin. `MAX_JOINTS_PER_SKIN` is 256; 48 is a full character palette.
const JOINTS: usize = 48;
/// Lights past a mobile per-cluster cap, so the CPU froxel scan does not return immediately.
const LIGHTS: usize = 160;
const MAX_PER_CLUSTER: u32 = 16;

fn quad() -> CpuMesh {
    let corners = [
        [-1.0, 0.0, -1.0],
        [1.0, 0.0, -1.0],
        [1.0, 0.0, 1.0],
        [-1.0, 0.0, 1.0],
    ];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    CpuMesh {
        vertices: corners
            .into_iter()
            .zip(uvs)
            .map(|(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, 1.0, 0.0], uv))
            .collect(),
        indices: vec![0, 2, 1, 0, 3, 2],
    }
}

fn view() -> ExtractedView {
    ExtractedView {
        camera: ExtractedCamera {
            eye: [0.0, 2.0, 8.0],
            target: [0.0, 1.0, 0.0],
            up: [0.0, 1.0, 0.0],
            fov_y: 1.0,
            near: 0.1,
            far: 200.0,
        },
        viewport: [0.0, 0.0, 1.0, 1.0],
        order: 0,
        clear: true,
        target: ExtractedTarget::Window,
        layer_mask: u32::MAX,
        post: PostSettings::default(),
    }
}

fn frame() -> ExtractedFrame {
    let mesh = Arc::new(quad());
    let material = Arc::new(CpuMaterial::default());
    let mut extracted = ExtractedFrame::default();
    extracted.views.push(view());
    extracted.meshes.reserve(MESHES);
    for index in 0..MESHES {
        let x = (index % 64) as f32;
        let z = (index / 64) as f32;
        extracted.meshes.push(ExtractedMesh {
            entity: Entity::PLACEHOLDER,
            mesh: Arc::clone(&mesh),
            material: Arc::clone(&material),
            layer: 0,
            model: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [x, 0.0, z, 1.0],
            ],
            joints: Vec::new(),
            decal_layer: 0,
            uv1: None,
            shadow: ShadowCast::All,
            draw_indices: None,
            lod_key: 0,
            object_key_xor: 0,
            gi_proxy: true,
            lod_dither: 0.0,
            is_static: true,
        });
    }
    extracted
}

fn outdoor() -> OutdoorParams {
    OutdoorParams {
        volumes: (0..8)
            .map(|index| FogVolume::Sphere {
                center: [index as f32 * 6.0, 1.5, 0.0],
                radius: 4.0,
                density: 0.02,
            })
            .collect(),
        ..OutdoorParams::default()
    }
}

/// The allocating step of `FrameRenderer::set_outdoor`: Debug-format the params, then hash the text.
fn outdoor_debug_key(params: &OutdoorParams) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    format!("{params:?}").hash(&mut hasher);
    hasher.finish()
}

fn palettes() -> Vec<Vec<JointMatrix>> {
    let mut palettes = Vec::with_capacity(SKINS);
    for skin in 0..SKINS {
        let mut palette = Vec::with_capacity(JOINTS);
        for joint in 0..JOINTS {
            palette.push(JointMatrix::translation(skin as f32, joint as f32 * 0.01, 0.0));
        }
        palettes.push(palette);
    }
    palettes
}

/// What `extract_frame` does with `SkinJoints`: the previous frame's `meshes` vec was cleared,
/// which drops each palette, and the new frame clones the component's palette into a fresh `Vec`.
fn clone_palettes(source: &[Vec<JointMatrix>]) -> Vec<Vec<JointMatrix>> {
    let mut cloned = Vec::with_capacity(source.len());
    for palette in source {
        cloned.push(palette.clone());
    }
    cloned
}

fn lights() -> Vec<LabLocalLight> {
    (0..LIGHTS)
        .map(|index| {
            let x = (index % 16) as f32 * 2.0 - 16.0;
            let z = (index / 16) as f32 * 2.0;
            LabLocalLight::Point(LabPointLight {
                position: [x, 2.0, z],
                color: [1.0, 0.95, 0.9],
                intensity: 1200.0,
                radius: 18.0,
                cast_shadows: false,
                source_radius: None,
            })
        })
        .collect()
}

fn light_view(eye_x: f32) -> LightView {
    LightView::new([eye_x, 2.0, 12.0], [0.0, 1.0, 0.0], 1.0, 16.0 / 9.0, 0.1, 200.0)
}

fn report(label: &str, stats: AllocStats) {
    eprintln!(
        "prep_alloc_probe {label} allocs={} bytes={}",
        stats.allocs, stats.bytes
    );
}

#[test]
fn prep_alloc_probe_prints_frame_prep_cost() {
    alloc_counter::quiet_tracing();
    let mut extracted = frame();
    // The first `frame_scene` inserts mesh and material registry rows. The measured call is the
    // steady one: same meshes, registries already warm.
    let warmed = extracted.frame_scene(0, 1920, 1080);
    assert_eq!(warmed.meshes.len(), MESHES);
    let warmed_keys: Vec<u64> = warmed.meshes.iter().map(|mesh| mesh.mesh_key).collect();
    drop(warmed);

    let (scene, scene_stats) = alloc_counter::measure(|| extracted.frame_scene(0, 1920, 1080));
    report(&format!("frame_scene meshes={MESHES}"), scene_stats);
    assert_eq!(scene.meshes.len(), MESHES);
    assert!(
        scene
            .meshes
            .iter()
            .zip(&warmed_keys)
            .all(|(mesh, key)| mesh.mesh_key == *key),
        "a second frame_scene of the same meshes keeps their mesh keys"
    );
    drop(scene);

    let (views, view_stats) = alloc_counter::measure(|| extracted.window_views());
    report("window_views", view_stats);
    assert_eq!(views.len(), 1);
    assert!(matches!(views[0].1.target, ExtractedTarget::Window));

    let (proxy_count, proxy_stats) = alloc_counter::measure(|| extracted.gi_proxy_disabled_keys().count());
    report("gi_proxy_all_on", proxy_stats);
    assert_eq!(proxy_count, 0);

    extracted.meshes[0].gi_proxy = false;
    let (opt_out, opt_out_stats) = alloc_counter::measure(|| extracted.gi_proxy_disabled_keys().count());
    report("gi_proxy_one_off", opt_out_stats);
    assert_eq!(opt_out, 1);
    extracted.meshes[0].gi_proxy = true;

    let params = outdoor();
    let text_len = format!("{params:?}").len();
    let (key_a, key_stats) = alloc_counter::measure(|| outdoor_debug_key(&params));
    report(&format!("outdoor_debug chars={text_len}"), key_stats);
    let key_b = outdoor_debug_key(&params);
    assert_eq!(
        key_a, key_b,
        "the outdoor Debug hash is stable for unchanged params"
    );

    let source = palettes();
    let (cloned, skin_stats) = alloc_counter::measure(|| clone_palettes(&source));
    report(
        &format!("skin_palette_clone skins={SKINS} joints={JOINTS}"),
        skin_stats,
    );
    assert_eq!(cloned.len(), SKINS);
    assert!(cloned.iter().all(|palette| palette.len() == JOINTS));

    let authored = lights();
    let view = light_view(0.0);
    let ((cold_mask, cold_overflow), cold_stats) =
        alloc_counter::measure(|| assign_clusters(&authored, &view, MAX_PER_CLUSTER));
    report(
        &format!("assign_clusters lights={LIGHTS} max_per={MAX_PER_CLUSTER} cold overflow={cold_overflow}"),
        cold_stats,
    );
    assert_eq!(cold_mask.len(), LIGHTS);
    let ((hit_mask, hit_overflow), hit_stats) =
        alloc_counter::measure(|| assign_clusters(&authored, &view, MAX_PER_CLUSTER));
    report(
        &format!("assign_clusters cache_hit overflow={hit_overflow}"),
        hit_stats,
    );
    assert_eq!(hit_mask, cold_mask);
    assert_eq!(hit_overflow, cold_overflow);
    let moved = light_view(1.0);
    let ((moved_mask, moved_overflow), moved_stats) =
        alloc_counter::measure(|| assign_clusters(&authored, &moved, MAX_PER_CLUSTER));
    report(
        &format!("assign_clusters eye_moved overflow={moved_overflow}"),
        moved_stats,
    );
    assert_eq!(moved_mask.len(), LIGHTS);
}
