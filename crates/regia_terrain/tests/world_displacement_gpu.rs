// SPDX-License-Identifier: MPL-2.0
//! The shader's world displacement field agrees with its `f32` CPU mirror (ADR-16462).
//!
//! `terrain.wgsl`'s own `world_field` and `world_wave_term` (the text from `fn world_field(` to
//! the `@world-wave-end` marker, which every terrain vertex, shadow, depth and velocity pass reads
//! through `surface_offset`) run in a compute pass over points around several overlapping waves,
//! at several ticks (ramping up, at the peak, ramping down, over), now and at the previous tick.
//! Each result is compared with `WorldField::sample` / `sample_prev` fed the same waves:
//!
//! - the height within `WorldField::gpu_tolerance_m`;
//! - the gradient within the same bound scaled by the steepest bell slope over its half width.
//!
//! Lavapipe is enough; no goldens, no timing.

use std::sync::OnceLock;

use regia_render::RenderDevice;
use regia_terrain::{DisplacementWave, RadialProfile, WorldField};
use wgpu::util::DeviceExt;

const TERRAIN_WGSL: &str = include_str!("../src/gpu/terrain.wgsl");

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

/// `world_field` and `world_wave_term` as `terrain.wgsl` carries them.
fn field_source() -> &'static str {
    let begin = TERRAIN_WGSL
        .find("fn world_field(")
        .unwrap_or_else(|| panic!("terrain.wgsl has no world_field"));
    let end = TERRAIN_WGSL
        .find("// @world-wave-end")
        .unwrap_or_else(|| panic!("terrain.wgsl has no @world-wave-end marker"));
    assert!(begin < end, "world_field after the world-wave marker");
    &TERRAIN_WGSL[begin..end]
}

fn probe_source() -> String {
    format!(
        "struct ProbeFrame {{
    world_head: vec4<u32>,
    world_waves: array<vec4<f32>, 64>,
}};
struct ProbeIn {{
    count: u32,
    prev: u32,
    pad0: u32,
    pad1: u32,
}};
@group(0) @binding(0) var<uniform> frame: ProbeFrame;
@group(0) @binding(1) var<storage, read> points: array<vec2<f32>>;
@group(0) @binding(2) var<storage, read_write> out: array<vec4<f32>>;
@group(0) @binding(3) var<uniform> probe_in: ProbeIn;

{}

@compute @workgroup_size(64, 1, 1)
fn probe(@builtin(global_invocation_id) gid: vec3<u32>) {{
    if (gid.x >= probe_in.count) {{
        return;
    }}
    out[gid.x] = vec4<f32>(world_field(points[gid.x], probe_in.prev != 0u), 0.0);
}}
",
        field_source()
    )
}

/// Runs the shader's field at `points` with `field`'s rows.
fn shader_field(field: &WorldField, prev: bool, points: &[[f32; 2]]) -> Vec<[f32; 4]> {
    let rd = device();
    let (d, q) = (&rd.device, &rd.queue);
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("world field probe"),
        source: wgpu::ShaderSource::Wgsl(probe_source().into()),
    });
    let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty,
        count: None,
    };
    let storage = |read_only| wgpu::BindingType::Buffer {
        ty: wgpu::BufferBindingType::Storage { read_only },
        has_dynamic_offset: false,
        min_binding_size: None,
    };
    let uniform_ty = wgpu::BindingType::Buffer {
        ty: wgpu::BufferBindingType::Uniform,
        has_dynamic_offset: false,
        min_binding_size: None,
    };
    let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("world field probe"),
        entries: &[
            entry(0, uniform_ty),
            entry(1, storage(true)),
            entry(2, storage(false)),
            entry(3, uniform_ty),
        ],
    });
    let pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("world field probe"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("world field probe"),
        layout: Some(&pipeline_layout),
        module: &module,
        entry_point: Some("probe"),
        compilation_options: Default::default(),
        cache: None,
    });
    let rows = field.gpu_rows();
    let mut frame: Vec<u8> = Vec::with_capacity(16 + 16 * rows.waves.len());
    for v in rows.head {
        frame.extend_from_slice(&v.to_le_bytes());
    }
    for row in rows.waves {
        for v in row {
            frame.extend_from_slice(&v.to_le_bytes());
        }
    }
    let frame = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("world probe frame"),
        contents: &frame,
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let mut probe_in: Vec<u8> = Vec::with_capacity(16);
    for v in [points.len() as u32, u32::from(prev), 0, 0] {
        probe_in.extend_from_slice(&v.to_le_bytes());
    }
    let probe_in = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("world probe in"),
        contents: &probe_in,
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let flat: Vec<f32> = points.iter().flat_map(|p| [p[0], p[1]]).collect();
    let point_buf = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("world probe points"),
        contents: bytemuck::cast_slice(&flat),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let size = (points.len() * 16) as u64;
    let out = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("world probe out"),
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("world probe readback"),
        size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("world probe bind"),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: frame.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: point_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: out.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: probe_in.as_entire_binding(),
            },
        ],
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups((points.len() as u32).div_ceil(64), 1, 1);
    }
    encoder.copy_buffer_to_buffer(&out, 0, &readback, 0, size);
    q.submit([encoder.finish()]);
    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    d.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    rx.recv().expect("map callback").expect("map readback");
    let data = slice.get_mapped_range().expect("mapped range");
    let floats: &[f32] = bytemuck::cast_slice(&data);
    let result = floats.as_chunks::<4>().0.to_vec();
    drop(data);
    readback.unmap();
    result
}

/// Three overlapping waves, one a trough, centerd well off the origin like a real map.
fn waves() -> Vec<DisplacementWave> {
    let thumper = DisplacementWave {
        center: [1200.0, -800.0],
        start_tick: 1234,
        tick_hz: 60.0,
        speed: 11.0,
        front_start: 0.0,
        profile: RadialProfile::Bell { half_width: 10.0 },
        max_height: 10.0,
        ramp_up: 3.0,
        ramp_down: 2.0,
    };
    vec![
        thumper,
        DisplacementWave {
            center: [1230.0, -790.0],
            start_tick: 1264,
            speed: 8.0,
            front_start: 5.0,
            profile: RadialProfile::Bell { half_width: 6.0 },
            max_height: -3.0,
            ..thumper
        },
        DisplacementWave {
            center: [1180.0, -830.0],
            start_tick: 1200,
            tick_hz: 30.0,
            speed: 20.0,
            profile: RadialProfile::Bell { half_width: 25.0 },
            max_height: 4.5,
            ramp_up: 0.0,
            ramp_down: 6.0,
            ..thumper
        },
    ]
}

/// A grid around the waves, dense enough to hit every bell many times.
fn points() -> Vec<[f32; 2]> {
    let mut out = Vec::new();
    for i in 0..96 {
        for j in 0..96 {
            out.push([1100.0 + i as f32 * 2.17, -900.0 + j as f32 * 2.03]);
        }
    }
    out
}

#[test]
fn shader_field_matches_the_cpu_mirror() {
    let points = points();
    // Ramping up, peak, ramping down, over; with fractions between ticks.
    for (tick, fraction) in [
        (1300_u64, 0.25_f32),
        (1414, 0.0),
        (1474, 0.5),
        (1534, 0.0),
        (1650, 0.75),
    ] {
        let field = WorldField {
            waves: waves(),
            tick,
            fraction,
            prev: (tick - 1, fraction),
        };
        let tol = field.gpu_tolerance_m(400.0);
        let slope_scale = field
            .waves
            .iter()
            .map(|w| 4.0 / w.profile.half_width())
            .fold(0.0_f32, f32::max);
        for prev in [false, true] {
            let gpu = shader_field(&field, prev, &points);
            let mut on_bell = 0usize;
            for (p, g) in points.iter().zip(&gpu) {
                let cpu = if prev {
                    field.sample_prev(p[0], p[1])
                } else {
                    field.sample(p[0], p[1])
                };
                on_bell += usize::from(cpu[0] != 0.0);
                // A point within rounding of a bell's edge may fall on either side of it.
                let edge = 4.0 * tol;
                let dh = (cpu[0] - g[0]).abs();
                assert!(
                    dh <= tol || cpu[0].abs().max(g[0].abs()) <= edge,
                    "tick {tick}+{fraction} prev {prev} at {p:?}: cpu {} gpu {} (tol {tol})",
                    cpu[0],
                    g[0]
                );
                let gtol = tol * slope_scale + 1.0e-4;
                assert!(
                    (cpu[1] - g[1]).abs() <= gtol && (cpu[2] - g[2]).abs() <= gtol
                        || cpu[0].abs().max(g[0].abs()) <= edge,
                    "tick {tick}+{fraction} prev {prev} at {p:?}: gradient cpu {:?} gpu {:?} (tol {gtol})",
                    &cpu[1..],
                    &g[1..3]
                );
            }
            if tick < 1534 {
                assert!(on_bell > 100, "tick {tick}: only {on_bell} points on a bell");
            }
        }
    }
}

#[test]
fn shader_field_at_rest_is_exactly_zero() {
    let field = WorldField {
        waves: waves(),
        tick: 100_000,
        fraction: 0.0,
        prev: (99_999, 0.0),
    };
    assert_eq!(field.gpu_rows().head[0], 0);
    for g in shader_field(&field, false, &points()) {
        assert_eq!(g, [0.0; 4]);
    }
}
