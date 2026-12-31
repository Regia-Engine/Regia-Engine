// SPDX-License-Identifier: MPL-2.0
//! The GPU aspect/curvature filter math (`terrain.wgsl`) mirrors the CPU `weight_at` helpers
//! (`layers.rs`): `aspect_degrees`, `aspect_range_weight` and `curvature_weight` (the
//! `soft_range` mirror). `terrain.wgsl`'s own functions — its text, cut out of the shader and run
//! in a compute pass on lavapipe — are compared against the CPU at a grid of inputs plus the
//! wrap-past-north and hard/soft-edge edge cases. No goldens, no timing.

use std::sync::OnceLock;

use regia_render::RenderDevice;
use regia_terrain::{aspect_degrees, aspect_range_weight, soft_range};
use wgpu::util::DeviceExt;

const TERRAIN_WGSL: &str = include_str!("../src/gpu/terrain.wgsl");

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

/// The text of WGSL function `name` in `source` (from `fn name(` to its closing brace).
fn wgsl_fn(source: &str, name: &str) -> String {
    let start = source
        .find(&format!("fn {name}("))
        .unwrap_or_else(|| panic!("terrain.wgsl has no fn {name}"));
    let mut depth = 0i32;
    for (i, c) in source[start..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return source[start..=start + i].to_owned();
                }
            }
            _ => {}
        }
    }
    panic!("fn {name} is not closed");
}

/// A compute shader around the shader's own aspect/curvature filter functions. Each input
/// `vec4` is one case `(x, y, z, w)`, and `out0` = `(aspect_range_weight(x, y, z, w, 0),
/// curvature_weight(x, y, z, w, 0))`, `out1` = the same two with `invert = 1`.
///
/// `aspect_band_weight` is not repeated here: it is `1 + (aspect_range_weight − 1) ·
/// smoothstep01((slope − 0.005) / 0.04)`, a composition of two lanes checked exactly, and its
/// slope release is covered by the CPU `weight_at_applies_aspect_and_curvature` test.
fn filter_probe_source() -> String {
    format!(
        "@group(0) @binding(0) var<storage, read> input: array<vec4<f32>>;
@group(0) @binding(1) var<storage, read_write> out0: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> out1: array<vec4<f32>>;

{}

{}

{}

{}

@compute @workgroup_size(64)
fn probe(@builtin(global_invocation_id) id: vec3<u32>) {{
    if (id.x >= arrayLength(&input)) {{
        return;
    }}
    let v = input[id.x];
    out0[id.x] = vec4<f32>(
        aspect_range_weight(v.x, v.y, v.z, v.w, 0.0),
        curvature_weight(v.x, v.y, v.z, v.w, 0.0),
        0.0,
        0.0,
    );
    out1[id.x] = vec4<f32>(
        aspect_range_weight(v.x, v.y, v.z, v.w, 1.0),
        curvature_weight(v.x, v.y, v.z, v.w, 1.0),
        0.0,
        0.0,
    );
}}
",
        wgsl_fn(TERRAIN_WGSL, "smoothstep01"),
        wgsl_fn(TERRAIN_WGSL, "rem_euclid"),
        wgsl_fn(TERRAIN_WGSL, "aspect_range_weight"),
        wgsl_fn(TERRAIN_WGSL, "curvature_weight"),
    )
}

/// A compute shader around the shader's own `aspect_degrees` (the downhill bearing, wrapped to
/// `[0, 360)`). Each input `vec2` is a downhill direction; `out` is the bearing in degrees.
fn aspect_probe_source() -> String {
    format!(
        "@group(0) @binding(0) var<storage, read> input: array<vec2<f32>>;
@group(0) @binding(1) var<storage, read_write> out: array<f32>;

{}

@compute @workgroup_size(64)
fn probe(@builtin(global_invocation_id) id: vec3<u32>) {{
    if (id.x >= arrayLength(&input)) {{
        return;
    }}
    let v = input[id.x];
    out[id.x] = aspect_degrees(v.x, v.y);
}}
",
        wgsl_fn(TERRAIN_WGSL, "aspect_degrees"),
    )
}

fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn read_f32x4(d: &wgpu::Device, q: &wgpu::Queue, buf: &wgpu::Buffer, n: u64) -> Vec<[f32; 4]> {
    let staging = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("probe staging"),
        size: n * 16,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("probe copy"),
    });
    enc.copy_buffer_to_buffer(buf, 0, &staging, 0, n * 16);
    q.submit(Some(enc.finish()));
    let slice = staging.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    d.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    rx.recv().expect("map callback").expect("map");
    let data = slice.get_mapped_range().expect("mapped range");
    let values = bytemuck::cast_slice(&data).to_vec();
    drop(data);
    staging.unmap();
    values
}

/// Runs the filter probe over `cases` (`(x, y, z, w)` each), returning `(out0, out1)`.
fn gpu_filters(cases: &[[f32; 4]]) -> (Vec<[f32; 4]>, Vec<[f32; 4]>) {
    let rd = device();
    let (d, q) = (&rd.device, &rd.queue);
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("aspect curvature filter probe"),
        source: wgpu::ShaderSource::Wgsl(filter_probe_source().into()),
    });
    let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("aspect curvature filter probe"),
        entries: &[
            storage_entry(0, true),
            storage_entry(1, false),
            storage_entry(2, false),
        ],
    });
    let pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("aspect curvature filter probe"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("aspect curvature filter probe"),
        layout: Some(&pipeline_layout),
        module: &module,
        entry_point: Some("probe"),
        compilation_options: Default::default(),
        cache: None,
    });
    let n = cases.len() as u64;
    let input = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("probe input"),
        contents: bytemuck::cast_slice(cases),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let out0 = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("probe out0"),
        size: n * 16,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let out1 = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("probe out1"),
        size: n * 16,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("probe group"),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: input.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: out0.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: out1.as_entire_binding(),
            },
        ],
    });
    let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("probe dispatch"),
    });
    {
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("probe pass"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(n.div_ceil(64) as u32, 1, 1);
    }
    q.submit(Some(enc.finish()));
    (read_f32x4(d, q, &out0, n), read_f32x4(d, q, &out1, n))
}

/// Runs the `aspect_degrees` probe over downhill directions `cases` (`(down_x, down_z)` each).
fn gpu_aspect(cases: &[[f32; 2]]) -> Vec<f32> {
    let rd = device();
    let (d, q) = (&rd.device, &rd.queue);
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("aspect degrees probe"),
        source: wgpu::ShaderSource::Wgsl(aspect_probe_source().into()),
    });
    let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("aspect degrees probe"),
        entries: &[storage_entry(0, true), storage_entry(1, false)],
    });
    let pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("aspect degrees probe"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("aspect degrees probe"),
        layout: Some(&pipeline_layout),
        module: &module,
        entry_point: Some("probe"),
        compilation_options: Default::default(),
        cache: None,
    });
    let n = cases.len() as u64;
    let input = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("probe input"),
        contents: bytemuck::cast_slice(cases),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let out = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("probe out"),
        size: n * 4,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("probe group"),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: input.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: out.as_entire_binding(),
            },
        ],
    });
    let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("probe dispatch"),
    });
    {
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("probe pass"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(n.div_ceil(64) as u32, 1, 1);
    }
    q.submit(Some(enc.finish()));
    let staging = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("probe staging"),
        size: n * 4,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("probe copy"),
    });
    enc.copy_buffer_to_buffer(&out, 0, &staging, 0, n * 4);
    q.submit(Some(enc.finish()));
    let slice = staging.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    d.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    rx.recv().expect("map callback").expect("map");
    let data = slice.get_mapped_range().expect("mapped range");
    let values: Vec<f32> = bytemuck::cast_slice(&data).to_vec();
    drop(data);
    staging.unmap();
    values
}

/// The shader's aspect-range and curvature filter functions agree with the CPU helpers at a grid
/// of inputs and the wrap-past-north and hard/soft edge cases, to f32 rounding (tolerance 1e-4:
/// the only source of divergence is a couple of ulps in the shared float ops).
#[test]
fn gpu_aspect_and_curvature_filters_match_the_cpu() {
    let mut cases: Vec<[f32; 4]> = Vec::new();
    // Aspect range (v = aspect, min_deg, max_deg, fade): wrap past north, plain and inverted
    // ranges, hard and soft edges.
    for &aspect in &[0.0f32, 5.0, 90.0, 180.0, 270.0, 350.0, 355.0, 359.0] {
        for &(min_deg, max_deg) in &[(350.0f32, 10.0f32), (0.0, 90.0), (90.0, 270.0), (10.0, 350.0)] {
            for &fade in &[0.0f32, 2.0, 15.0] {
                cases.push([aspect, min_deg, max_deg, fade]);
            }
        }
    }
    // Curvature band (v = curv, lo, hi, fade): inside, at the edges, past both, hard and soft.
    for &curv in &[-1.0f32, -0.5, 0.0, 0.3, 0.8, 1.0, 1.5] {
        for &(lo, hi) in &[(0.3f32, 1.0f32), (-1.0, 0.0), (0.0, 0.0)] {
            for &fade in &[0.0f32, 0.1, 0.5] {
                cases.push([curv, lo, hi, fade]);
            }
        }
    }

    let (out0, out1) = gpu_filters(&cases);
    assert_eq!(out0.len(), cases.len());
    for (i, &v) in cases.iter().enumerate() {
        for (got, invert) in [(&out0[i], false), (&out1[i], true)] {
            let exp_range = aspect_range_weight(v[0], v[1], v[2], v[3], invert);
            let exp_curv = soft_range(v[0], v[1], v[2], v[3], invert);
            assert!(
                (got[0] - exp_range).abs() < 1e-4,
                "case {v:?} (invert {invert}) range: gpu {} cpu {}",
                got[0],
                exp_range
            );
            assert!(
                (got[1] - exp_curv).abs() < 1e-4,
                "case {v:?} (invert {invert}) curvature: gpu {} cpu {}",
                got[1],
                exp_curv
            );
        }
    }

    // The downhill bearing, including the wrap quadrant (flat ground — `(0, 0)` — is excluded:
    // its bearing is meaningless, and `aspect_band_weight` releases to 1 there before the value
    // is read).
    let dirs: Vec<[f32; 2]> = [
        (0.0f32, 1.0f32), // north
        (1.0, 0.0),       // east
        (0.0, -1.0),      // south
        (-1.0, 0.0),      // west
        (1.0, 1.0),       // north-east
        (-1.0, 1.0),      // north-west
        (1.0, -1.0),      // south-east
        (-1.0, -1.0),     // south-west
    ]
    .into_iter()
    .map(|(x, y)| [x, y])
    .collect();
    let got = gpu_aspect(&dirs);
    for (i, &[dx, dz]) in dirs.iter().enumerate() {
        let exp = aspect_degrees(dx, dz);
        assert!(
            (got[i] - exp).abs() < 1e-3,
            "downhill ({dx}, {dz}): gpu {} cpu {}",
            got[i],
            exp
        );
    }
}
