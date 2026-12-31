// SPDX-License-Identifier: MPL-2.0
//! The packed light tree and the GPU walk report the same selection probability as the CPU tree
//! (ADR-16315). Point lights only: a spot's cone changes `PtLight::power` and is not this check.

use std::collections::HashMap;

use regia_core::glam::{Mat4, Vec3};
use regia_render::restir_di::ManyLight;
use regia_render::restir_di::light_tree::LightTree;
use regia_render::{RenderDevice, TrackedDevice};
use wgpu::util::DeviceExt;

use crate::pack;
use crate::scene::{PtCamera, PtLight, PtMaterial, PtScene};
use crate::tracer::{PathTracer, PickLight, PtSettings, SOURCE};

/// One analytic point, as the tracer packs it and as the CPU tree packs it.
///
/// `ManyLight::point` stores candela (`lumens / 4π`). `PtLight::Point` stores that candela times
/// the colour, and `PtLight::power` multiplies luminance by `4π`, so the two powers differ by a
/// constant that cancels in both the power table and the branch probabilities.
fn point_pair(position: [f32; 3], color: [f32; 3], lumens: f32) -> (PtLight, ManyLight) {
    let candela = lumens / (4.0 * std::f32::consts::PI);
    let intensity = [color[0] * candela, color[1] * candela, color[2] * candela];
    (
        PtLight::Point { position, intensity },
        ManyLight::point(position, color, lumens, 0.0, 0.0),
    )
}

fn five_points() -> (PtScene, Vec<ManyLight>) {
    let spec = [
        ([0.0, 2.0, 0.0], [1.0, 1.0, 1.0], 100.0),
        ([4.0, 2.0, 1.0], [1.0, 0.2, 0.1], 800.0),
        ([-3.0, 1.0, 2.0], [0.2, 1.0, 0.3], 20.0),
        ([1.0, 3.0, -4.0], [0.2, 0.3, 1.0], 400.0),
        ([8.0, 0.5, 3.0], [1.0, 0.8, 0.4], 50.0),
    ];
    let mut scene = PtScene::new(PtCamera::pinhole([0.0, 1.5, 6.0], [0.0, 1.0, 0.0], 0.8, 8, 8));
    let mut lights = Vec::with_capacity(spec.len());
    for (position, color, lumens) in spec {
        let (pt, many) = point_pair(position, color, lumens);
        scene.lights.push(pt);
        lights.push(many);
    }
    (scene, lights)
}

fn queries() -> Vec<(Vec3, Vec3)> {
    vec![
        (Vec3::new(0.0, 0.0, 0.0), Vec3::Y),
        (Vec3::new(2.0, 0.2, 0.5), Vec3::Y),
        (Vec3::new(0.0, 0.0, 0.0), Vec3::NEG_Y),
        (Vec3::new(-2.0, 1.0, 1.0), Vec3::X),
        (Vec3::new(6.0, 0.0, 2.0), Vec3::new(0.0, 0.6, 0.8).normalize()),
    ]
}

fn close(cpu: f32, other: f32, what: &str) {
    let scale = cpu.abs().max(other.abs()).max(1e-6);
    let rel = (cpu - other).abs() / scale;
    assert!(rel < 1e-4, "{what}: cpu {cpu} other {other} relative {rel}");
}

#[test]
fn the_packed_tree_pdf_matches_the_cpu_tree() {
    let (scene, lights) = five_points();
    let packed = pack::pack(&scene).expect("pack");
    let tree = LightTree::build(&lights);
    assert_eq!(
        packed.globals.light_tree[3], 5,
        "five point lights are in the tree"
    );
    assert_eq!(
        packed.globals.light_tree[1], 8,
        "the leaf count is the next power of two"
    );
    for (position, normal) in queries() {
        let mut sum = 0.0f32;
        for light in 0..lights.len() as u32 {
            let cpu = tree.combined_probability(position, normal, light);
            let packed_pdf = pack::packed_light_selection_pdf(&packed, position, normal, light);
            close(
                cpu,
                packed_pdf,
                &format!("packed pdf at {position} n {normal} light {light}"),
            );
            sum += cpu;
        }
        assert!(
            (sum - 1.0).abs() < 1e-4,
            "selection probabilities at {position} sum to {sum}"
        );
    }
}

/// Dispatches `light_tree_pdf` and reads one f32 per `(position, normal, light)`.
fn gpu_selection_pdfs(scene: &PtScene, queries: &[(Vec3, Vec3, u32)]) -> Vec<f32> {
    let packed = pack::pack(scene).expect("pack");
    let device = RenderDevice::shared_headless().expect("headless device");
    let d = &device.device;
    let scope = d.push_error_scope(wgpu::ErrorFilter::Validation);
    let module = regia_render::compose_source(SOURCE, "pt.wgsl", HashMap::new()).expect("pt.wgsl composes");
    let shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("light-tree pdf"),
        source: wgpu::ShaderSource::Naga(std::borrow::Cow::Owned(module)),
    });
    let pipeline = TrackedDevice::observe(d).create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("light-tree pdf"),
        layout: None,
        module: &shader,
        entry_point: Some("light_tree_pdf"),
        compilation_options: wgpu::PipelineCompilationOptions {
            zero_initialize_workgroup_memory: false,
            ..Default::default()
        },
        cache: None,
    });
    let globals = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("light-tree pdf globals"),
        contents: bytemuck::bytes_of(&packed.globals),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let lights = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("light-tree pdf lights"),
        contents: bytemuck::cast_slice(&packed.lights),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let env = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("light-tree pdf env"),
        contents: bytemuck::cast_slice(&packed.env),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let mut input = Vec::with_capacity(queries.len() * 2);
    for (position, normal, light) in queries {
        input.push([position.x, position.y, position.z, 0.0]);
        input.push([normal.x, normal.y, normal.z, f32::from_bits(*light)]);
    }
    let input_buf = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("light-tree pdf queries"),
        contents: bytemuck::cast_slice(&input),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let bytes = (queries.len() * std::mem::size_of::<f32>()) as u64;
    let output = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("light-tree pdf output"),
        size: bytes,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("light-tree pdf readback"),
        size: bytes,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let group0 = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("light-tree pdf scene"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: globals.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 8,
                resource: lights.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 9,
                resource: env.as_entire_binding(),
            },
        ],
    });
    let group1 = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("light-tree pdf queries"),
        layout: &pipeline.get_bind_group_layout(1),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: input_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: output.as_entire_binding(),
            },
        ],
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("light-tree pdf"),
    });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("light-tree pdf"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group0, &[]);
        pass.set_bind_group(1, &group1, &[]);
        let groups = (queries.len() as u32).div_ceil(64);
        pass.dispatch_workgroups(groups, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, bytes);
    device.queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    d.poll(wgpu::PollType::wait_indefinitely()).expect("device poll");
    if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
        panic!("light-tree pdf validation: {err}");
    }
    rx.recv().expect("readback callback").expect("map readback");
    let mapped = readback.slice(..).get_mapped_range().expect("mapped pdfs");
    let values = bytemuck::cast_slice::<u8, f32>(&mapped).to_vec();
    drop(mapped);
    readback.unmap();
    values
}

#[test]
fn the_gpu_light_selection_pdf_matches_the_cpu_tree() {
    let (scene, lights) = five_points();
    let tree = LightTree::build(&lights);
    let mut asked = Vec::new();
    for (position, normal) in queries() {
        for light in 0..lights.len() as u32 {
            asked.push((position, normal, light));
        }
    }
    let gpu = gpu_selection_pdfs(&scene, &asked);
    assert_eq!(gpu.len(), asked.len());
    for (pdf, (position, normal, light)) in gpu.iter().zip(&asked) {
        let cpu = tree.combined_probability(*position, *normal, *light);
        close(
            cpu,
            *pdf,
            &format!("gpu pdf at {position} n {normal} light {light}"),
        );
    }
}

fn shaded_scene() -> PtScene {
    let mut scene = PtScene::new(PtCamera::pinhole([0.0, 2.0, 4.0], [0.0, 0.4, 0.0], 0.7, 8, 8));
    let mesh = scene.add_mesh(crate::scenes::quad([
        [-4.0, 0.0, -4.0],
        [-4.0, 0.0, 4.0],
        [4.0, 0.0, 4.0],
        [4.0, 0.0, -4.0],
    ]));
    let material = scene.add_material(PtMaterial::diffuse([0.6, 0.55, 0.5]));
    scene.add_instance(mesh, material, Mat4::IDENTITY);
    scene.lights.push(PtLight::Point {
        position: [-1.0, 2.0, 0.0],
        intensity: [8.0, 6.0, 4.0],
    });
    scene.lights.push(PtLight::Point {
        position: [1.5, 2.2, 1.0],
        intensity: [2.0, 3.0, 8.0],
    });
    scene
}

fn small_settings(pick_light: PickLight) -> PtSettings {
    PtSettings {
        spp: 2,
        max_bounces: 2,
        seed: 11,
        rr_start: 3,
        jitter: false,
        samples_per_submit: 2,
        pick_light,
    }
}

#[test]
fn power_pick_matches_default_settings() {
    let device = RenderDevice::shared_headless().expect("headless device");
    let tracer = PathTracer::new(&device).expect("kernels");
    let scene = shaded_scene();
    let power = tracer
        .render(&scene, &small_settings(PickLight::Power))
        .expect("power render");
    let via_default = tracer
        .render(&scene, &small_settings(PtSettings::default().pick_light))
        .expect("default pick render");
    assert_eq!(power.beauty, via_default.beauty);
    let tree = tracer
        .render(&scene, &small_settings(PickLight::Tree))
        .expect("tree render");
    assert_ne!(
        power.beauty, tree.beauty,
        "the tree walk must change the image when it is selected"
    );
}
