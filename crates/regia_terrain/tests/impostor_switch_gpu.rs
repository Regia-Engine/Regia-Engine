// SPDX-License-Identifier: MPL-2.0
//! GPU mesh and impostor pictures for the handoff score (ADR-16493).
//!
//! The compute shader is this file, not a `.wgsl` asset: it ray-casts the stand-in and samples
//! the baked card the way `scatter/impostor_check.rs` does. Production impostor shaders are
//! unchanged. No adapter skips the draw. `REGIA_GPU_STRICT=1` fails that skip.
//! `REGIA_IMPOSTOR_BROKEN_MUST_PASS=1` requires a one-cell shift to stay within
//! `SHIFT_FLIP_MARGIN` of that tree's honest score.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_render::RenderDevice;
use regia_terrain::scatter::impostor_check::{
    BACKGROUND_SRGB, BakedTree, CaptureShift, CheckRequest, KEY_LIGHT, PairImages, SHIFT_FLIP_MARGIN,
    SWITCH_FLIP_MEAN_BOUND, SampleTree, bake_sample, pair_flip, switch_views, view_frame,
};
use wgpu::util::DeviceExt;

const SHADER: &str = r#"
struct Params {
    eye: vec4<f32>,
    forward: vec4<f32>,
    right: vec4<f32>,
    up: vec4<f32>,
    frame: vec4<f32>,
    shape: vec4<f32>,
    light: vec4<f32>,
    bg: vec4<f32>,
    counts: vec4<f32>,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> tris: array<f32>;
@group(0) @binding(2) var<storage, read> albedo: array<u32>;
@group(0) @binding(3) var<storage, read> normals: array<u32>;
@group(0) @binding(4) var<storage, read_write> mesh_px: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read_write> imp_px: array<vec4<f32>>;

fn srgb_to_linear(c: f32) -> f32 {
    if (c <= 0.04045) {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn linear_to_srgb(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    if (x <= 0.0031308) {
        return x * 12.92;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn encode(c: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(linear_to_srgb(c.x), linear_to_srgb(c.y), linear_to_srgb(c.z));
}

fn oct_encode(d: vec3<f32>) -> vec2<f32> {
    let s = max(abs(d.x) + max(d.y, 0.0) + abs(d.z), 1.0e-6);
    let p = vec2<f32>(d.x, d.z) / s;
    return vec2<f32>(p.x + p.y, p.x - p.y);
}

fn oct_decode(e: vec2<f32>) -> vec3<f32> {
    let px = (e.x + e.y) * 0.5;
    let pz = (e.x - e.y) * 0.5;
    let y = 1.0 - abs(px) - abs(pz);
    return normalize(vec3<f32>(px, max(y, 0.0), pz));
}

fn basis_right(forward: vec3<f32>) -> vec3<f32> {
    let r = cross(vec3<f32>(0.0, 1.0, 0.0), forward);
    if (dot(r, r) < 1.0e-8) {
        return vec3<f32>(1.0, 0.0, 0.0);
    }
    return normalize(r);
}

fn shade_of(albedo_lin: vec3<f32>, normal: vec3<f32>) -> vec3<f32> {
    let light = normalize(params.light.xyz);
    let shade = 0.18 + 0.82 * max(dot(normal, light), 0.0);
    return albedo_lin * shade;
}

fn hits_sphere(eye: vec3<f32>, dir: vec3<f32>, centre: vec3<f32>, radius: f32) -> bool {
    let oc = eye - centre;
    let b = dot(oc, dir);
    let c = dot(oc, oc) - radius * radius;
    let disc = b * b - c;
    if (disc < 0.0) {
        return false;
    }
    return -b + sqrt(disc) > 1.0e-4;
}

// The hit colour is in xyz and the flag is w. The normal is returned beside it.
struct MeshHit {
    colour: vec3<f32>,
    normal: vec3<f32>,
    hit: f32,
}

fn closest(eye: vec3<f32>, dir: vec3<f32>) -> MeshHit {
    let centre = vec3<f32>(0.0, params.shape.y, 0.0);
    if (!hits_sphere(eye, dir, centre, params.shape.x * 1.05)) {
        return MeshHit(vec3<f32>(0.0), vec3<f32>(0.0, 1.0, 0.0), 0.0);
    }
    var best_t = 1.0e30;
    var colour = vec3<f32>(0.0);
    var normal = vec3<f32>(0.0, 1.0, 0.0);
    var found = 0.0;
    let count = u32(params.counts.x);
    for (var i = 0u; i < count; i = i + 1u) {
        let b = i * 24u;
        let v0 = vec3<f32>(tris[b], tris[b + 1u], tris[b + 2u]);
        let v1 = vec3<f32>(tris[b + 3u], tris[b + 4u], tris[b + 5u]);
        let v2 = vec3<f32>(tris[b + 6u], tris[b + 7u], tris[b + 8u]);
        let e1 = v1 - v0;
        let e2 = v2 - v0;
        let p = cross(dir, e2);
        let det = dot(e1, p);
        if (abs(det) < 1.0e-8) {
            continue;
        }
        let inv = 1.0 / det;
        let tvec = eye - v0;
        let u = dot(tvec, p) * inv;
        if (u < 0.0 || u > 1.0) {
            continue;
        }
        let q = cross(tvec, e1);
        let v = dot(dir, q) * inv;
        if (v < 0.0 || u + v > 1.0) {
            continue;
        }
        let t = dot(e2, q) * inv;
        if (t > 1.0e-4 && t < best_t) {
            best_t = t;
            let n0 = vec3<f32>(tris[b + 9u], tris[b + 10u], tris[b + 11u]);
            let n1 = vec3<f32>(tris[b + 12u], tris[b + 13u], tris[b + 14u]);
            let n2 = vec3<f32>(tris[b + 15u], tris[b + 16u], tris[b + 17u]);
            let n = n0 * (1.0 - u - v) + n1 * u + n2 * v;
            colour = vec3<f32>(tris[b + 18u], tris[b + 19u], tris[b + 20u]);
            let len2 = dot(n, n);
            if (len2 > 1.0e-10) {
                normal = n * inverseSqrt(len2);
            } else {
                normal = vec3<f32>(0.0, 1.0, 0.0);
            }
            found = 1.0;
        }
    }
    return MeshHit(colour, normal, found);
}

fn unpack(word: u32) -> vec4<f32> {
    return vec4<f32>(
        f32(word & 0xffu),
        f32((word >> 8u) & 0xffu),
        f32((word >> 16u) & 0xffu),
        f32((word >> 24u) & 0xffu),
    ) / 255.0;
}

fn decode_texel(word: u32, as_albedo: bool) -> vec4<f32> {
    let t = unpack(word);
    if (as_albedo) {
        return vec4<f32>(srgb_to_linear(t.x) * 2.0, srgb_to_linear(t.y) * 2.0, srgb_to_linear(t.z) * 2.0, t.w);
    }
    return t * 2.0 - vec4<f32>(1.0);
}

fn load_word(img: u32, index: u32) -> u32 {
    if (img == 0u) {
        if (index >= arrayLength(&albedo)) {
            return 0u;
        }
        return albedo[index];
    }
    if (index >= arrayLength(&normals)) {
        return 0u;
    }
    return normals[index];
}

fn sample_bilinear(img: u32, side: u32, st: vec2<f32>, as_albedo: bool) -> vec4<f32> {
    if (side == 0u) {
        return vec4<f32>(0.0);
    }
    let xf = clamp(st.x * f32(side) - 0.5, 0.0, f32(side) - 1.0);
    let yf = clamp(st.y * f32(side) - 0.5, 0.0, f32(side) - 1.0);
    let x0 = u32(floor(xf));
    let y0 = u32(floor(yf));
    let x1 = min(x0 + 1u, side - 1u);
    let y1 = min(y0 + 1u, side - 1u);
    let fx = xf - f32(x0);
    let fy = yf - f32(y0);
    let a = decode_texel(load_word(img, y0 * side + x0), as_albedo);
    let b = decode_texel(load_word(img, y0 * side + x1), as_albedo);
    let c = decode_texel(load_word(img, y1 * side + x0), as_albedo);
    let d = decode_texel(load_word(img, y1 * side + x1), as_albedo);
    let top = a + (b - a) * fx;
    let bottom = c + (d - c) * fx;
    return top + (bottom - top) * fy;
}

struct CellTap {
    albedo: vec3<f32>,
    alpha: f32,
    normal: vec3<f32>,
}

fn tap_cell(eye: vec3<f32>, dir: vec3<f32>, cell: vec2<f32>) -> CellTap {
    let grid = max(params.frame.z, 1.0);
    let e = (cell + vec2<f32>(0.5)) / grid * 2.0 - vec2<f32>(1.0);
    let df = oct_decode(e);
    let rf = basis_right(df);
    let uf = cross(df, rf);
    let centre = vec3<f32>(0.0, params.shape.y, 0.0);
    let denom = dot(dir, df);
    var t = 0.0;
    if (abs(denom) > 1.0e-6) {
        t = dot(centre - eye, df) / denom;
    }
    let local = eye + dir * t - centre;
    let r0 = max(params.shape.x, 1.0e-4);
    let uv = vec2<f32>(dot(local, rf), -dot(local, uf)) / r0 * 0.5 + vec2<f32>(0.5);
    let inside = all(uv >= vec2<f32>(0.0)) && all(uv <= vec2<f32>(1.0));
    let texels = max(params.frame.w, 1.0);
    let half = 0.5 / texels;
    let clamped = clamp(uv, vec2<f32>(half), vec2<f32>(1.0 - half));
    let st = (cell + clamped) / grid;
    let side = u32(max(params.shape.w, 1.0));
    let a = sample_bilinear(0u, side, st, true);
    let nd = sample_bilinear(1u, side, st, false);
    var alpha = 0.0;
    if (inside) {
        alpha = a.w;
    }
    return CellTap(a.xyz, alpha, nd.xyz);
}

struct ImpTap {
    albedo: vec3<f32>,
    alpha: f32,
    normal: vec3<f32>,
    ok: f32,
}

fn impostor_tap(eye: vec3<f32>, dir: vec3<f32>) -> ImpTap {
    let centre = vec3<f32>(0.0, params.shape.y, 0.0);
    var view = eye - centre;
    view.y = max(view.y, 0.0);
    if (dot(view, view) < 1.0e-10) {
        view = vec3<f32>(0.0, 1.0, 0.0);
    }
    view = normalize(view);
    let grid = max(params.frame.z, 1.0);
    var g = clamp((oct_encode(view) * 0.5 + vec2<f32>(0.5)) * grid - vec2<f32>(0.5), vec2<f32>(0.0), vec2<f32>(grid - 1.0));
    if (params.shape.z > 0.5) {
        g.x = clamp(g.x + 1.0, 0.0, grid - 1.0);
    }
    let i0 = floor(g);
    let f = g - i0;
    let i1 = min(i0 + vec2<f32>(1.0), vec2<f32>(grid - 1.0));
    var cb = vec2<f32>(i1.x, i0.y);
    var w = vec3<f32>(1.0 - f.x, f.x - f.y, f.y);
    if (f.y > f.x) {
        cb = vec2<f32>(i0.x, i1.y);
        w = vec3<f32>(1.0 - f.y, f.y - f.x, f.x);
    }
    let ta = tap_cell(eye, dir, i0);
    let tb = tap_cell(eye, dir, cb);
    let tc = tap_cell(eye, dir, i1);
    let wa = w.x * ta.alpha;
    let wb = w.y * tb.alpha;
    let wc = w.z * tc.alpha;
    let alpha = wa + wb + wc;
    if (alpha < 1.0e-4) {
        return ImpTap(vec3<f32>(0.0), 0.0, vec3<f32>(0.0, 1.0, 0.0), 0.0);
    }
    let inv = 1.0 / alpha;
    let albedo_lin = (ta.albedo * wa + tb.albedo * wb + tc.albedo * wc) * inv;
    // The CPU normalizes the weighted sum, not the average. Weights already include alpha.
    var n = ta.normal * wa + tb.normal * wb + tc.normal * wc;
    let len2 = dot(n, n);
    if (len2 > 1.0e-10) {
        n = n * inverseSqrt(len2);
    } else {
        n = vec3<f32>(0.0, 1.0, 0.0);
    }
    return ImpTap(albedo_lin, min(alpha, 1.0), n, 1.0);
}

fn pixel_ray(id: vec2<u32>) -> vec3<f32> {
    let side = max(params.frame.y, 1.0);
    let ndc_x = ((f32(id.x) + 0.5) / side) * 2.0 - 1.0;
    let ndc_y = 1.0 - ((f32(id.y) + 0.5) / side) * 2.0;
    let centre = vec3<f32>(0.0, params.shape.y, 0.0);
    let point = centre + params.right.xyz * (ndc_x * params.frame.x) + params.up.xyz * (ndc_y * params.frame.x);
    let delta = point - params.eye.xyz;
    let len2 = dot(delta, delta);
    if (len2 < 1.0e-12) {
        return -params.forward.xyz;
    }
    return delta * inverseSqrt(len2);
}

@compute @workgroup_size(8, 8)
fn shade(@builtin(global_invocation_id) id: vec3<u32>) {
    let side = u32(params.frame.y);
    if (id.x >= side || id.y >= side) {
        return;
    }
    let dir = pixel_ray(id.xy);
    let eye = params.eye.xyz;
    let mesh = closest(eye, dir);
    let imp = impostor_tap(eye, dir);
    let bg_lin = vec3<f32>(srgb_to_linear(params.bg.x), srgb_to_linear(params.bg.y), srgb_to_linear(params.bg.z));
    var mesh_rgb = vec3<f32>(params.bg.xyz);
    if (mesh.hit > 0.5) {
        mesh_rgb = encode(shade_of(mesh.colour, mesh.normal));
    }
    var imp_rgb = vec3<f32>(params.bg.xyz);
    if (imp.ok > 0.5) {
        let lin = shade_of(imp.albedo, imp.normal);
        let a = clamp(imp.alpha, 0.0, 1.0);
        imp_rgb = encode(lin * a + bg_lin * (1.0 - a));
    }
    let pixel = id.y * side + id.x;
    mesh_px[pixel] = vec4<f32>(mesh_rgb, 1.0);
    imp_px[pixel] = vec4<f32>(imp_rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct GpuParams {
    eye: [f32; 4],
    forward: [f32; 4],
    right: [f32; 4],
    up: [f32; 4],
    frame: [f32; 4],
    shape: [f32; 4],
    light: [f32; 4],
    bg: [f32; 4],
    counts: [f32; 4],
}

fn broken_must_pass() -> bool {
    std::env::var("REGIA_IMPOSTOR_BROKEN_MUST_PASS").as_deref() == Ok("1")
}

fn adapter() -> Option<RenderDevice> {
    match RenderDevice::shared_headless() {
        Ok(device) => Some(device),
        Err(err) => {
            assert!(
                std::env::var("REGIA_GPU_STRICT").as_deref() != Ok("1"),
                "REGIA_GPU_STRICT=1 and no adapter: {err}"
            );
            eprintln!("SKIP: no adapter ({err})");
            None
        }
    }
}

fn pack_tris(baked: &BakedTree) -> Vec<f32> {
    let mut out = Vec::with_capacity(baked.tris.len() * 24);
    for tri in &baked.tris {
        for p in tri.p {
            out.extend(p);
        }
        for n in tri.n {
            out.extend(n);
        }
        // A stand-in part has one color, so its corners agree.
        out.extend(tri.colour[0]);
        out.extend([0.0, 0.0, 0.0]);
    }
    if out.is_empty() {
        out.push(0.0);
    }
    out
}

struct GpuCard {
    pipeline: wgpu::ComputePipeline,
    bind: wgpu::BindGroup,
    params: wgpu::Buffer,
    mesh: wgpu::Buffer,
    impostor: wgpu::Buffer,
    read_mesh: wgpu::Buffer,
    read_imp: wgpu::Buffer,
    side: u32,
    tris: u32,
}

fn upload(rd: &RenderDevice, baked: &BakedTree, side: u32) -> GpuCard {
    let (d, _q) = (&rd.device, &rd.queue);
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("impostor switch check"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let storage = |binding, read_only| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let uniform = wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("impostor switch check"),
        entries: &[
            uniform,
            storage(1, true),
            storage(2, true),
            storage(3, true),
            storage(4, false),
            storage(5, false),
        ],
    });
    let pipeline_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("impostor switch check"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("impostor switch check"),
        layout: Some(&pipeline_layout),
        module: &module,
        entry_point: Some("shade"),
        compilation_options: Default::default(),
        cache: None,
    });
    let tris = pack_tris(baked);
    let tri_count = baked.tris.len() as u32;
    let albedo = baked
        .card
        .albedo
        .first()
        .map(Vec::as_slice)
        .unwrap_or(&[0, 0, 0, 0]);
    let normal = baked
        .card
        .normal_depth
        .first()
        .map(Vec::as_slice)
        .unwrap_or(&[0, 0, 0, 0]);
    let words = |bytes: &[u8]| -> Vec<u32> {
        let mut padded = bytes.to_vec();
        while !padded.len().is_multiple_of(4) {
            padded.push(0);
        }
        bytemuck::cast_slice(&padded).to_vec()
    };
    let params = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("impostor switch params"),
        size: std::mem::size_of::<GpuParams>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let tri_buf = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("impostor switch tris"),
        contents: bytemuck::cast_slice(&tris),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let albedo_buf = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("impostor switch albedo"),
        contents: bytemuck::cast_slice(&words(albedo)),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let normal_buf = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("impostor switch normals"),
        contents: bytemuck::cast_slice(&words(normal)),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let pixels = (side as u64) * (side as u64) * 16;
    let image = |label| {
        d.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: pixels,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        })
    };
    let mesh = image("impostor switch mesh");
    let impostor = image("impostor switch impostor");
    let readback = |label| {
        d.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: pixels,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    };
    let read_mesh = readback("impostor switch mesh read");
    let read_imp = readback("impostor switch impostor read");
    let bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("impostor switch check"),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: params.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: tri_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: albedo_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: normal_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: mesh.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 5,
                resource: impostor.as_entire_binding(),
            },
        ],
    });
    GpuCard {
        pipeline,
        bind,
        params,
        mesh,
        impostor,
        read_mesh,
        read_imp,
        side,
        tris: tri_count,
    }
}

fn draw(
    rd: &RenderDevice,
    card: &GpuCard,
    baked: &BakedTree,
    direction: [f32; 3],
    distance: f32,
    shift: CaptureShift,
) -> PairImages {
    let frame = view_frame(baked, direction, distance, card.side);
    let light = {
        let l = glam::Vec3::from_array(KEY_LIGHT).normalize();
        [l.x, l.y, l.z, 0.0]
    };
    let params = GpuParams {
        eye: [frame.eye[0], frame.eye[1], frame.eye[2], 1.0],
        forward: [frame.forward[0], frame.forward[1], frame.forward[2], 0.0],
        right: [frame.right[0], frame.right[1], frame.right[2], 0.0],
        up: [frame.up[0], frame.up[1], frame.up[2], 0.0],
        frame: [frame.half, card.side as f32, baked.grid as f32, baked.cell as f32],
        shape: [
            baked.radius,
            baked.centre_y,
            if shift == CaptureShift::OneCellX { 1.0 } else { 0.0 },
            (baked.grid * baked.cell) as f32,
        ],
        light,
        bg: [BACKGROUND_SRGB[0], BACKGROUND_SRGB[1], BACKGROUND_SRGB[2], 1.0],
        counts: [card.tris as f32, 0.0, 0.0, 0.0],
    };
    rd.queue
        .write_buffer(&card.params, 0, bytemuck::bytes_of(&params));
    let mut encoder = rd
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
        pass.set_pipeline(&card.pipeline);
        pass.set_bind_group(0, &card.bind, &[]);
        let groups = card.side.div_ceil(8);
        pass.dispatch_workgroups(groups, groups, 1);
    }
    let bytes = (card.side as u64) * (card.side as u64) * 16;
    encoder.copy_buffer_to_buffer(&card.mesh, 0, &card.read_mesh, 0, bytes);
    encoder.copy_buffer_to_buffer(&card.impostor, 0, &card.read_imp, 0, bytes);
    rd.queue.submit([encoder.finish()]);
    let read = |buffer: &wgpu::Buffer| -> Vec<[f32; 3]> {
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        rd.device.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
        rx.recv().expect("map callback").expect("map");
        let data = slice.get_mapped_range().expect("mapped range");
        let pixels: Vec<[f32; 4]> = bytemuck::cast_slice(&data).to_vec();
        drop(data);
        buffer.unmap();
        pixels.into_iter().map(|p| [p[0], p[1], p[2]]).collect()
    };
    // Map one buffer at a time: a second map on the same device queue is sequenced by the poll.
    let mesh = read(&card.read_mesh);
    let impostor = read(&card.read_imp);
    PairImages {
        mesh,
        impostor,
        ppd: frame.ppd,
    }
}

#[test]
fn the_switch_shader_parses() {
    naga::front::wgsl::parse_str(SHADER).expect("the handoff shader parses");
}

#[test]
fn gpu_pairs_stay_under_the_flip_bound() {
    let Some(rd) = adapter() else {
        return;
    };
    let request = CheckRequest::default();
    for tree in SampleTree::all() {
        let baked = bake_sample(tree, request.grid, request.cell);
        let card = upload(&rd, &baked, request.image_side);
        let mut worst = 0.0f32;
        for distance in [baked.fade_start_m, baked.fade_end_m] {
            for view in switch_views(baked.grid) {
                let pair = draw(&rd, &card, &baked, view.direction, distance, CaptureShift::None);
                let score = pair_flip(&pair, request.image_side);
                worst = worst.max(score);
                eprintln!(
                    "IMPOSTORSWITCH gpu tree={} dist={distance} flip={score} between={} low={}",
                    tree.name(),
                    u8::from(view.between),
                    u8::from(view.low_elevation)
                );
            }
        }
        eprintln!("IMPOSTORSWITCH gpu tree={} worst={worst}", tree.name());
        assert!(
            worst <= SWITCH_FLIP_MEAN_BOUND,
            "{} gpu worst {worst} bound {SWITCH_FLIP_MEAN_BOUND}",
            tree.name()
        );
        let mut shifted = 0.0f32;
        for view in switch_views(baked.grid) {
            let pair = draw(
                &rd,
                &card,
                &baked,
                view.direction,
                baked.fade_end_m,
                CaptureShift::OneCellX,
            );
            shifted = shifted.max(pair_flip(&pair, request.image_side));
        }
        eprintln!("IMPOSTORSWITCH gpu tree={} shifted_end={shifted}", tree.name());
        let shift_line = worst + SHIFT_FLIP_MARGIN;
        if broken_must_pass() {
            assert!(
                shifted <= shift_line,
                "{} shifted {shifted} should have stayed within {SHIFT_FLIP_MARGIN} of {worst}",
                tree.name()
            );
        } else {
            assert!(
                shifted > shift_line,
                "{} shifted {shifted} did not clear {shift_line} (honest {worst})",
                tree.name()
            );
        }
    }
}
