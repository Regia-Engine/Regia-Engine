// SPDX-License-Identifier: MPL-2.0
//! Cost prototype for the foliage dynamics spec (spec 141, ADR-10904): what the three GPU passes
//! the spec proposes cost on a real adapter, so the spec's per-tier budgets are measured numbers,
//! not guesses. Not engine code: nothing in `regia_render` uses it.
//!
//! 1. **Wind field.** A camera-centred 3D velocity grid (`nx × ny × nz` cells spanning 256 m): mean
//!    wind, three octaves of value-noise turbulence advected with the mean wind (frozen
//!    turbulence), four travelling gust fronts and eight point sources, one thread per cell.
//! 2. **Modal integration.** One thread per plant instance: a trilinear wind sample, the
//!    quadratic drag force, contact against up to 16 pushers (the character and body proxies),
//!    then `modes` damped modal oscillators advanced by their exact one-step transition
//!    matrix (precomputed per species and step on the CPU), ping-ponged so the previous state
//!    stays readable for motion vectors.
//! 3. **Bone reconstruction.** One thread per bone: `Σ_k shape[bone][k] · q_k` for a
//!    displacement and two bend angles, written as two `vec4`s (what a skinned vertex stage or
//!    the cluster-bounds pass reads).
//!
//! Each pass runs `reps` times with begin/end timestamps; the median is printed. `FOLIAGE_BATCH=<n>` records each
//! dispatch `n` times inside its pass and divides (some drivers stamp a pass of fewer than about 1000 workgroups as
//! nearly free; a batch of 8 or more measures it). `FOLIAGE_PUSHERS=<0-16>` and `FOLIAGE_POINT_WIND=1` take the
//! contact loop and the volume reads out of the modal pass, to see which one costs. `FOLIAGE_AOS=1` stores the modal
//! state plant-major instead of mode-major, and `FOLIAGE_INTERLEAVED=1` interleaves species across neighbouring
//! plants instead of sorting them; spec 141 § 15.3 records what each costs. `FOLIAGE_GRID=64x16x64` sizes the
//! wind volume (default 128x32x128; it spans 256 m either way). `--verify`
//! drives the plants with a constant wind and no pushers and compares the GPU modal state after
//! 240 steps with a CPU `f32` mirror of the same recurrence (the spec's CPU-mirror claim).
//!
//! `foliage_modal_cost [instances 65536] [modes 16] [bones 16] [reps 32] [--verify] [--sweep]`
//! Adapter selection: `REGIA_GPU_INDEX` / `REGIA_GPU_NAME`.

use std::time::Instant;

use regia_render::RenderDevice;
use wgpu::util::DeviceExt;

const SPECIES: u32 = 8;
const PUSHERS: u32 = 16;
const DT: f32 = 1.0 / 60.0;

const SHADER: &str = r#"
struct Params {
    counts: vec4<u32>,   // instances, modes, bones, pushers
    grid: vec4<u32>,     // nx, ny, nz, verify
    time: vec4<f32>,     // t, wind sampling (< 0: the mean only, no volume reads), cell size, mean speed
    mean: vec4<f32>,     // mean wind xyz, turbulence
};
@group(0) @binding(0) var<uniform> P: Params;
@group(0) @binding(1) var<storage, read_write> wind: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> instances: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> species: array<vec4<f32>>;   // 3 vec4 per (species, mode)
@group(0) @binding(4) var<storage, read> pushers: array<vec4<f32>>;   // pos+radius, vel+mass
@group(0) @binding(5) var<storage, read> state_in: array<vec2<f32>>;
@group(0) @binding(6) var<storage, read_write> state_out: array<vec2<f32>>;
@group(0) @binding(7) var<storage, read> shapes: array<vec4<f32>>;    // 2 vec4 per (species, bone, mode)
@group(0) @binding(8) var<storage, read_write> bones: array<vec4<f32>>;

// Modal state slot of plant `i`, mode `k`: mode-major (all plants' mode k contiguous) unless the host
// substitutes the plant-major layout (`FOLIAGE_AOS=1`).
fn sidx(i: u32, k: u32) -> u32 {
    return STATE_INDEX;
}

fn hash3(p: vec3<i32>) -> f32 {
    var h = (u32(p.x) * 73856093u) ^ (u32(p.y) * 19349663u) ^ (u32(p.z) * 83492791u);
    h = (h ^ (h >> 13u)) * 1274126177u;
    h = h ^ (h >> 16u);
    return f32(h & 0xffffu) / 32767.5 - 1.0;
}

fn vnoise(p: vec3<f32>) -> f32 {
    let i = vec3<i32>(floor(p));
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = mix(mix(hash3(i), hash3(i + vec3(1, 0, 0)), u.x),
                mix(hash3(i + vec3(0, 1, 0)), hash3(i + vec3(1, 1, 0)), u.x), u.y);
    let b = mix(mix(hash3(i + vec3(0, 0, 1)), hash3(i + vec3(1, 0, 1)), u.x),
                mix(hash3(i + vec3(0, 1, 1)), hash3(i + vec3(1, 1, 1)), u.x), u.y);
    return mix(a, b, u.z);
}

@compute @workgroup_size(64)
fn wind_field(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = P.grid.x * P.grid.y * P.grid.z;
    let c = id.x;
    if c >= n { return; }
    let x = c % P.grid.x;
    let y = (c / P.grid.x) % P.grid.y;
    let z = c / (P.grid.x * P.grid.y);
    let cell = P.time.z;
    let world = vec3<f32>(f32(x), f32(y), f32(z)) * cell - vec3<f32>(f32(P.grid.x) * cell * 0.5, 0.0, f32(P.grid.z) * cell * 0.5);
    let t = P.time.x;
    var u = P.mean.xyz;
    if P.grid.w == 0u {
        // Frozen turbulence: the pattern travels with the mean wind (Taylor).
        let adv = world - P.mean.xyz * t;
        var turb = vec3<f32>(0.0);
        var scale = 1.0 / 24.0;
        var amp = 1.0;
        for (var o = 0; o < 3; o = o + 1) {
            let q = adv * scale;
            turb = turb + amp * vec3<f32>(vnoise(q), 0.3 * vnoise(q + vec3(17.0)), vnoise(q + vec3(31.0)));
            scale = scale * 2.0;
            amp = amp * 0.5;
        }
        // Height profile (log-law shaped) and turbulence intensity.
        let h = max(world.y, 0.2);
        let profile = log(h / 0.05) / log(10.0 / 0.05);
        u = u * profile + turb * P.mean.w * P.time.w;
        // Gust fronts: planar bands that travel downwind at the mean speed.
        let dir = normalize(vec2<f32>(P.mean.x, P.mean.z) + vec2<f32>(1e-4, 0.0));
        for (var g = 0; g < 4; g = g + 1) {
            let start = f32(g) * 90.0 - 200.0;
            let s = dot(world.xz, dir) - (start + P.time.w * t);
            let band = smoothstep(-12.0, 0.0, s) * (1.0 - smoothstep(0.0, 30.0, s));
            u = vec3<f32>(u.x + dir.x * band * 0.6 * P.time.w, u.y, u.z + dir.y * band * 0.6 * P.time.w);
        }
        // Point sources (explosions, rotors, vehicles): radial pushes with a falloff.
        for (var s = 0u; s < 8u; s = s + 1u) {
            let src = vec3<f32>(f32(s) * 29.0 - 100.0, 1.0, f32(s % 3u) * 41.0 - 60.0);
            let d = world - src;
            let r2 = dot(d, d) + 1.0;
            u = u + d * (40.0 / (r2 * sqrt(r2)));
        }
    }
    wind[c] = vec4<f32>(u, 0.0);
}

fn wind_at(p: vec3<f32>) -> vec3<f32> {
    let cell = P.time.z;
    let g = (p + vec3<f32>(f32(P.grid.x) * cell * 0.5, 0.0, f32(P.grid.z) * cell * 0.5)) / cell;
    let maxc = vec3<f32>(f32(P.grid.x) - 1.001, f32(P.grid.y) - 1.001, f32(P.grid.z) - 1.001);
    let gc = clamp(g, vec3<f32>(0.0), maxc);
    let i = vec3<u32>(floor(gc));
    let f = gc - floor(gc);
    let sx = 1u;
    let sy = P.grid.x;
    let sz = P.grid.x * P.grid.y;
    let b = i.x + i.y * sy + i.z * sz;
    let c00 = mix(wind[b].xyz, wind[b + sx].xyz, f.x);
    let c10 = mix(wind[b + sy].xyz, wind[b + sy + sx].xyz, f.x);
    let c01 = mix(wind[b + sz].xyz, wind[b + sz + sx].xyz, f.x);
    let c11 = mix(wind[b + sz + sy].xyz, wind[b + sz + sy + sx].xyz, f.x);
    return mix(mix(c00, c10, f.y), mix(c01, c11, f.y), f.z);
}

@compute @workgroup_size(64)
fn modal_step(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if i >= P.counts.x { return; }
    let inst = instances[i];
    let sp = u32(inst.w);
    let modes = P.counts.y;
    // Quadratic drag on the plant's centre of pressure (0.5 rho Cd A folded into species slot).
    var u = P.mean.xyz;
    if P.time.y >= 0.0 {
        u = wind_at(inst.xyz + vec3<f32>(0.0, 2.0, 0.0));
    }
    var force = 0.6 * length(u) * u;
    // Contact: each pusher is a vertical capsule; penetration pushes, the pusher's momentum adds.
    for (var p = 0u; p < P.counts.w; p = p + 1u) {
        let a = pushers[2u * p];
        let v = pushers[2u * p + 1u];
        let d = inst.xz - a.xz;
        let dist = length(d) + 1e-4;
        let reach = a.w + 1.0;
        if dist < reach {
            let pen = reach - dist;
            let dir = vec3<f32>(d.x / dist, 0.0, d.y / dist);
            force = force + dir * (400.0 * pen) + v.xyz * (v.w * 0.05 * pen);
        }
    }
    for (var k = 0u; k < modes; k = k + 1u) {
        let m = (sp * modes + k) * 3u;
        let a = species[m];       // transition matrix rows
        let b = species[m + 1u];  // forcing column (2), wind projection x, z
        let w = species[m + 2u];  // wind projection y
        let f = b.z * force.x + w.x * force.y + b.w * force.z;
        let s = state_in[sidx(i, k)];
        state_out[sidx(i, k)] = vec2<f32>(a.x * s.x + a.y * s.y + b.x * f,
                                             a.z * s.x + a.w * s.y + b.y * f);
    }
}

@compute @workgroup_size(64)
fn bone_rebuild(@builtin(global_invocation_id) id: vec3<u32>) {
    let nb = P.counts.z;
    let total = P.counts.x * nb;
    let g = id.x + id.y * 65535u * 64u;
    if g >= total { return; }
    let i = g / nb;
    let b = g % nb;
    let sp = u32(instances[i].w);
    let modes = P.counts.y;
    var disp = vec3<f32>(0.0);
    var ang = vec3<f32>(0.0);
    for (var k = 0u; k < modes; k = k + 1u) {
        let q = state_out[sidx(i, k)].x;
        let s = ((sp * nb + b) * modes + k) * 2u;
        disp = disp + shapes[s].xyz * q;
        ang = ang + vec3<f32>(shapes[s].w, shapes[s + 1u].xy) * q;
    }
    bones[2u * g] = vec4<f32>(disp, ang.x);
    bones[2u * g + 1u] = vec4<f32>(ang.yz, 0.0, 1.0);
}
"#;

fn arg(i: usize, default: u32) -> u32 {
    std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with("--"))
        .nth(i)
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Pushers each plant tests (`FOLIAGE_PUSHERS`, default and maximum 16).
fn pushers() -> u32 {
    std::env::var("FOLIAGE_PUSHERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(PUSHERS)
        .min(PUSHERS)
}

/// `FOLIAGE_POINT_WIND=1`: the modal pass uses the mean wind instead of the volume (isolates the trilinear reads).
fn point_wind() -> bool {
    std::env::var("FOLIAGE_POINT_WIND").is_ok_and(|v| v == "1")
}

/// `FOLIAGE_AOS=1`: modal state stored plant-major (the slow layout on small-cache GPUs) instead of mode-major.
fn plant_major() -> bool {
    std::env::var("FOLIAGE_AOS").is_ok_and(|v| v == "1")
}

/// `FOLIAGE_INTERLEAVED=1`: neighbouring plants are different species (the worst case for the shape loads) instead
/// of plants sorted by species.
fn interleaved_species() -> bool {
    std::env::var("FOLIAGE_INTERLEAVED").is_ok_and(|v| v == "1")
}

/// Near wind volume cells (`FOLIAGE_GRID=<x>x<y>x<z>`, default 128x32x128); it always spans 256 m across.
fn grid() -> [u32; 3] {
    let parsed = std::env::var("FOLIAGE_GRID").ok().and_then(|v| {
        let mut it = v
            .split('x')
            .map(|n| n.parse::<u32>().ok().filter(|n| (2..=512).contains(n)));
        Some([it.next()??, it.next()??, it.next()??])
    });
    parsed.unwrap_or([128, 32, 128])
}

/// Dispatches per pass (`FOLIAGE_BATCH`, default 1).
fn dispatch_batch() -> u32 {
    std::env::var("FOLIAGE_BATCH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1u32)
        .max(1)
}

fn flag(name: &str) -> bool {
    std::env::args().any(|a| a == name)
}

/// Exact one-step transition of `q'' + 2ζω q' + ω² q = f` over `dt` with `f` held constant over
/// the step (zero-order hold): `[q, q'] ← A [q, q'] + B f`. Returns `(A row-major, B)`.
fn modal_step_matrix(omega: f64, zeta: f64, dt: f64) -> ([f32; 4], [f32; 2]) {
    let wd = omega * (1.0 - zeta * zeta).sqrt();
    let e = (-zeta * omega * dt).exp();
    let (s, c) = (wd * dt).sin_cos();
    let a00 = e * (c + zeta * omega / wd * s);
    let a01 = e * s / wd;
    let a10 = -e * omega * omega / wd * s;
    let a11 = e * (c - zeta * omega / wd * s);
    // Zero-order hold forcing: B = A^-1 (A - I) ... closed form for unit mass.
    let b0 = (1.0 - a00) / (omega * omega);
    let b1 = a01;
    (
        [a00 as f32, a01 as f32, a10 as f32, a11 as f32],
        [b0 as f32, b1 as f32],
    )
}

struct Config {
    instances: u32,
    modes: u32,
    bones: u32,
    reps: u32,
}

/// Species tables: per (species, mode) 3 vec4; per (species, bone, mode) 2 vec4.
fn species_tables(modes: u32, bones: u32) -> (Vec<[f32; 4]>, Vec<[f32; 4]>) {
    let mut sp = Vec::new();
    let mut shapes = Vec::new();
    for s in 0..SPECIES {
        for k in 0..modes {
            // A plant's first mode near 0.3-1.2 Hz (measured trees), higher modes spread up.
            let f0 = 0.3 + 0.12 * s as f64;
            let omega = 2.0 * std::f64::consts::PI * f0 * (1.0 + 1.7 * k as f64);
            let zeta = 0.06 + 0.01 * k as f64;
            let (a, b) = modal_step_matrix(omega, zeta, DT as f64);
            let proj = 1.0 / (1.0 + k as f32);
            sp.push(a);
            sp.push([b[0], b[1], proj, 0.5 * proj]);
            sp.push([0.1 * proj, 0.0, 0.0, 0.0]);
        }
        for b in 0..bones {
            for k in 0..modes {
                let h = (b + 1) as f32 / bones as f32;
                let phase = (k as f32 + 1.0) * h;
                shapes.push([h * h, 0.0, h * phase.sin(), phase.cos() * 0.1]);
                shapes.push([0.05 * h, 0.02 * h, 0.0, 0.0]);
            }
        }
    }
    (sp, shapes)
}

fn instances(n: u32) -> Vec<[f32; 4]> {
    // A seeded scatter over 240 m × 240 m (inside the 256 m grid).
    let mut seed = 0x9E37_79B9_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f32 / u32::MAX as f32
    };
    (0..n)
        .map(|i| {
            [
                next() * 240.0 - 120.0,
                0.0,
                next() * 240.0 - 120.0,
                if interleaved_species() {
                    (i % SPECIES) as f32
                } else {
                    // Sorted by species, as a renderer batches plants by mesh.
                    (i as u64 * SPECIES as u64 / n as u64) as f32
                },
            ]
        })
        .collect()
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v.get(v.len() / 2).copied().unwrap_or(0.0)
}

struct Gpu<'a> {
    device: &'a RenderDevice,
    wind: wgpu::ComputePipeline,
    modal: wgpu::ComputePipeline,
    bones: wgpu::ComputePipeline,
}

impl<'a> Gpu<'a> {
    fn new(device: &'a RenderDevice) -> Self {
        let module = device.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("foliage modal cost"),
            source: wgpu::ShaderSource::Wgsl(
                SHADER
                    .replace(
                        "STATE_INDEX",
                        if plant_major() {
                            "i * P.counts.y + k"
                        } else {
                            "k * P.counts.x + i"
                        },
                    )
                    .into(),
            ),
        });
        let pipe = |entry: &str| {
            device
                .device
                .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: None,
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: None,
                })
        };
        Self {
            device,
            wind: pipe("wind_field"),
            modal: pipe("modal_step"),
            bones: pipe("bone_rebuild"),
        }
    }

    fn storage(&self, label: &str, bytes: &[u8], extra: wgpu::BufferUsages) -> wgpu::Buffer {
        self.device
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents: bytes,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | extra,
            })
    }

    /// Runs one configuration; returns (wind ms, modal ms, bones ms) medians and the final state
    /// when `readback`.
    fn run(&self, cfg: &Config, verify: bool) -> ([f64; 3], Vec<[f32; 2]>) {
        let d = &self.device.device;
        let q = &self.device.queue;
        let (sp, shapes) = species_tables(cfg.modes, cfg.bones);
        let inst = instances(cfg.instances);
        let mut push = Vec::new();
        for p in 0..PUSHERS {
            let pos = [p as f32 * 13.0 - 100.0, 0.0, (p % 4) as f32 * 9.0 - 20.0, 0.4];
            let vel = [1.5, 0.0, 0.5, 80.0];
            push.push(pos);
            push.push(vel);
        }
        let [nx, ny, nz] = grid();
        let cells = (nx * ny * nz) as u64;
        let state_len = (cfg.instances as u64 * cfg.modes as u64 * 8).max(16);
        let bones_len = (cfg.instances as u64 * cfg.bones as u64 * 32).max(32);
        let params = |t: f32| -> [u32; 16] {
            let f = |x: f32| x.to_bits();
            [
                cfg.instances,
                cfg.modes,
                cfg.bones,
                if verify { 0 } else { pushers() },
                nx,
                ny,
                nz,
                u32::from(verify),
                f(t),
                f(if point_wind() { -1.0 } else { DT }),
                f(256.0 / nx as f32),
                f(6.0),
                f(6.0),
                f(0.0),
                f(1.5),
                f(0.35),
            ]
        };
        let ubo = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("params"),
            size: 64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        q.write_buffer(&ubo, 0, bytemuck::cast_slice(&params(0.0)));
        let wind = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wind"),
            size: cells * 16,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let none = wgpu::BufferUsages::empty();
        let inst_b = self.storage("instances", bytemuck::cast_slice(&inst), none);
        let sp_b = self.storage("species", bytemuck::cast_slice(&sp), none);
        let push_b = self.storage("pushers", bytemuck::cast_slice(&push), none);
        let shape_b = self.storage("shapes", bytemuck::cast_slice(&shapes), none);
        let state = [0, 1].map(|_| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("state"),
                size: state_len,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            })
        });
        let bones = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bones"),
            size: bones_len,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let group = |pipe: &wgpu::ComputePipeline, read: usize| {
            let all: [(u32, &wgpu::Buffer); 9] = [
                (0, &ubo),
                (1, &wind),
                (2, &inst_b),
                (3, &sp_b),
                (4, &push_b),
                (5, &state[read]),
                (6, &state[1 - read]),
                (7, &shape_b),
                (8, &bones),
            ];
            // Auto layouts keep only the bindings an entry point uses.
            let used: &[u32] = if std::ptr::eq(pipe, &self.wind) {
                &[0, 1]
            } else if std::ptr::eq(pipe, &self.modal) {
                &[0, 1, 2, 3, 4, 5, 6]
            } else {
                &[0, 2, 6, 7, 8]
            };
            let entries: Vec<wgpu::BindGroupEntry> = all
                .iter()
                .filter(|(b, _)| used.contains(b))
                .map(|(b, buf)| wgpu::BindGroupEntry {
                    binding: *b,
                    resource: buf.as_entire_binding(),
                })
                .collect();
            d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &pipe.get_bind_group_layout(0),
                entries: &entries,
            })
        };
        let wind_g = group(&self.wind, 0);
        let modal_g = [group(&self.modal, 0), group(&self.modal, 1)];
        let bones_g = [group(&self.bones, 0), group(&self.bones, 1)];

        let stamps = self
            .device
            .device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY);
        let queries = cfg.reps * 6;
        let set = stamps.then(|| {
            d.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("foliage stamps"),
                ty: wgpu::QueryType::Timestamp,
                count: queries,
            })
        });
        let resolve = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("resolve"),
            size: queries as u64 * 8,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let read = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("read stamps"),
            size: queries as u64 * 8,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let wg = |n: u64| -> (u32, u32) {
            let groups = n.div_ceil(64);
            if groups <= 65535 {
                (groups as u32, 1)
            } else {
                (65535, groups.div_ceil(65535) as u32)
            }
        };
        let steps = if verify { 240 } else { cfg.reps };
        let batch = if verify { 1 } else { dispatch_batch() };
        let mut wall = Vec::new();
        let mut parity = 0usize;
        for r in 0..steps {
            q.write_buffer(&ubo, 0, bytemuck::cast_slice(&params(r as f32 * DT)));
            let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            let ts = |k: u32| {
                set.as_ref()
                    .filter(|_| r < cfg.reps)
                    .map(|s| wgpu::ComputePassTimestampWrites {
                        query_set: s,
                        beginning_of_pass_write_index: Some(r * 6 + 2 * k),
                        end_of_pass_write_index: Some(r * 6 + 2 * k + 1),
                    })
            };
            {
                let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("wind field"),
                    timestamp_writes: ts(0),
                });
                pass.set_pipeline(&self.wind);
                pass.set_bind_group(0, &wind_g, &[]);
                let (x, y) = wg(cells);
                for _ in 0..batch {
                    pass.dispatch_workgroups(x, y, 1);
                }
            }
            {
                let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("modal step"),
                    timestamp_writes: ts(1),
                });
                pass.set_pipeline(&self.modal);
                pass.set_bind_group(0, &modal_g[parity], &[]);
                // The modal kernel indexes with id.x only: instances ≤ 65535 × 64 here.
                let (x, _) = wg(cfg.instances as u64);
                for _ in 0..batch {
                    pass.dispatch_workgroups(x, 1, 1);
                }
            }
            {
                let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("bone rebuild"),
                    timestamp_writes: ts(2),
                });
                pass.set_pipeline(&self.bones);
                pass.set_bind_group(0, &bones_g[parity], &[]);
                let (x, y) = wg(cfg.instances as u64 * cfg.bones as u64);
                for _ in 0..batch {
                    pass.dispatch_workgroups(x, y, 1);
                }
            }
            let t = Instant::now();
            q.submit([enc.finish()]);
            let _ = d.poll(wgpu::PollType::wait_indefinitely());
            wall.push(t.elapsed().as_secs_f64() * 1e3);
            parity = 1 - parity;
        }
        let mut ms = [0.0; 3];
        if let Some(set) = &set {
            let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            enc.resolve_query_set(set, 0..queries, &resolve, 0);
            enc.copy_buffer_to_buffer(&resolve, 0, &read, 0, queries as u64 * 8);
            q.submit([enc.finish()]);
            let stamps = map_read(self.device, &read);
            let ticks: &[u64] = bytemuck::cast_slice(&stamps);
            let period = q.get_timestamp_period() as f64;
            for (k, slot) in ms.iter_mut().enumerate() {
                *slot = median(
                    (0..cfg.reps as usize)
                        .map(|r| {
                            let a = ticks[r * 6 + 2 * k];
                            let b = ticks[r * 6 + 2 * k + 1];
                            b.saturating_sub(a) as f64 * period / 1e6 / batch as f64
                        })
                        .collect(),
                );
            }
        } else {
            ms[0] = median(wall) / batch as f64;
        }
        let mut final_state = Vec::new();
        if verify {
            // The last step wrote state[parity ^ 1] ... parity was flipped after it: it read
            // `parity` before the flip, wrote the other one, which is the current `parity`.
            let last = &state[parity];
            let copy = d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("state read"),
                size: state_len,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            enc.copy_buffer_to_buffer(last, 0, &copy, 0, state_len);
            q.submit([enc.finish()]);
            let bytes = map_read(self.device, &copy);
            final_state = bytemuck::cast_slice::<u8, [f32; 2]>(&bytes).to_vec();
        }
        (ms, final_state)
    }
}

fn map_read(device: &RenderDevice, buffer: &wgpu::Buffer) -> Vec<u8> {
    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    let _ = device.device.poll(wgpu::PollType::wait_indefinitely());
    let out = match slice.get_mapped_range() {
        Ok(view) => view.to_vec(),
        Err(err) => {
            eprintln!("map failed: {err:?}");
            Vec::new()
        }
    };
    buffer.unmap();
    out
}

/// CPU mirror of `modal_step` under the constant verify wind (no pushers, no turbulence): the
/// wind is the mean wind alone.
fn cpu_mirror(cfg: &Config, steps: u32) -> Vec<[f32; 2]> {
    let (sp, _) = species_tables(cfg.modes, cfg.bones);
    let inst = instances(cfg.instances);
    let u = [6.0_f32, 0.0, 1.5];
    let len = (u[0] * u[0] + u[1] * u[1] + u[2] * u[2]).sqrt();
    let force = u.map(|c| 0.6 * len * c);
    let mut state = vec![[0.0_f32; 2]; (cfg.instances * cfg.modes) as usize];
    for _ in 0..steps {
        for (i, p) in inst.iter().enumerate() {
            let s = p[3] as u32;
            for k in 0..cfg.modes {
                let m = ((s * cfg.modes + k) * 3) as usize;
                let (a, b, w) = (sp[m], sp[m + 1], sp[m + 2]);
                let f = b[2] * force[0] + w[0] * force[1] + b[3] * force[2];
                let st = &mut state[i * cfg.modes as usize + k as usize];
                *st = [
                    a[0] * st[0] + a[1] * st[1] + b[0] * f,
                    a[2] * st[0] + a[3] * st[1] + b[1] * f,
                ];
            }
        }
    }
    state
}

fn main() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("no GPU adapter: {err}");
            std::process::exit(2);
        }
    };
    let info = device.adapter.get_info();
    println!("adapter: {} ({:?})", info.name, info.backend);
    let gpu = Gpu::new(&device);
    let reps = arg(3, 32).max(3);
    if flag("--verify") {
        let cfg = Config {
            instances: 4096,
            modes: 8,
            bones: 1,
            reps,
        };
        // Verify mode: the grid holds the mean wind alone (no profile, turbulence, gusts or
        // sources), so the mirror drives every plant with the same constant drag force.
        let (_, gpu_state) = gpu.run(&cfg, true);
        let cpu = cpu_mirror(&cfg, 240);
        let mut worst = 0.0_f32;
        let mut peak = 0.0_f32;
        let (n, modes) = (cfg.instances as usize, cfg.modes as usize);
        let at = |i: usize, k: usize| if plant_major() { i * modes + k } else { k * n + i };
        let gpu_state: Vec<[f32; 2]> = (0..n * modes)
            .map(|j| {
                gpu_state
                    .get(at(j / modes, j % modes))
                    .copied()
                    .unwrap_or([f32::NAN; 2])
            })
            .collect();
        for (g, c) in gpu_state.iter().zip(&cpu) {
            worst = worst.max((g[0] - c[0]).abs());
            peak = peak.max(c[0].abs());
        }
        println!(
            "verify: {} modal states after 240 steps, max |q_gpu - q_cpu| = {worst:.3e} (peak |q| {peak:.3e}, relative {:.3e})",
            cpu.len(),
            worst / peak.max(1e-30)
        );
        return;
    }
    let configs: Vec<Config> = if flag("--sweep") {
        [
            (65_536, 16, 16),
            (16_384, 16, 64),
            (262_144, 8, 4),
            (1_048_576, 8, 1),
            (16_384, 8, 16),
            (4_096, 4, 16),
        ]
        .into_iter()
        .map(|(instances, modes, bones)| Config {
            instances,
            modes,
            bones,
            reps,
        })
        .collect()
    } else {
        vec![Config {
            instances: arg(0, 65_536),
            modes: arg(1, 16),
            bones: arg(2, 16),
            reps,
        }]
    };
    println!(
        "wind grid {}x{}x{} ({} cells over 256 m), {} pushers, dt {DT:.4}",
        grid()[0],
        grid()[1],
        grid()[2],
        grid().iter().product::<u32>(),
        pushers()
    );
    println!("instances  modes  bones/inst  total bones  wind ms  modal ms  bones ms");
    for cfg in &configs {
        let (ms, _) = gpu.run(cfg, false);
        println!(
            "{:>9}  {:>5}  {:>10}  {:>11}  {:>7.3}  {:>8.3}  {:>8.3}",
            cfg.instances,
            cfg.modes,
            cfg.bones,
            cfg.instances as u64 * cfg.bones as u64,
            ms[0],
            ms[1],
            ms[2]
        );
    }
}
