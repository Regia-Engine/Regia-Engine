// SPDX-License-Identifier: MPL-2.0
//! GPU verification, feature-mask tests, and RTX 5080 cost comparison for global-buffer
//! ray-traced hit attributes (ADR-16043 item 1, ADR-16679).
//!
//! - `rt_features_enable_without_vertex_return_feature_mask`: CPU check that a simulated adapter
//!   without `EXPERIMENTAL_RAY_HIT_VERTEX_RETURN` enables both ReSTIR GI and RT reflections.
//! - `rt_features_run_on_device_without_vertex_return`: GPU check on a real ray-query device with
//!   `EXPERIMENTAL_RAY_HIT_VERTEX_RETURN` withheld, rendering a lab scene with both ReSTIR GI and
//!   RT reflections active.
//! - `gpu_vertex_return_vs_global_buffer_normals_and_uvs_match`: GPU comparison on a multi-mesh
//!   lab scene (instanced boxes, non-uniform scale, smooth normals/UVs, and `Position3` geometry)
//!   requiring `vertex_return` and `RT_HIT_ATTRIBUTES_WGSL` global-buffer fetch to match within
//!   `HIT_MATCH_TOLERANCE`.
//! - `gpu_rt_hit_cost_comparison_interleaved` (`#[ignore]`): 3 interleaved GPU-timestamp reps on
//!   the RTX 5080 comparing `vertex_return` vs global-buffer fetch for both ReSTIR GI and RT
//!   reflections.

use regia_core::glam::{Mat4, Quat, Vec3};
use regia_render::hwrt::{
    CpuHitQuery, CpuHitTables, GpuAccel, GpuRtHitBuffers, GpuRtMeshSource, HwrtRequest,
    RT_HIT_ATTRIBUTES_WGSL, RayTracingProbe, RtHitBufferLimits, RtHitInstanceDesc, RtHitMeshDesc,
    RtVertexFormat, build_hit_attribute_plan, fetch_hit_attributes_cpu, tlas_transform,
};
use regia_render::restir_gi::{RestirGiSupport, restir_gi_fallback};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    PostSettings, RenderDevice, RtReflectionsSettings, TrackedDevice, box_mesh, translate_mesh,
};

/// Stated tolerance for hit normal and UV comparison between `vertex_return`, global-buffer fetch
/// and the CPU reference evaluator.
const HIT_MATCH_TOLERANCE: f32 = 1e-3;

const COMPARE_W: u32 = 128;
const COMPARE_H: u32 = 96;

/// CPU feature-mask check: both ReSTIR GI and RT reflections enable on an adapter/device feature
/// mask that exposes `EXPERIMENTAL_RAY_QUERY` (+ `SHADER_F16`) without
/// `EXPERIMENTAL_RAY_HIT_VERTEX_RETURN`.
#[test]
fn rt_features_enable_without_vertex_return_feature_mask() {
    let limits = wgpu::Limits {
        max_blas_primitive_count: 1 << 24,
        max_blas_geometry_count: 1 << 20,
        max_tlas_instance_count: 1 << 20,
        max_acceleration_structures_per_shader_stage: 16,
        ..wgpu::Limits::default()
    };
    let features = wgpu::Features::EXPERIMENTAL_RAY_QUERY | wgpu::Features::SHADER_F16;
    let probe = RayTracingProbe::from_parts(wgpu::Backend::Vulkan, features, &limits);
    assert!(probe.ray_query, "ray_query must be detected");
    assert!(
        !probe.vertex_return,
        "vertex_return must be absent in simulated mask"
    );
    let requested = probe.decide(HwrtRequest::On, false).features;
    assert!(requested.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY));
    assert!(!requested.contains(wgpu::Features::EXPERIMENTAL_RAY_HIT_VERTEX_RETURN));

    // ReSTIR GI support gate enables without vertex_return.
    let gi_support = RestirGiSupport {
        requested: true,
        ray_query: probe.ray_query,
        vertex_return: probe.vertex_return,
        main_view: true,
        single_sample: true,
        linear_hdr: true,
        probes_active: true,
        tlas: true,
    };
    assert_eq!(
        restir_gi_fallback(gi_support),
        None,
        "ReSTIR GI must enable without vertex_return"
    );

    // RT reflections shader validates with RAY_QUERY alone (no RAY_HIT_VERTEX_POSITION).
    let refl_mod =
        naga::front::wgsl::parse_str(regia_render::RT_REFLECTIONS_WGSL).expect("rt_reflections WGSL parses");
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::RAY_QUERY,
    )
    .validate(&refl_mod)
    .expect("rt_reflections validates without vertex_return");

    // ReSTIR GI shader validates with RAY_QUERY + SHADER_FLOAT16 alone (no RAY_HIT_VERTEX_POSITION).
    let gi_mod =
        naga::front::wgsl::parse_str(regia_render::restir_gi::RESTIR_GI_WGSL).expect("restir_gi WGSL parses");
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::RAY_QUERY | naga::valid::Capabilities::SHADER_FLOAT16,
    )
    .validate(&gi_mod)
    .expect("restir_gi validates without vertex_return");
}

fn lab_room_scene(width: u32, height: u32) -> LabScene {
    let (fv, fi) = box_mesh([6.0, 0.1, 6.0]);
    let (wv, wi) = box_mesh([0.1, 3.0, 6.0]);
    let (bv, bi) = box_mesh([0.8, 0.8, 0.8]);
    LabScene {
        width,
        height,
        eye: [0.0, 2.2, 6.5],
        target: [0.0, 1.2, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 2_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.4, -1.0, -0.3], [1.0; 3], 25_000.0),
        local_lights: Vec::new(),
        materials: vec![
            LabMaterial {
                base_color: [0.65, 0.65, 0.65, 1.0],
                metallic: 0.9,
                roughness: 0.08,
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.85, 0.15, 0.15, 1.0],
                roughness: 0.85,
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.15, 0.75, 0.25, 1.0],
                roughness: 0.85,
                ..LabMaterial::default()
            },
        ],
        meshes: vec![
            LabMesh {
                vertices: translate_mesh(&fv, [0.0, -0.1, 0.0]),
                indices: fi,
                material: 0,
                ..LabMesh::unskinned()
            },
            LabMesh {
                vertices: translate_mesh(&wv, [-5.0, 3.0, 0.0]),
                indices: wi,
                material: 1,
                ..LabMesh::unskinned()
            },
            LabMesh {
                vertices: translate_mesh(&bv, [0.5, 1.0, -0.5]),
                indices: bi,
                material: 2,
                ..LabMesh::unskinned()
            },
        ],
    }
}

/// GPU check: withholds `EXPERIMENTAL_RAY_HIT_VERTEX_RETURN` from a real ray-query device and
/// verifies both ReSTIR GI and ray-traced reflections run active end to end.
#[test]
fn rt_features_run_on_device_without_vertex_return() {
    let Ok(device) = RenderDevice::headless_with_ray_queries_withholding(
        wgpu::Features::EXPERIMENTAL_RAY_HIT_VERTEX_RETURN,
    ) else {
        eprintln!("skipped: no headless device");
        return;
    };
    let features = device.device.features();
    if !features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
        || !features.contains(wgpu::Features::SHADER_F16)
    {
        eprintln!(
            "skipped: {} lacks EXPERIMENTAL_RAY_QUERY or SHADER_F16",
            device.capabilities.adapter_name
        );
        return;
    }
    assert!(
        !features.contains(wgpu::Features::EXPERIMENTAL_RAY_HIT_VERTEX_RETURN),
        "vertex_return must be withheld on this test device"
    );

    let lab = lab_room_scene(160, 120);
    let post = PostSettings::default();
    let mut quality = FrameQuality::LAB;
    quality.gi_probes = true;
    quality.restir_gi = true;

    let mut renderer = FrameRenderer::new();
    renderer
        .set_rt_reflections(RtReflectionsSettings {
            on: true,
            roughness_cutoff: 0.4,
            half_res: true,
            denoise: true,
        })
        .expect("valid RT reflections settings");

    let mut frame = lab.as_frame_scene_with_quality(quality);
    frame.post = Some(&post);
    // Two frames warm the probe field and history.
    for _ in 0..2 {
        let out = renderer.render_offscreen(&device, &frame).expect("frame");
        assert_eq!(out.pixels.len(), (160 * 120 * 4) as usize);
    }

    let gi_report = renderer.restir_gi_report();
    assert!(
        gi_report.active,
        "ReSTIR GI must be active without vertex_return: {gi_report:?}"
    );
    assert_eq!(gi_report.fallback, None, "{gi_report:?}");

    let refl_report = renderer.rt_reflections_report();
    assert!(
        refl_report.active,
        "RT reflections must be active without vertex_return: {refl_report:?}"
    );
    assert_eq!(refl_report.reason, None, "{refl_report:?}");
}

/// Builds a smooth-shaded octahedron with non-trivial per-vertex normals and distinct UVs.
fn smooth_octahedron(radius: f32) -> (Vec<LabVertex>, Vec<u32>) {
    let raw = [
        ([0.0, 1.0, 0.0], [0.5, 1.0]),
        ([1.0, 0.0, 0.0], [1.0, 0.5]),
        ([0.0, 0.0, 1.0], [0.5, 0.5]),
        ([-1.0, 0.0, 0.0], [0.0, 0.5]),
        ([0.0, 0.0, -1.0], [0.75, 0.5]),
        ([0.0, -1.0, 0.0], [0.5, 0.0]),
    ];
    let verts = raw
        .iter()
        .map(|&(p, uv)| {
            let n = Vec3::from_array(p).normalize();
            LabVertex::from_pos_normal_uv((n * radius).to_array(), n.to_array(), uv)
        })
        .collect();
    let indices = vec![
        0, 2, 1, // +x +z top
        0, 3, 2, // -x +z top
        0, 4, 3, // -x -z top
        0, 1, 4, // +x -z top
        5, 1, 2, // +x +z bottom
        5, 2, 3, // -x +z bottom
        5, 3, 4, // -x -z bottom
        5, 4, 1, // +x -z bottom
    ];
    (verts, indices)
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct CompareParams {
    eye: [f32; 4],
    right: [f32; 4],
    up: [f32; 4],
    forward: [f32; 4],
    size: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct ComparePixel {
    // xyz = geometric normal, w = 1 if hit else 0
    geo_normal_hit: [f32; 4],
    // xyz = shading normal, w = f32(material_index)
    shading_normal_mat: [f32; 4],
    // xy = uv, z = f32(custom_data), w = f32(primitive_index)
    uv_meta: [f32; 4],
    // xy = barycentrics, z = hit t, w = valid flag
    bary_t_valid: [f32; 4],
}

const COMPARE_VR_WGSL: &str = r#"
enable wgpu_ray_query;
enable wgpu_ray_query_vertex_return;

struct CompareParams {
    eye: vec4<f32>,
    right: vec4<f32>,
    up: vec4<f32>,
    forward: vec4<f32>,
    size: vec4<u32>,
}

struct ComparePixel {
    geo_normal_hit: vec4<f32>,
    shading_normal_mat: vec4<f32>,
    uv_meta: vec4<f32>,
    bary_t_valid: vec4<f32>,
}

@group(0) @binding(0) var<uniform> cp: CompareParams;
@group(0) @binding(1) var tlas: acceleration_structure<vertex_return>;
@group(0) @binding(2) var<storage, read_write> out_pixels: array<ComparePixel>;

@compute @workgroup_size(8, 8)
fn trace_vr(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= cp.size.x || gid.y >= cp.size.y {
        return;
    }
    let idx = gid.y * cp.size.x + gid.x;
    let u = (f32(gid.x) + 0.5) / f32(cp.size.x) * 2.0 - 1.0;
    let v = 1.0 - (f32(gid.y) + 0.5) / f32(cp.size.y) * 2.0;
    let dir = normalize(cp.forward.xyz + cp.right.xyz * u + cp.up.xyz * v);
    var rq: ray_query<vertex_return>;
    rayQueryInitialize(&rq, tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE, 0xFFu, 0.001, 200.0, cp.eye.xyz, dir));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    if hit.kind == RAY_QUERY_INTERSECTION_NONE {
        out_pixels[idx] = ComparePixel(vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0));
        return;
    }
    let verts = getCommittedHitVertexPositions(&rq);
    let w0 = hit.object_to_world * vec4<f32>(verts[0], 1.0);
    let w1 = hit.object_to_world * vec4<f32>(verts[1], 1.0);
    let w2 = hit.object_to_world * vec4<f32>(verts[2], 1.0);
    var geo_n = cross(w1 - w0, w2 - w0);
    let len = length(geo_n);
    geo_n = select(-dir, geo_n / len, len > 1e-12);
    if dot(geo_n, dir) > 0.0 {
        geo_n = -geo_n;
    }
    out_pixels[idx] = ComparePixel(
        vec4<f32>(geo_n, 1.0),
        vec4<f32>(geo_n, f32(hit.instance_custom_data)),
        vec4<f32>(hit.barycentrics.x, hit.barycentrics.y, f32(hit.instance_custom_data), f32(hit.primitive_index)),
        vec4<f32>(hit.barycentrics.x, hit.barycentrics.y, hit.t, 1.0),
    );
}
"#;

const COMPARE_GB_BODY_WGSL: &str = r#"
struct CompareParams {
    eye: vec4<f32>,
    right: vec4<f32>,
    up: vec4<f32>,
    forward: vec4<f32>,
    size: vec4<u32>,
}

struct ComparePixel {
    geo_normal_hit: vec4<f32>,
    shading_normal_mat: vec4<f32>,
    uv_meta: vec4<f32>,
    bary_t_valid: vec4<f32>,
}

@group(0) @binding(0) var<uniform> cp: CompareParams;
@group(0) @binding(1) var tlas: acceleration_structure;
@group(0) @binding(2) var<storage, read_write> out_pixels: array<ComparePixel>;
@group(0) @binding(3) var<storage, read> rt_hit_records: array<RtHitRecord>;
@group(0) @binding(4) var<storage, read> rt_hit_indices: array<u32>;
@group(0) @binding(5) var<storage, read> rt_hit_vertices: array<f32>;

@compute @workgroup_size(8, 8)
fn trace_gb(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= cp.size.x || gid.y >= cp.size.y {
        return;
    }
    let idx = gid.y * cp.size.x + gid.x;
    let u = (f32(gid.x) + 0.5) / f32(cp.size.x) * 2.0 - 1.0;
    let v = 1.0 - (f32(gid.y) + 0.5) / f32(cp.size.y) * 2.0;
    let dir = normalize(cp.forward.xyz + cp.right.xyz * u + cp.up.xyz * v);
    var rq: ray_query;
    rayQueryInitialize(&rq, tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE, 0xFFu, 0.001, 200.0, cp.eye.xyz, dir));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    if hit.kind == RAY_QUERY_INTERSECTION_NONE {
        out_pixels[idx] = ComparePixel(vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0), vec4<f32>(0.0));
        return;
    }
    let attrs = rt_fetch_hit_attributes(
        hit.instance_custom_data,
        hit.primitive_index,
        hit.barycentrics,
        hit.object_to_world,
        hit.world_to_object,
        dir,
    );
    out_pixels[idx] = ComparePixel(
        vec4<f32>(attrs.geo_normal, 1.0),
        vec4<f32>(attrs.shading_normal, f32(attrs.material_index)),
        vec4<f32>(attrs.uv.x, attrs.uv.y, f32(hit.instance_custom_data), f32(hit.primitive_index)),
        vec4<f32>(hit.barycentrics.x, hit.barycentrics.y, hit.t, f32(attrs.valid)),
    );
}
"#;

fn create_buffer_with_data(
    d: &wgpu::Device,
    label: &str,
    usage: wgpu::BufferUsages,
    bytes: &[u8],
) -> wgpu::Buffer {
    let size = (bytes.len() as u64).max(4).next_multiple_of(4);
    let buf = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: true,
    });
    buf.slice(..bytes.len() as u64)
        .get_mapped_range_mut()
        .expect("mapped")
        .copy_from_slice(bytes);
    buf.unmap();
    buf
}

fn readback_pixels(device: &RenderDevice, buf: &wgpu::Buffer, count: usize) -> Vec<ComparePixel> {
    let bytes = (count * size_of::<ComparePixel>()) as u64;
    let staging = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("compare readback"),
        size: bytes,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("compare readback"),
        });
    enc.copy_buffer_to_buffer(buf, 0, &staging, 0, bytes);
    device.queue.submit([enc.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    TrackedDevice::observe(&device.device)
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    rx.recv().expect("recv").expect("map");
    let view = staging.slice(..).get_mapped_range().expect("range");
    let out: Vec<ComparePixel> = bytemuck::pod_collect_to_vec(&view);
    drop(view);
    staging.unmap();
    out
}

/// Builds a multi-mesh test TLAS with `ALLOW_RAY_HIT_VERTEX_RETURN` plus matching `GpuRtHitBuffers`
/// and CPU copies of the packed buffers for exact pixel-by-pixel verification.
struct ComparisonScene {
    tlas: wgpu::Tlas,
    hit_buffers: GpuRtHitBuffers,
    cpu_records: Vec<regia_render::hwrt::RtHitRecord>,
    cpu_indices: Vec<u32>,
    cpu_vertices: Vec<f32>,
    instance_transforms: Vec<[[f32; 4]; 4]>,
    params: CompareParams,
}

fn build_comparison_scene(device: &RenderDevice, width: u32, height: u32) -> ComparisonScene {
    let d = &device.device;
    let td = TrackedDevice::observe(&device.device);

    // Mesh 1: LabVertex box (shared by two instances with different transforms/materials).
    let (box_v, box_i) = box_mesh([0.9, 0.9, 0.9]);
    // Mesh 2: smooth-shaded LabVertex octahedron (interpolated vertex normals & distinct UVs).
    let (oct_v, oct_i) = smooth_octahedron(1.2);
    // Mesh 3: Position3 floor slab (tests heterogeneous stride 3 alongside stride 24 LabVertex).
    let (floor_lab, floor_i) = box_mesh([8.0, 0.1, 8.0]);
    let floor_pos3: Vec<[f32; 3]> = floor_lab.iter().map(|v| v.position).collect();

    let usage = wgpu::BufferUsages::BLAS_INPUT | wgpu::BufferUsages::COPY_SRC;
    let box_vb = create_buffer_with_data(d, "cmp box vb", usage, bytemuck::cast_slice(&box_v));
    let box_ib = create_buffer_with_data(d, "cmp box ib", usage, bytemuck::cast_slice(&box_i));
    let oct_vb = create_buffer_with_data(d, "cmp oct vb", usage, bytemuck::cast_slice(&oct_v));
    let oct_ib = create_buffer_with_data(d, "cmp oct ib", usage, bytemuck::cast_slice(&oct_i));
    let flr_vb = create_buffer_with_data(d, "cmp flr vb", usage, bytemuck::cast_slice(&floor_pos3));
    let flr_ib = create_buffer_with_data(d, "cmp flr ib", usage, bytemuck::cast_slice(&floor_i));

    let mesh_descs = [
        RtHitMeshDesc {
            key: 1,
            vertex_dedup_key: Some(1),
            vertex_count: box_v.len() as u32,
            index_count: box_i.len() as u32,
            vertex_stride_bytes: RtVertexFormat::LabVertex.default_stride_bytes(),
            format: RtVertexFormat::LabVertex,
        },
        RtHitMeshDesc {
            key: 2,
            vertex_dedup_key: Some(2),
            vertex_count: oct_v.len() as u32,
            index_count: oct_i.len() as u32,
            vertex_stride_bytes: RtVertexFormat::LabVertex.default_stride_bytes(),
            format: RtVertexFormat::LabVertex,
        },
        RtHitMeshDesc {
            key: 3,
            vertex_dedup_key: None,
            vertex_count: floor_pos3.len() as u32,
            index_count: floor_i.len() as u32,
            vertex_stride_bytes: RtVertexFormat::Position3.default_stride_bytes(),
            format: RtVertexFormat::Position3,
        },
    ];

    let xform_box_a = Mat4::from_scale_rotation_translation(
        Vec3::new(1.4, 0.7, 1.0),
        Quat::from_euler(regia_core::glam::EulerRot::YXZ, 0.55, 0.25, 0.15),
        Vec3::new(-2.0, 1.2, 0.0),
    )
    .to_cols_array_2d();
    let xform_box_b = Mat4::from_scale_rotation_translation(
        Vec3::new(0.8, 1.3, 0.9),
        Quat::from_euler(regia_core::glam::EulerRot::YXZ, -0.7, 0.1, -0.2),
        Vec3::new(2.2, 1.3, -0.4),
    )
    .to_cols_array_2d();
    let xform_oct = Mat4::from_scale_rotation_translation(
        Vec3::new(1.0, 1.2, 0.8),
        Quat::from_rotation_y(0.4),
        Vec3::new(0.0, 1.4, 0.5),
    )
    .to_cols_array_2d();
    let xform_floor = Mat4::from_translation(Vec3::new(0.0, -0.1, 0.0)).to_cols_array_2d();

    let instance_transforms = vec![xform_box_a, xform_box_b, xform_oct, xform_floor];
    let hit_instances = [
        RtHitInstanceDesc {
            mesh_key: 1,
            material_index: 1,
            traceable: true,
        },
        RtHitInstanceDesc {
            mesh_key: 1,
            material_index: 2,
            traceable: true,
        },
        RtHitInstanceDesc {
            mesh_key: 2,
            material_index: 3,
            traceable: true,
        },
        RtHitInstanceDesc {
            mesh_key: 3,
            material_index: 0,
            traceable: true,
        },
    ];

    let limits = RtHitBufferLimits::from_wgpu(&d.limits());
    let plan = build_hit_attribute_plan(&mesh_descs, &hit_instances, &limits).expect("plan");

    let sources = [
        GpuRtMeshSource {
            key: 1,
            vertex_buffer: &box_vb,
            first_vertex: 0,
            index_buffer: Some(&box_ib),
            first_index: 0,
        },
        GpuRtMeshSource {
            key: 2,
            vertex_buffer: &oct_vb,
            first_vertex: 0,
            index_buffer: Some(&oct_ib),
            first_index: 0,
        },
        GpuRtMeshSource {
            key: 3,
            vertex_buffer: &flr_vb,
            first_vertex: 0,
            index_buffer: Some(&flr_ib),
            first_index: 0,
        },
    ];

    // Mirror the exact packed CPU buffers for reference validation.
    let mut cpu_vertices = vec![0.0_f32; (plan.total_vertex_bytes / 4) as usize];
    for copy in &plan.vertex_copies {
        let src: &[f32] = match copy.mesh_key {
            1 => bytemuck::cast_slice(&box_v),
            2 => bytemuck::cast_slice(&oct_v),
            3 => bytemuck::cast_slice(&floor_pos3),
            _ => unreachable!(),
        };
        let dst = copy.dst_word_offset as usize;
        cpu_vertices[dst..dst + src.len()].copy_from_slice(src);
    }
    let mut cpu_indices = vec![0u32; (plan.total_index_bytes / 4) as usize];
    for copy in &plan.index_copies {
        let src: &[u32] = match copy.mesh_key {
            1 => &box_i,
            2 => &oct_i,
            3 => &floor_i,
            _ => unreachable!(),
        };
        let dst = copy.dst_index_offset as usize;
        cpu_indices[dst..dst + src.len()].copy_from_slice(src);
    }

    let flags = GpuAccel::acceleration_structure_flags_with_vertex_return(d);
    let make_blas = |label, vc: u32, ic: u32| {
        let size = wgpu::BlasTriangleGeometrySizeDescriptor {
            vertex_format: wgpu::VertexFormat::Float32x3,
            vertex_count: vc,
            index_format: Some(wgpu::IndexFormat::Uint32),
            index_count: Some(ic),
            flags: wgpu::AccelerationStructureGeometryFlags::OPAQUE,
        };
        let blas = d.create_blas(
            &wgpu::CreateBlasDescriptor {
                label: Some(label),
                flags,
                update_mode: wgpu::AccelerationStructureUpdateMode::Build,
            },
            wgpu::BlasGeometrySizeDescriptors::Triangles {
                descriptors: vec![size.clone()],
            },
        );
        (blas, size)
    };
    let (blas_box, size_box) = make_blas("cmp blas box", box_v.len() as u32, box_i.len() as u32);
    let (blas_oct, size_oct) = make_blas("cmp blas oct", oct_v.len() as u32, oct_i.len() as u32);
    let (blas_flr, size_flr) = make_blas("cmp blas flr", floor_pos3.len() as u32, floor_i.len() as u32);

    let mut tlas = d.create_tlas(&wgpu::CreateTlasDescriptor {
        label: Some("cmp tlas"),
        max_instances: 8,
        flags,
        update_mode: wgpu::AccelerationStructureUpdateMode::Build,
    });
    tlas[0] = Some(wgpu::TlasInstance::new(
        &blas_box,
        tlas_transform(&xform_box_a),
        plan.instance_custom_data[0].expect("custom_data 0"),
        0xFF,
    ));
    tlas[1] = Some(wgpu::TlasInstance::new(
        &blas_box,
        tlas_transform(&xform_box_b),
        plan.instance_custom_data[1].expect("custom_data 1"),
        0xFF,
    ));
    tlas[2] = Some(wgpu::TlasInstance::new(
        &blas_oct,
        tlas_transform(&xform_oct),
        plan.instance_custom_data[2].expect("custom_data 2"),
        0xFF,
    ));
    tlas[3] = Some(wgpu::TlasInstance::new(
        &blas_flr,
        tlas_transform(&xform_floor),
        plan.instance_custom_data[3].expect("custom_data 3"),
        0xFF,
    ));

    let mut hit_buffers = GpuRtHitBuffers::new(&td);
    let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("cmp scene build"),
    });
    hit_buffers.apply_plan(&td, &device.queue, &mut enc, &plan, &sources, &limits);
    let entries = [
        wgpu::BlasBuildEntry {
            blas: &blas_box,
            geometry: wgpu::BlasGeometries::TriangleGeometries(vec![wgpu::BlasTriangleGeometry {
                size: &size_box,
                vertex_buffer: &box_vb,
                first_vertex: 0,
                vertex_stride: size_of::<LabVertex>() as u64,
                index_buffer: Some(&box_ib),
                first_index: Some(0),
                transform_buffer: None,
                transform_buffer_offset: None,
            }]),
        },
        wgpu::BlasBuildEntry {
            blas: &blas_oct,
            geometry: wgpu::BlasGeometries::TriangleGeometries(vec![wgpu::BlasTriangleGeometry {
                size: &size_oct,
                vertex_buffer: &oct_vb,
                first_vertex: 0,
                vertex_stride: size_of::<LabVertex>() as u64,
                index_buffer: Some(&oct_ib),
                first_index: Some(0),
                transform_buffer: None,
                transform_buffer_offset: None,
            }]),
        },
        wgpu::BlasBuildEntry {
            blas: &blas_flr,
            geometry: wgpu::BlasGeometries::TriangleGeometries(vec![wgpu::BlasTriangleGeometry {
                size: &size_flr,
                vertex_buffer: &flr_vb,
                first_vertex: 0,
                vertex_stride: size_of::<[f32; 3]>() as u64,
                index_buffer: Some(&flr_ib),
                first_index: Some(0),
                transform_buffer: None,
                transform_buffer_offset: None,
            }]),
        },
    ];
    enc.build_acceleration_structures(entries.iter(), std::iter::once(&tlas));
    device.queue.submit([enc.finish()]);
    td.poll(wgpu::PollType::wait_indefinitely()).expect("build poll");

    let eye = Vec3::new(0.0, 2.4, 7.2);
    let target = Vec3::new(0.0, 1.0, 0.0);
    let forward = (target - eye).normalize();
    let right_unit = forward.cross(Vec3::Y).normalize();
    let up_unit = right_unit.cross(forward).normalize();
    let aspect = width as f32 / height as f32;
    let half_h = (0.85_f32 * 0.5).tan();
    let half_w = half_h * aspect;
    let params = CompareParams {
        eye: [eye.x, eye.y, eye.z, 0.0],
        right: [
            right_unit.x * half_w,
            right_unit.y * half_w,
            right_unit.z * half_w,
            0.0,
        ],
        up: [up_unit.x * half_h, up_unit.y * half_h, up_unit.z * half_h, 0.0],
        forward: [forward.x, forward.y, forward.z, 0.0],
        size: [width, height, 0, 0],
    };

    ComparisonScene {
        tlas,
        hit_buffers,
        cpu_records: plan.records,
        cpu_indices,
        cpu_vertices,
        instance_transforms,
        params,
    }
}

/// GPU comparison rendering a multi-mesh lab scene both ways (`vertex_return` vs
/// `RT_HIT_ATTRIBUTES_WGSL` global-buffer fetch) and asserting hit normals and UVs match within
/// `HIT_MATCH_TOLERANCE`.
#[test]
fn gpu_vertex_return_vs_global_buffer_normals_and_uvs_match() {
    let Some(device) = regia_test_utils::hwrt::ray_query_device() else {
        return;
    };
    let features = device.device.features();
    if !features.contains(wgpu::Features::EXPERIMENTAL_RAY_HIT_VERTEX_RETURN) {
        eprintln!(
            "skipped vertex_return comparison: {} lacks EXPERIMENTAL_RAY_HIT_VERTEX_RETURN",
            device.capabilities.adapter_name
        );
        return;
    }

    let scene = build_comparison_scene(&device, COMPARE_W, COMPARE_H);
    let d = &device.device;
    let pixel_count = (COMPARE_W * COMPARE_H) as usize;
    let out_bytes = (pixel_count * size_of::<ComparePixel>()) as u64;

    let params_buf = create_buffer_with_data(
        d,
        "cmp params",
        wgpu::BufferUsages::UNIFORM,
        bytemuck::bytes_of(&scene.params),
    );
    let out_vr = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("cmp out vr"),
        size: out_bytes,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let out_gb = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("cmp out gb"),
        size: out_bytes,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });

    // Pipeline A: vertex_return.
    let vr_mod = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("cmp vr"),
        source: wgpu::ShaderSource::Wgsl(COMPARE_VR_WGSL.into()),
    });
    let vr_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("cmp vr bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::AccelerationStructure { vertex_return: true },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    });
    let vr_pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("cmp vr pl"),
        bind_group_layouts: &[Some(&vr_bgl)],
        immediate_size: 0,
    });
    let vr_pipe = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("cmp vr"),
        layout: Some(&vr_pl),
        module: &vr_mod,
        entry_point: Some("trace_vr"),
        compilation_options: Default::default(),
        cache: None,
    });
    let vr_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("cmp vr bg"),
        layout: &vr_bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: params_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: scene.tlas.as_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: out_vr.as_entire_binding(),
            },
        ],
    });

    // Pipeline B: global-buffer fetch via production RT_HIT_ATTRIBUTES_WGSL.
    let gb_src = format!("enable wgpu_ray_query;\n{RT_HIT_ATTRIBUTES_WGSL}\n{COMPARE_GB_BODY_WGSL}");
    let gb_mod = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("cmp gb"),
        source: wgpu::ShaderSource::Wgsl(gb_src.into()),
    });
    let ro_storage = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let gb_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("cmp gb bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::AccelerationStructure { vertex_return: false },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            ro_storage(3),
            ro_storage(4),
            ro_storage(5),
        ],
    });
    let gb_pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("cmp gb pl"),
        bind_group_layouts: &[Some(&gb_bgl)],
        immediate_size: 0,
    });
    let gb_pipe = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("cmp gb"),
        layout: Some(&gb_pl),
        module: &gb_mod,
        entry_point: Some("trace_gb"),
        compilation_options: Default::default(),
        cache: None,
    });
    let bindings = scene.hit_buffers.bindings();
    let gb_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("cmp gb bg"),
        layout: &gb_bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: params_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: scene.tlas.as_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: out_gb.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: bindings.records.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: bindings.indices.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 5,
                resource: bindings.vertices.as_entire_binding(),
            },
        ],
    });

    let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("cmp dispatch"),
    });
    {
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("cmp vr"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&vr_pipe);
        pass.set_bind_group(0, &vr_bg, &[]);
        pass.dispatch_workgroups(COMPARE_W.div_ceil(8), COMPARE_H.div_ceil(8), 1);
    }
    {
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("cmp gb"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&gb_pipe);
        pass.set_bind_group(0, &gb_bg, &[]);
        pass.dispatch_workgroups(COMPARE_W.div_ceil(8), COMPARE_H.div_ceil(8), 1);
    }
    device.queue.submit([enc.finish()]);

    let vr_pixels = readback_pixels(&device, &out_vr, pixel_count);
    let gb_pixels = readback_pixels(&device, &out_gb, pixel_count);

    let mut hits = 0usize;
    let mut hits_per_instance = [0usize; 4];
    let mut max_geo_err = 0.0_f32;
    let mut max_shading_err = 0.0_f32;
    let mut max_uv_err = 0.0_f32;

    for y in 0..COMPARE_H {
        for x in 0..COMPARE_W {
            let i = (y * COMPARE_W + x) as usize;
            let vr = vr_pixels[i];
            let gb = gb_pixels[i];
            let vr_hit = vr.geo_normal_hit[3] > 0.5;
            let gb_hit = gb.geo_normal_hit[3] > 0.5;
            assert_eq!(vr_hit, gb_hit, "hit/miss mismatch at ({x}, {y})");
            if !vr_hit {
                continue;
            }
            hits += 1;
            assert!(
                gb.bary_t_valid[3] > 0.5,
                "global-buffer fetch invalid at ({x}, {y})"
            );

            // 1. Geometric normal: vertex_return vs global-buffer fetch.
            for c in 0..3 {
                let err = (vr.geo_normal_hit[c] - gb.geo_normal_hit[c]).abs();
                max_geo_err = max_geo_err.max(err);
            }

            // 2. Compare shading normal, UV and material_index against CPU reference on the exact
            //    committed hit (custom_data, primitive_index, barycentrics from the ray query).
            let custom_data = gb.uv_meta[2].round() as u32;
            let prim = gb.uv_meta[3].round() as u32;
            assert_eq!(
                custom_data,
                vr.uv_meta[2].round() as u32,
                "custom_data mismatch at ({x}, {y})"
            );
            assert!(
                (1..=4).contains(&custom_data),
                "unexpected custom_data {custom_data} at ({x}, {y})"
            );
            hits_per_instance[(custom_data - 1) as usize] += 1;

            let u = (x as f32 + 0.5) / COMPARE_W as f32 * 2.0 - 1.0;
            let v = 1.0 - (y as f32 + 0.5) / COMPARE_H as f32 * 2.0;
            let dir = (Vec3::new(
                scene.params.forward[0],
                scene.params.forward[1],
                scene.params.forward[2],
            ) + Vec3::new(
                scene.params.right[0],
                scene.params.right[1],
                scene.params.right[2],
            ) * u
                + Vec3::new(scene.params.up[0], scene.params.up[1], scene.params.up[2]) * v)
                .normalize();
            let cpu = fetch_hit_attributes_cpu(
                &CpuHitTables {
                    records: &scene.cpu_records,
                    indices: &scene.cpu_indices,
                    vertices: &scene.cpu_vertices,
                },
                &CpuHitQuery {
                    custom_data,
                    primitive_index: prim,
                    barycentrics: [gb.bary_t_valid[0], gb.bary_t_valid[1]],
                    object_to_world: scene.instance_transforms[(custom_data - 1) as usize],
                    ray_dir: dir.to_array(),
                },
            );
            assert!(cpu.valid, "CPU reference invalid at ({x}, {y})");
            assert_eq!(
                gb.shading_normal_mat[3].round() as u32,
                cpu.material_index,
                "material_index mismatch at ({x}, {y})"
            );
            for c in 0..3 {
                let err = (gb.shading_normal_mat[c] - cpu.shading_normal[c]).abs();
                max_shading_err = max_shading_err.max(err);
            }
            for c in 0..2 {
                let err = (gb.uv_meta[c] - cpu.uv[c]).abs();
                max_uv_err = max_uv_err.max(err);
            }
        }
    }

    eprintln!(
        "rt_hit_attributes compare ({}): hits={hits}/{pixel_count}, per_instance={hits_per_instance:?}, \
         max_geo_err={max_geo_err:.6e}, max_shading_err={max_shading_err:.6e}, max_uv_err={max_uv_err:.6e}, \
         tol={HIT_MATCH_TOLERANCE:.1e}",
        device.capabilities.adapter_name
    );

    assert!(hits > 1000, "too few hits ({hits}) to validate scene");
    for (idx, count) in hits_per_instance.iter().enumerate() {
        assert!(*count > 0, "instance {idx} received zero hits");
    }
    assert!(
        max_geo_err <= HIT_MATCH_TOLERANCE,
        "geometric normal mismatch: {max_geo_err} > {HIT_MATCH_TOLERANCE}"
    );
    assert!(
        max_shading_err <= HIT_MATCH_TOLERANCE,
        "shading normal mismatch: {max_shading_err} > {HIT_MATCH_TOLERANCE}"
    );
    assert!(
        max_uv_err <= HIT_MATCH_TOLERANCE,
        "UV mismatch: {max_uv_err} > {HIT_MATCH_TOLERANCE}"
    );
}

// ---------------------------------------------------------------------------------------------
// Interleaved GPU-timestamp cost measurement (vertex_return vs global-buffer fetch for both
// ReSTIR GI and RT reflections, 3 interleaved reps).
// ---------------------------------------------------------------------------------------------

const BENCH_W: u32 = 1920;
const BENCH_H: u32 = 1080;
const BENCH_REPS: usize = 3;
const BENCH_WARMUP: usize = 4;
const BENCH_FRAMES: usize = 16;

const BENCH_GI_VR_WGSL: &str = r#"
enable wgpu_ray_query;
enable wgpu_ray_query_vertex_return;

struct CompareParams {
    eye: vec4<f32>,
    right: vec4<f32>,
    up: vec4<f32>,
    forward: vec4<f32>,
    size: vec4<u32>,
}

@group(0) @binding(0) var<uniform> cp: CompareParams;
@group(0) @binding(1) var tlas: acceleration_structure<vertex_return>;
@group(0) @binding(2) var<storage, read_write> out_rad: array<vec4<f32>>;

@compute @workgroup_size(8, 8)
fn bench_gi_vr(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= cp.size.x || gid.y >= cp.size.y {
        return;
    }
    let idx = gid.y * cp.size.x + gid.x;
    let u = (f32(gid.x) + 0.5) / f32(cp.size.x) * 2.0 - 1.0;
    let v = 1.0 - (f32(gid.y) + 0.5) / f32(cp.size.y) * 2.0;
    let dir = normalize(cp.forward.xyz + cp.right.xyz * u + cp.up.xyz * v);
    var rq: ray_query<vertex_return>;
    rayQueryInitialize(&rq, tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE, 0xFFu, 0.001, 200.0, cp.eye.xyz, dir));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    if hit.kind == RAY_QUERY_INTERSECTION_NONE {
        out_rad[idx] = vec4<f32>(0.0);
        return;
    }
    let verts = getCommittedHitVertexPositions(&rq);
    let w0 = hit.object_to_world * vec4<f32>(verts[0], 1.0);
    let w1 = hit.object_to_world * vec4<f32>(verts[1], 1.0);
    let w2 = hit.object_to_world * vec4<f32>(verts[2], 1.0);
    var n = cross(w1 - w0, w2 - w0);
    let len = length(n);
    n = select(-dir, n / len, len > 1e-12);
    if dot(n, dir) > 0.0 {
        n = -n;
    }
    let hit_p = cp.eye.xyz + dir * hit.t;
    let to_sun = normalize(vec3<f32>(-0.4, 1.0, 0.3));
    let nol = max(dot(n, to_sun), 0.0);
    var vis = 1.0;
    if nol > 0.0 {
        var sq: ray_query<vertex_return>;
        rayQueryInitialize(&sq, tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_TERMINATE_ON_FIRST_HIT, 0xFFu, 0.01, 200.0, hit_p + n * 0.01, to_sun));
        while rayQueryProceed(&sq) {}
        if rayQueryGetCommittedIntersection(&sq).kind != RAY_QUERY_INTERSECTION_NONE {
            vis = 0.0;
        }
    }
    out_rad[idx] = vec4<f32>(n * (0.2 + 0.8 * nol * vis), hit.t);
}
"#;

const BENCH_GI_GB_BODY_WGSL: &str = r#"
struct CompareParams {
    eye: vec4<f32>,
    right: vec4<f32>,
    up: vec4<f32>,
    forward: vec4<f32>,
    size: vec4<u32>,
}

@group(0) @binding(0) var<uniform> cp: CompareParams;
@group(0) @binding(1) var tlas: acceleration_structure;
@group(0) @binding(2) var<storage, read_write> out_rad: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> rt_hit_records: array<RtHitRecord>;
@group(0) @binding(4) var<storage, read> rt_hit_indices: array<u32>;
@group(0) @binding(5) var<storage, read> rt_hit_vertices: array<f32>;

@compute @workgroup_size(8, 8)
fn bench_gi_gb(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= cp.size.x || gid.y >= cp.size.y {
        return;
    }
    let idx = gid.y * cp.size.x + gid.x;
    let u = (f32(gid.x) + 0.5) / f32(cp.size.x) * 2.0 - 1.0;
    let v = 1.0 - (f32(gid.y) + 0.5) / f32(cp.size.y) * 2.0;
    let dir = normalize(cp.forward.xyz + cp.right.xyz * u + cp.up.xyz * v);
    var rq: ray_query;
    rayQueryInitialize(&rq, tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE, 0xFFu, 0.001, 200.0, cp.eye.xyz, dir));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    if hit.kind == RAY_QUERY_INTERSECTION_NONE {
        out_rad[idx] = vec4<f32>(0.0);
        return;
    }
    let attrs = rt_fetch_hit_attributes(
        hit.instance_custom_data,
        hit.primitive_index,
        hit.barycentrics,
        hit.object_to_world,
        hit.world_to_object,
        dir,
    );
    let n = attrs.shading_normal;
    let hit_p = cp.eye.xyz + dir * hit.t;
    let to_sun = normalize(vec3<f32>(-0.4, 1.0, 0.3));
    let nol = max(dot(n, to_sun), 0.0);
    var vis = 1.0;
    if nol > 0.0 {
        var sq: ray_query;
        rayQueryInitialize(&sq, tlas, RayDesc(RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_TERMINATE_ON_FIRST_HIT, 0xFFu, 0.01, 200.0, hit_p + attrs.geo_normal * 0.01, to_sun));
        while rayQueryProceed(&sq) {}
        if rayQueryGetCommittedIntersection(&sq).kind != RAY_QUERY_INTERSECTION_NONE {
            vis = 0.0;
        }
    }
    out_rad[idx] = vec4<f32>(n * (0.2 + 0.8 * nol * vis) + vec3<f32>(attrs.uv, 0.0) * 1e-4, hit.t);
}
"#;

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.total_cmp(b));
    let n = xs.len();
    if n == 0 {
        0.0
    } else if n % 2 == 1 {
        xs[n / 2]
    } else {
        0.5 * (xs[n / 2 - 1] + xs[n / 2])
    }
}

fn time_compute_pass_ms(
    device: &RenderDevice,
    pipe: &wgpu::ComputePipeline,
    bg: &wgpu::BindGroup,
    groups: (u32, u32),
) -> f64 {
    let d = &device.device;
    let td = TrackedDevice::observe(&device.device);
    let period_ns = f64::from(device.queue.get_timestamp_period());
    let qs = d.create_query_set(&wgpu::QuerySetDescriptor {
        label: Some("rt bench qs"),
        ty: wgpu::QueryType::Timestamp,
        count: 2,
    });
    let resolve = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rt bench resolve"),
        size: 16,
        usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rt bench readback"),
        size: 16,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut samples = Vec::with_capacity(BENCH_FRAMES);
    for step in 0..(BENCH_WARMUP + BENCH_FRAMES) {
        let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("rt bench"),
        });
        {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("rt bench"),
                timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                    query_set: &qs,
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: Some(1),
                }),
            });
            pass.set_pipeline(pipe);
            pass.set_bind_group(0, bg, &[]);
            pass.dispatch_workgroups(groups.0, groups.1, 1);
        }
        enc.resolve_query_set(&qs, 0..2, &resolve, 0);
        enc.copy_buffer_to_buffer(&resolve, 0, &readback, 0, 16);
        device.queue.submit([enc.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        td.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
        rx.recv().expect("recv").expect("map");
        let view = readback.slice(..).get_mapped_range().expect("range");
        let ticks: Vec<u64> = bytemuck::pod_collect_to_vec(&view);
        drop(view);
        readback.unmap();
        if step >= BENCH_WARMUP {
            let dt_ms = (ticks[1].saturating_sub(ticks[0]) as f64) * period_ns * 1e-6;
            samples.push(dt_ms);
        }
    }
    median(samples)
}

/// Measures ReSTIR GI (full-res 1920x1080) and RT Reflections (half-res 960x540) trace pass costs
/// both ways (`vertex_return` vs `RT_HIT_ATTRIBUTES_WGSL` global-buffer fetch) across 3
/// interleaved reps on a hardware ray-query adapter, plus end-to-end `FrameRenderer` pass deltas.
#[test]
#[ignore = "GPU timing benchmark: run on RTX 5080 via rig-slot.sh --card testhost"]
fn gpu_rt_hit_cost_comparison_interleaved() {
    let Some(device) = regia_test_utils::hwrt::ray_query_device() else {
        panic!("ray-query GPU required for benchmark");
    };
    let features = device.device.features();
    assert!(
        features.contains(wgpu::Features::EXPERIMENTAL_RAY_HIT_VERTEX_RETURN),
        "benchmark requires EXPERIMENTAL_RAY_HIT_VERTEX_RETURN on {}",
        device.capabilities.adapter_name
    );
    assert!(
        features.contains(wgpu::Features::TIMESTAMP_QUERY),
        "benchmark requires TIMESTAMP_QUERY on {}",
        device.capabilities.adapter_name
    );

    let d = &device.device;
    let out_bytes = (BENCH_W as u64) * (BENCH_H as u64) * 16;
    let out_buf = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("bench out"),
        size: out_bytes,
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    });

    let vr_mod = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("bench vr"),
        source: wgpu::ShaderSource::Wgsl(BENCH_GI_VR_WGSL.into()),
    });
    let gb_src = format!("enable wgpu_ray_query;\n{RT_HIT_ATTRIBUTES_WGSL}\n{BENCH_GI_GB_BODY_WGSL}");
    let gb_mod = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("bench gb"),
        source: wgpu::ShaderSource::Wgsl(gb_src.into()),
    });

    let ro_storage = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let vr_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("bench vr bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::AccelerationStructure { vertex_return: true },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    });
    let gb_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("bench gb bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::AccelerationStructure { vertex_return: false },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            ro_storage(3),
            ro_storage(4),
            ro_storage(5),
        ],
    });

    let vr_pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("bench vr pl"),
        bind_group_layouts: &[Some(&vr_bgl)],
        immediate_size: 0,
    });
    let gb_pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("bench gb pl"),
        bind_group_layouts: &[Some(&gb_bgl)],
        immediate_size: 0,
    });
    let vr_pipe = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("bench vr"),
        layout: Some(&vr_pl),
        module: &vr_mod,
        entry_point: Some("bench_gi_vr"),
        compilation_options: Default::default(),
        cache: None,
    });
    let gb_pipe = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("bench gb"),
        layout: Some(&gb_pl),
        module: &gb_mod,
        entry_point: Some("bench_gi_gb"),
        compilation_options: Default::default(),
        cache: None,
    });

    println!("Adapter: {}", device.capabilities.adapter_name);
    for (label, w, h) in [
        ("GI trace (1920x1080 full-res)", BENCH_W, BENCH_H),
        (
            "RT reflections trace (960x540 half-res)",
            BENCH_W / 2,
            BENCH_H / 2,
        ),
    ] {
        let scene = build_comparison_scene(&device, w, h);
        let params_buf = create_buffer_with_data(
            d,
            "bench params",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&scene.params),
        );
        let bindings = scene.hit_buffers.bindings();
        let vr_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bench vr bg"),
            layout: &vr_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: scene.tlas.as_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: out_buf.as_entire_binding(),
                },
            ],
        });
        let gb_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bench gb bg"),
            layout: &gb_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: scene.tlas.as_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: out_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: bindings.records.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: bindings.indices.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: bindings.vertices.as_entire_binding(),
                },
            ],
        });
        let groups = (w.div_ceil(8), h.div_ceil(8));
        let mut vr_reps = Vec::with_capacity(BENCH_REPS);
        let mut gb_reps = Vec::with_capacity(BENCH_REPS);
        for rep in 0..BENCH_REPS {
            let vr_ms = time_compute_pass_ms(&device, &vr_pipe, &vr_bg, groups);
            let gb_ms = time_compute_pass_ms(&device, &gb_pipe, &gb_bg, groups);
            vr_reps.push(vr_ms);
            gb_reps.push(gb_ms);
            println!(
                "{label} rep {}: vertex_return={vr_ms:.4} ms  global_buffer={gb_ms:.4} ms",
                rep + 1
            );
        }
        let vr_med = median(vr_reps.clone());
        let gb_med = median(gb_reps.clone());
        let delta_ms = gb_med - vr_med;
        let delta_pct = if vr_med > 0.0 {
            delta_ms / vr_med * 100.0
        } else {
            0.0
        };
        println!(
            "{label} MEDIAN: vertex_return={vr_med:.4} ms | global_buffer={gb_med:.4} ms | delta={delta_ms:+.4} ms ({delta_pct:+.2}%)"
        );
    }

    // Also measure production FrameRenderer end-to-end 1080p pass deltas (off vs ReSTIR GI vs
    // RT reflections) across 3 interleaved reps on the global-buffer path.
    let lab = lab_room_scene(BENCH_W, BENCH_H);
    let post = PostSettings::default();
    let mut q_off = FrameQuality::LAB;
    q_off.gi_probes = true;
    let mut q_gi = q_off;
    q_gi.restir_gi = true;

    let mut r_off = FrameRenderer::new();
    r_off.set_gpu_timing(&device, true);
    let mut r_gi = FrameRenderer::new();
    r_gi.set_gpu_timing(&device, true);
    let mut r_refl = FrameRenderer::new();
    r_refl.set_gpu_timing(&device, true);
    r_refl
        .set_rt_reflections(RtReflectionsSettings {
            on: true,
            roughness_cutoff: 0.4,
            half_res: true,
            denoise: true,
        })
        .expect("valid");

    let mut off_reps = Vec::with_capacity(BENCH_REPS);
    let mut gi_reps = Vec::with_capacity(BENCH_REPS);
    let mut refl_reps = Vec::with_capacity(BENCH_REPS);
    for rep in 0..BENCH_REPS {
        let mut s_off = Vec::new();
        let mut s_gi = Vec::new();
        let mut s_refl = Vec::new();
        let mut last_ids = [0u64; 3];
        for step in 0..(BENCH_WARMUP + 12) {
            let mut shifted = lab.clone();
            shifted.eye[0] = 0.002 * (rep * 16 + step) as f32;
            let mut f_off = shifted.as_frame_scene_with_quality(q_off);
            f_off.post = Some(&post);
            let mut f_gi = shifted.as_frame_scene_with_quality(q_gi);
            f_gi.post = Some(&post);

            let _ = r_off.render_offscreen(&device, &f_off).expect("off");
            let _ = r_gi.render_offscreen(&device, &f_gi).expect("gi");
            let _ = r_refl.render_offscreen(&device, &f_off).expect("refl");
            if step >= BENCH_WARMUP {
                for (slot, (r, dst)) in [(&r_off, &mut s_off), (&r_gi, &mut s_gi), (&r_refl, &mut s_refl)]
                    .into_iter()
                    .enumerate()
                {
                    let t = r.gpu_timings();
                    if t.sample_id != 0 && t.sample_id != last_ids[slot] {
                        last_ids[slot] = t.sample_id;
                        dst.push(f64::from(t.frame_ms));
                    }
                }
            }
        }
        let m_off = median(s_off);
        let m_gi = median(s_gi);
        let m_refl = median(s_refl);
        off_reps.push(m_off);
        gi_reps.push(m_gi - m_off);
        refl_reps.push(m_refl - m_off);
        println!(
            "FrameRenderer 1080p rep {}: off={m_off:.3} ms | restir_gi_delta={:+.3} ms | rt_reflections_delta={:+.3} ms",
            rep + 1,
            m_gi - m_off,
            m_refl - m_off,
        );
    }
    println!(
        "FrameRenderer 1080p MEDIAN (global_buffer): off={:.3} ms | restir_gi_delta={:+.3} ms | rt_reflections_delta={:+.3} ms",
        median(off_reps),
        median(gi_reps),
        median(refl_reps),
    );
}
