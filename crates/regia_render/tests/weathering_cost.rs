// SPDX-License-Identifier: MPL-2.0
//! What runtime weathering costs a frame's CPU side, by counters (ADR-16670): heap allocations, bytes
//! uploaded and GPU objects created, for 200 weathered materials against the same 200 without a mask,
//! and for a frame in which every unit ages. No wall clock.
//!
//! Its own test binary: it installs a counting global allocator that counts every thread.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_core::glam::{Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    LabTexture, LabVertex, RenderDevice, RenderProfile, RenderProfilePreset, ShadowCast, Weathering,
    WeatheringFactors, WeatheringInstance, box_mesh, frame_path_counters,
};

struct Counting;
static ALLOCS: AtomicU64 = AtomicU64::new(0);

fn allocs() -> u64 {
    ALLOCS.load(Ordering::Relaxed)
}

// SAFETY: forwards to the system allocator; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static A: Counting = Counting;

const MATERIALS: usize = 200;
const BATCH: u64 = 4;
const FIRST_OBJECT: u64 = 5000;

fn materials(weathered: bool) -> Vec<LabMaterial> {
    (0..MATERIALS)
        .map(|i| LabMaterial {
            base_color: [0.05 + 0.9 * ((i % 7) as f32 / 6.0), 0.4, 0.3, 1.0],
            roughness: 0.2 + 0.6 * ((i % 5) as f32 / 4.0),
            weathering: WeatheringFactors {
                wear: if weathered { 0.5 } else { 0.0 },
                ..WeatheringFactors::OFF
            },
            weathering_mask: weathered.then(|| LabTexture {
                width: 2,
                height: 1,
                rgba: vec![255, 0, 0, 0, 0, 255, 128, 0],
            }),
            ..LabMaterial::EMPTY
        })
        .collect()
}

fn scene<'a>(materials: &'a [LabMaterial], cube: &'a (Vec<LabVertex>, Vec<u32>)) -> FrameScene<'a> {
    let meshes: Vec<FrameMesh<'a>> = materials
        .iter()
        .enumerate()
        .map(|(i, material)| {
            let (col, row) = ((i % 25) as f32, (i / 25) as f32);
            FrameMesh {
                is_static: false,
                mesh_key: 1,
                material_key: 1000 + i as u64,
                object_key: FIRST_OBJECT + i as u64,
                vertices: cube.0.as_slice(),
                indices: cube.1.as_slice(),
                material,
                model: Mat4::from_translation(Vec3::new(-6.0 + col * 0.5, -4.75 + row * 0.5, 0.0))
                    .to_cols_array_2d(),
                joints: &[],
                receiver_layer: 0,
                shadow: ShadowCast::All,
                uv1: &[],
                lod_dither: 0.0,
            }
        })
        .collect();
    FrameScene {
        width: 200,
        height: 160,
        eye: [0.0, 0.0, 14.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 13.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: None,
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new([-0.35, -0.5, -0.8], [1.0, 0.98, 0.95], 20_000.0),
        local_lights: &[],
        quality: FrameQuality {
            taau: false,
            ..FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh))
        },
        meshes,
    }
}

#[derive(Debug)]
struct Cost {
    allocs: f64,
    upload_bytes: u64,
    creates: u64,
    drawn: usize,
    block_writes: usize,
}

/// A steady frame's cost after warm frames. `aging` moves every unit's wear before each frame.
fn measure(device: &RenderDevice, weathered: bool, aging: bool) -> Cost {
    let materials = materials(weathered);
    let cube = box_mesh([0.18, 0.18, 0.18]);
    let scene = scene(&materials, &cube);
    let mut renderer = FrameRenderer::new();
    let mut units: Vec<WeatheringInstance> = (0..MATERIALS as u64)
        .map(|i| WeatheringInstance {
            object_key: FIRST_OBJECT + i,
            weathering: Weathering::default(),
        })
        .collect();
    let mut step = 0u32;
    let mut advance = |renderer: &mut FrameRenderer| {
        if aging {
            step += 1;
            for unit in &mut units {
                unit.weathering.wear = step as f32 / 64.0;
            }
            renderer.set_weathering(&units);
        }
    };
    for _ in 0..4 {
        advance(&mut renderer);
        renderer.render_offscreen(device, &scene).expect("warm frame");
    }
    let start = frame_path_counters();
    let before = allocs();
    for _ in 0..BATCH {
        advance(&mut renderer);
        renderer.render_offscreen(device, &scene).expect("steady frame");
    }
    let per_frame = (allocs() - before) as f64 / BATCH as f64;
    let c = frame_path_counters().since(start);
    let stats = renderer.weathering_stats();
    Cost {
        allocs: per_frame,
        upload_bytes: c.upload_bytes / BATCH,
        creates: c.pipelines + c.bind_groups + c.buffers + c.textures,
        drawn: stats.drawn,
        block_writes: stats.block_writes,
    }
}

#[test]
fn weathering_costs_nothing_steady_and_one_block_per_aging_unit() {
    let device = RenderDevice::headless().expect("no headless GPU (lavapipe?)");
    let plain = measure(&device, false, false);
    let steady = measure(&device, true, false);
    let aging = measure(&device, true, true);
    eprintln!("{MATERIALS} materials, plain:  {plain:?}");
    eprintln!("{MATERIALS} materials, steady: {steady:?}");
    eprintln!("{MATERIALS} materials, aging:  {aging:?}");
    assert_eq!(
        (plain.drawn, steady.drawn, aging.drawn),
        (0, MATERIALS, MATERIALS),
        "every material with a mask draws its layers"
    );
    assert_eq!(
        (plain.creates, steady.creates, aging.creates),
        (0, 0, 0),
        "no frame creates a GPU object, aging or not"
    );
    assert_eq!(
        steady.upload_bytes, plain.upload_bytes,
        "a steady weathered frame uploads per material"
    );
    assert_eq!((steady.block_writes, aging.block_writes), (0, MATERIALS));
    // No allocation per material, per draw or per changed scalar.
    for (name, cost) in [("steady", &steady), ("aging", &aging)] {
        assert!(
            cost.allocs <= plain.allocs + MATERIALS as f64 / 10.0,
            "the {name} frame allocates {} per frame, the plain one {}",
            cost.allocs,
            plain.allocs
        );
    }
}
