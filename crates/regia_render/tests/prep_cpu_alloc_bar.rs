// SPDX-License-Identifier: MPL-2.0
//! Allocation bars for the ADR-10803 prep path. No wall-clock check: a repeat that ADR-10803
//! says does not allocate must ask the allocator for nothing, and a steady `frame_scene`
//! must not grow its draw list (one allocation for the presized vec, not one per doubling).
//!
//! Its own test binary: it installs the counting global allocator.

use std::sync::Arc;

use regia_render::{
    CpuMaterial, CpuMesh, ExtractedFrame, ExtractedMesh, LabLocalLight, LabPointLight, LightDropWarnings,
    LightView, ShadowCast,
};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc::new();

const DRAWS: usize = 64;

fn lights(count: usize) -> Vec<LabLocalLight> {
    (0..count)
        .map(|index| {
            LabLocalLight::Point(LabPointLight {
                position: [(index % 8) as f32 * 2.0 - 8.0, 2.0, (index / 8) as f32 * 2.0],
                color: [1.0, 0.95, 0.9],
                intensity: 800.0,
                radius: 6.0,
                cast_shadows: false,
                source_radius: None,
            })
        })
        .collect()
}

fn view_at(eye_x: f32) -> LightView {
    LightView::new([eye_x, 2.0, 12.0], [0.0, 1.0, 0.0], 1.0, 16.0 / 9.0, 0.1, 80.0)
}

/// A repeated view copies nothing. A moved eye, after both views have been scanned once,
/// writes into the cache's buffers and does not allocate either (ADR-10803).
#[test]
fn cluster_overflow_repeat_and_moved_eye_do_not_allocate() {
    let lights = lights(32);
    let here = view_at(0.0);
    let there = view_at(0.4);
    let warnings = LightDropWarnings::new();
    let first = warnings.cluster_overflow(&lights, &here, 4);
    let second = warnings.cluster_overflow(&lights, &there, 4);
    std::hint::black_box((first, second));

    let (again, hit) = alloc_counter::measure(|| warnings.cluster_overflow(&lights, &here, 4));
    assert_eq!(again, first);
    assert_eq!(
        hit.allocs, 0,
        "a repeated view allocated {} times ({} bytes); the cache hit must copy nothing",
        hit.allocs, hit.bytes
    );

    let (moved, scan) = alloc_counter::measure(|| warnings.cluster_overflow(&lights, &there, 4));
    assert_eq!(moved, second);
    assert_eq!(
        scan.allocs, 0,
        "a moved eye allocated {} times ({} bytes) after the buffers had grown",
        scan.allocs, scan.bytes
    );

    let (none, empty) = alloc_counter::measure(|| warnings.cluster_overflow(&[], &here, 4));
    assert_eq!(none, 0);
    // The empty scan still walks the grid into the existing buffers. It may allocate nothing.
    // A fresh empty `Vec` for zero lights must not come back as the previous 32-light mask's
    // storage: the public overflow is zero, and the call must not grow without bound.
    assert!(
        empty.allocs <= 1,
        "an empty scan allocated {} times after a full one",
        empty.allocs
    );
    let (none_again, empty_again) = alloc_counter::measure(|| warnings.cluster_overflow(&[], &here, 4));
    assert_eq!(none_again, 0);
    assert_eq!(
        empty_again.allocs, 0,
        "a repeated empty scan allocated {} times",
        empty_again.allocs
    );
}

fn draw_frame() -> ExtractedFrame {
    let meshes: Vec<Arc<CpuMesh>> = (0..8)
        .map(|_| {
            Arc::new(CpuMesh {
                vertices: Vec::new(),
                indices: Vec::new(),
            })
        })
        .collect();
    let materials: Vec<Arc<CpuMaterial>> = (0..4)
        .map(|index| {
            Arc::new(CpuMaterial {
                base_color: [0.2 + index as f32 * 0.1, 0.4, 0.4, 1.0],
                ..CpuMaterial::default()
            })
        })
        .collect();
    ExtractedFrame {
        meshes: (0..DRAWS)
            .map(|index| ExtractedMesh {
                entity: regia_ecs::prelude::Entity::from_raw_u32(index as u32 + 1).expect("entity"),
                mesh: Arc::clone(&meshes[index % meshes.len()]),
                material: Arc::clone(&materials[index % materials.len()]),
                layer: u32::from(index % 8 == 0),
                model: [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                    [index as f32, 0.0, 0.0, 1.0],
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
                is_static: false,
            })
            .collect(),
        ..ExtractedFrame::default()
    }
}

/// The second `frame_scene` of a fixed list allocates the presized draw vec once, not once
/// per doubling. Hiding every mesh still returns an empty list.
#[test]
fn steady_frame_scene_does_not_grow_its_draw_list() {
    let frame = draw_frame();
    let warm = frame.frame_scene(0, 32, 32);
    assert_eq!(warm.meshes.len(), DRAWS);
    drop(warm);

    let (_, stats) = alloc_counter::measure(|| {
        let scene = frame.frame_scene(0, 32, 32);
        assert_eq!(scene.meshes.len(), DRAWS);
        std::hint::black_box(scene.meshes.len())
    });
    // One vec for the draws. Two leaves room for a single extra request; geometric growth
    // of 64 draws is six reallocations and fails this.
    assert!(
        stats.allocs <= 2,
        "steady frame_scene allocated {} times ({} bytes)",
        stats.allocs,
        stats.bytes
    );

    let mut hidden = draw_frame();
    hidden.views.push(regia_render::ExtractedView {
        camera: regia_render::ExtractedCamera {
            eye: [0.0; 3],
            target: [0.0, 0.0, -1.0],
            up: [0.0, 1.0, 0.0],
            fov_y: 1.0,
            near: 0.1,
            far: 50.0,
        },
        viewport: [0.0, 0.0, 1.0, 1.0],
        order: 0,
        clear: true,
        target: regia_render::ExtractedTarget::Window,
        layer_mask: 0,
        post: regia_render::PostSettings::default(),
    });
    let scene = hidden.frame_scene(0, 32, 32);
    assert!(scene.meshes.is_empty());
}
