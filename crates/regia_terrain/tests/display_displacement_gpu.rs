// SPDX-License-Identifier: MPL-2.0
//! The shader's display displacement agrees with its `f64` CPU mirror (ADR-16086).
//!
//! `terrain.wgsl`'s own `display_wave_terms` (the text between its `@display-waves-begin` and
//! `@display-waves-end` markers, which every vertex, shadow, depth and velocity pass reads
//! through `displaced`) runs in a compute pass over a grid of points out to ±4 km, at several
//! display times (one of them a day-long clock) and drawn vertex spacings (full detail, a
//! fading band, a band past the cut). Each result is compared with
//! `DisplayDisplacement::offset_and_gradient_at_spacing` fed the same
//! `DisplayDisplacement::gpu_rows`:
//!
//! - the offset within `DisplayDisplacement::gpu_tolerance_m` for the grid's extent;
//! - the gradient (the shading normal's input) within the same bound scaled by each wave's
//!   angular wavenumber.
//!
//! Lavapipe is enough; no goldens, no timing.

use std::sync::OnceLock;

use regia_render::RenderDevice;
use regia_terrain::{DisplayDisplacement, DisplayWave};
use wgpu::util::DeviceExt;

const TERRAIN_WGSL: &str = include_str!("../src/gpu/terrain.wgsl");
const EXTENT_M: f64 = 4096.0;

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

/// The shader text between the display-wave markers.
fn wave_source() -> &'static str {
    let begin = TERRAIN_WGSL
        .find("// @display-waves-begin")
        .unwrap_or_else(|| panic!("terrain.wgsl has no @display-waves-begin marker"));
    let end = TERRAIN_WGSL
        .find("// @display-waves-end")
        .unwrap_or_else(|| panic!("terrain.wgsl has no @display-waves-end marker"));
    assert!(begin < end, "display-wave markers out of order");
    &TERRAIN_WGSL[begin..end]
}

fn probe_source() -> String {
    format!(
        "struct Probe {{
    waves: array<vec4<f32>, 4>,
    phase: vec4<f32>,
    spacing: f32,
    count: u32,
    pad0: u32,
    pad1: u32,
}};
@group(0) @binding(0) var<uniform> probe_in: Probe;
@group(0) @binding(1) var<storage, read> points: array<vec2<f32>>;
@group(0) @binding(2) var<storage, read_write> out: array<vec4<f32>>;

{}

@compute @workgroup_size(64, 1, 1)
fn probe(@builtin(global_invocation_id) gid: vec3<u32>) {{
    if (gid.x >= probe_in.count) {{
        return;
    }}
    let w = probe_in.waves;
    let g = display_wave_terms(points[gid.x], probe_in.spacing, w[0], w[1], w[2], w[3], probe_in.phase);
    out[gid.x] = vec4<f32>(g, 0.0);
}}
",
        wave_source()
    )
}

/// Runs the shader's wave sum at `points` with the uniform rows of `disp` at `time_s`.
fn shader_terms(disp: &DisplayDisplacement, time_s: f64, spacing: f32, points: &[[f32; 2]]) -> Vec<[f32; 4]> {
    let rd = device();
    let (d, q) = (&rd.device, &rd.queue);
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("display wave probe"),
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
    let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("display wave probe"),
        entries: &[
            entry(
                0,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
            ),
            entry(1, storage(true)),
            entry(2, storage(false)),
        ],
    });
    let pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("display wave probe"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("display wave probe"),
        layout: Some(&pipeline_layout),
        module: &module,
        entry_point: Some("probe"),
        compilation_options: Default::default(),
        cache: None,
    });
    let rows = disp.gpu_rows(time_s);
    let mut uniform: Vec<u8> = Vec::with_capacity(96);
    for row in rows.waves {
        for v in row {
            uniform.extend_from_slice(&v.to_le_bytes());
        }
    }
    for v in rows.phase {
        uniform.extend_from_slice(&v.to_le_bytes());
    }
    uniform.extend_from_slice(&spacing.to_le_bytes());
    for v in [points.len() as u32, 0, 0] {
        uniform.extend_from_slice(&v.to_le_bytes());
    }
    let uniform = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("display probe uniform"),
        contents: &uniform,
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let flat: Vec<f32> = points.iter().flat_map(|p| [p[0], p[1]]).collect();
    let point_buf = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("display probe points"),
        contents: bytemuck::cast_slice(&flat),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let size = (points.len() * 16) as u64;
    let out = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("display probe out"),
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("display probe readback"),
        size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("display probe bind"),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: point_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: out.as_entire_binding(),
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

/// Four waves of different lengths, directions, speeds and phases (a slope sum under the cap).
fn waves() -> DisplayDisplacement {
    let wave = |amplitude_m, wavelength_m, direction_deg, speed_m_s, phase_turns| DisplayWave {
        amplitude_m,
        wavelength_m,
        direction_deg,
        speed_m_s,
        phase_turns,
    };
    let disp = DisplayDisplacement {
        waves: [
            wave(0.6, 48.0, 30.0, 3.0, 0.1),
            wave(0.25, 13.0, 200.0, 1.5, 0.7),
            wave(0.08, 3.5, 95.0, 0.6, 0.33),
            wave(1.2, 310.0, 300.0, 8.0, 0.0),
        ],
    };
    if let Err(err) = disp.validate() {
        panic!("test waves invalid: {err}");
    }
    disp
}

/// `disp` with only the waves at `keep` left on.
fn only(disp: &DisplayDisplacement, keep: &[usize]) -> DisplayDisplacement {
    let mut out = *disp;
    for (i, w) in out.waves.iter_mut().enumerate() {
        if !keep.contains(&i) {
            w.amplitude_m = 0.0;
        }
    }
    out
}

/// A 41 × 41 grid over ±`EXTENT_M` plus a few irrational offsets so points fall mid-wave.
fn grid() -> Vec<[f32; 2]> {
    let n = 41;
    let mut points = Vec::with_capacity(n * n);
    for j in 0..n {
        for i in 0..n {
            let x = -EXTENT_M + 2.0 * EXTENT_M * i as f64 / (n - 1) as f64;
            let z = -EXTENT_M + 2.0 * EXTENT_M * j as f64 / (n - 1) as f64;
            let jitter = ((i * 7 + j * 13) % 17) as f64 * 0.137;
            let x = (x + jitter).clamp(-EXTENT_M, EXTENT_M);
            let z = (z - jitter * 0.61).clamp(-EXTENT_M, EXTENT_M);
            points.push([x as f32, z as f32]);
        }
    }
    points
}

#[test]
fn shader_display_waves_match_the_f64_mirror() {
    let disp = waves();
    let points = grid();
    let tol = disp.gpu_tolerance_m(EXTENT_M);
    // The gradient carries each wave's error scaled by its angular wavenumber.
    let tol_grad: f64 = (0..disp.waves.len())
        .map(|i| {
            only(&disp, &[i]).gpu_tolerance_m(EXTENT_M) * std::f64::consts::TAU / disp.waves[i].wavelength_m
        })
        .sum();
    assert!(tol < 0.01, "tolerance {tol} m is too loose to mean anything");
    let mut worst = (0.0f64, 0.0f64);
    let mut checked = 0usize;
    // Full detail; a 1 m band, where the 3.5 m wave is mid-fade (3.5 vertices per wave: weight
    // 0.75 on the ramp from 4 to 2); and an 8 m band past the cut of the two shorter waves.
    for spacing in [0.0f32, 1.0, 8.0] {
        for time_s in [0.0, 3.7, 86_400.25] {
            let gpu = shader_terms(&disp, time_s, spacing, &points);
            // The CPU mirror at the GPU's own rounded positions: the f32 points are the inputs.
            for (p, g) in points.iter().zip(&gpu) {
                let cpu = disp.offset_and_gradient_at_spacing(
                    f64::from(p[0]),
                    f64::from(p[1]),
                    time_s,
                    f64::from(spacing),
                );
                let e0 = (f64::from(g[0]) - cpu[0]).abs();
                let e1 = (f64::from(g[1]) - cpu[1])
                    .abs()
                    .max((f64::from(g[2]) - cpu[2]).abs());
                assert!(
                    e0 <= tol,
                    "offset at {p:?}, t {time_s}, spacing {spacing}: gpu {} cpu {} (|e| {e0} > {tol})",
                    g[0],
                    cpu[0]
                );
                assert!(
                    e1 <= tol_grad,
                    "gradient at {p:?}, t {time_s}, spacing {spacing}: gpu {:?} cpu {:?} (|e| {e1} > {tol_grad})",
                    &g[1..3],
                    &cpu[1..]
                );
                worst.0 = worst.0.max(e0);
                worst.1 = worst.1.max(e1);
                checked += 1;
            }
        }
    }
    eprintln!(
        "display waves: {checked} probes, worst offset error {:.3e} m (bound {tol:.3e}), worst gradient error {:.3e} (bound {tol_grad:.3e})",
        worst.0, worst.1
    );
}

#[test]
fn a_band_past_the_cut_drops_short_waves_on_both_sides() {
    // At 8 m spacing the 13 m and 3.5 m waves have under two vertices per wave (weight 0) and
    // the 48 m wave six (fully on). Both sides must agree that the cut waves add nothing.
    let disp = waves();
    let only_long = only(&disp, &[0, 3]);
    let points = grid();
    let gpu = shader_terms(&disp, 3.7, 8.0, &points);
    let gpu_long = shader_terms(&only_long, 3.7, 8.0, &points);
    for ((p, a), b) in points.iter().zip(&gpu).zip(&gpu_long) {
        assert_eq!(a, b, "cut waves leaked into the 8 m band at {p:?}");
        let cpu = disp.offset_and_gradient_at_spacing(f64::from(p[0]), f64::from(p[1]), 3.7, 8.0);
        let cpu_long = only_long.offset_and_gradient_at_spacing(f64::from(p[0]), f64::from(p[1]), 3.7, 8.0);
        assert_eq!(cpu, cpu_long, "cut waves leaked into the CPU 8 m band at {p:?}");
    }
}
