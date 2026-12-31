// SPDX-License-Identifier: MPL-2.0
//! Hardware ray tracing on Metal (ADR-8896, ADR-8821 items 2 and 3f).
//!
//! On a Metal adapter this prints what the adapter offers (every feature, the acceleration-structure
//! limits, the macOS version and the default-on verdicts of `hwrt::apple`) and checks wgpu
//! 30.0.1's gate: no ray queries below macOS 15, and on macOS 15 or later an Apple GPU with
//! hardware ray tracing (M3 and later) must offer them and the device must get them. On any other
//! backend it prints `skipped: not a Metal adapter` and returns: the Vulkan paths have their own
//! tests (`hwrt_shadow`, `hwrt_frame`).

use regia_render::RenderDevice;
use regia_render::hwrt::{
    HwrtReason, HwrtRequest, MetalRtReason, RayTracingProbe, apple_gpu_generation, last_device_report,
    metal_rt_defaults, running_macos_version,
};

#[test]
fn the_metal_adapter_follows_the_macos_15_ray_query_gate() {
    let device = match RenderDevice::headless_with_ray_queries() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let info = device.adapter.get_info();
    if info.backend != wgpu::Backend::Metal {
        println!(
            "skipped: not a Metal adapter ({} on {:?})",
            info.name, info.backend
        );
        return;
    }
    let probe = RayTracingProbe::from_adapter(&device.adapter);
    let macos = running_macos_version();
    let generation = apple_gpu_generation(&info.name);
    let device_features = device.device.features();
    println!(
        "adapter: {} ({:?}, driver {:?} {:?})",
        info.name, info.device_type, info.driver, info.driver_info
    );
    println!("macOS: {macos:?}, Apple GPU generation: {generation:?}");
    println!("adapter features: {:?}", device.adapter.features());
    println!("device features: {device_features:?}");
    println!("probe: {probe:?}");
    let limits = device.adapter.limits();
    println!(
        "limits: max_buffers_and_acceleration_structures_per_shader_stage {}, \
         max_binding_array_acceleration_structure_elements_per_shader_stage {}, max_storage_buffers_per_shader_stage {}",
        limits.max_buffers_and_acceleration_structures_per_shader_stage,
        limits.max_binding_array_acceleration_structure_elements_per_shader_stage,
        limits.max_storage_buffers_per_shader_stage,
    );
    let report = last_device_report();
    println!("device report: {:?}", report.map(|r| r.reason().code()));
    for verdict in metal_rt_defaults(&info.name, &probe, macos, None) {
        println!(
            "default {}: on {} ({}: {})",
            verdict.feature.as_str(),
            verdict.on,
            verdict.reason.code(),
            verdict.reason.message()
        );
        assert_ne!(verdict.reason, MetalRtReason::NotMetal);
    }
    let Some(macos) = macos else {
        panic!("a Metal adapter on a Mac must read the macOS version from SystemVersion.plist");
    };
    if !macos.allows_ray_queries() {
        assert!(
            !probe.ray_query,
            "wgpu 30.0.1 offers Metal ray queries only on macOS 15 or later"
        );
        return;
    }
    // Apple GPUs with hardware ray tracing (M3 and later) answer supportsRaytracing and
    // supportsRaytracingFromRender, so wgpu offers the feature on macOS 15+.
    if generation.is_some_and(|g| g >= 3) {
        assert!(
            probe.ray_query,
            "{} on macOS {macos} offers no ray queries",
            info.name
        );
        assert!(probe.limits.is_usable(), "{:?}", probe.limits);
    }
    if probe.ray_query {
        assert!(
            device_features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY),
            "the device asked for ray queries and did not get them"
        );
        assert_eq!(
            probe.decide(HwrtRequest::On, false).reason,
            HwrtReason::Enabled,
            "the request planner must enable what the adapter offers"
        );
        // wgpu 30.0.1 never offers hit-vertex return on Metal; if a bump does, ReSTIR GI's verdict
        // changes and ADR-8896 must be revisited.
        assert!(
            !probe.vertex_return,
            "Metal now offers hit-vertex return: revisit ADR-8896 (ReSTIR GI on Metal)"
        );
    }
}

/// Triangles of an axis-aligned box.
fn box_tris(c: [f32; 3], h: [f32; 3]) -> Vec<[[f32; 3]; 3]> {
    let p = |sx: f32, sy: f32, sz: f32| [c[0] + sx * h[0], c[1] + sy * h[1], c[2] + sz * h[2]];
    let quads = [
        [p(-1., -1., 1.), p(1., -1., 1.), p(1., 1., 1.), p(-1., 1., 1.)],
        [p(1., -1., -1.), p(-1., -1., -1.), p(-1., 1., -1.), p(1., 1., -1.)],
        [p(-1., 1., 1.), p(1., 1., 1.), p(1., 1., -1.), p(-1., 1., -1.)],
        [p(-1., -1., -1.), p(1., -1., -1.), p(1., -1., 1.), p(-1., -1., 1.)],
        [p(1., -1., 1.), p(1., -1., -1.), p(1., 1., -1.), p(1., 1., 1.)],
        [p(-1., -1., -1.), p(-1., -1., 1.), p(-1., 1., 1.), p(-1., 1., -1.)],
    ];
    quads
        .iter()
        .flat_map(|q| [[q[0], q[1], q[2]], [q[0], q[2], q[3]]])
        .collect()
}

/// Median of `samples` (sorted in place).
fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

/// The GPU time of one sun-ray trace over 1920 x 1080 ground points against 1600 boxes, per tracer,
/// printed (`--nocapture`), never asserted (ADR-8896). Each sample submits `n` back-to-back traces
/// and waits for the queue; the per-trace time is (t(4) - t(1)) / 3, which cancels the fixed submit
/// and wait latency. The frame's pass timer cannot time this on Apple GPUs (ADR-8896: Metal does not
/// sample encoders without enough work). Run it on the adapter being measured.
#[test]
#[ignore = "a measurement for a real adapter (book/agents/hwrt.md)"]
fn shadow_trace_gpu_cost_on_this_adapter() {
    use regia_render::hwrt::{
        AccelInstance, AccelMesh, GpuAccel, GpuAccelMesh, ShadowBvh, ShadowFallbackPass, ShadowFallbackScene,
        ShadowParams, ShadowRayQueryPass, ShadowTargets, create_shadow_visibility, upload_shadow_origins,
    };
    use wgpu::util::DeviceExt as _;

    let device = RenderDevice::headless_with_ray_queries().expect("device");
    let d = &device.device;
    let has_rq = d.features().contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY);
    println!(
        "adapter: {} ({:?})",
        device.adapter.get_info().name,
        device.adapter.get_info().backend
    );
    let unit_box = box_tris([0.0, 0.0, 0.0], [0.4, 0.4, 0.4]);
    let mut all = Vec::new();
    let mut transforms = Vec::new();
    for i in 0..40 {
        for j in 0..40 {
            let t = [i as f32 * 2.0 - 40.0, 1.0, j as f32 * 2.0 - 40.0];
            all.extend(box_tris(t, [0.4, 0.4, 0.4]));
            transforms.push(t);
        }
    }
    let (w, h) = (1920u32, 1080u32);
    let points: Vec<[f32; 3]> = (0..w * h)
        .map(|k| {
            let (x, y) = ((k % w) as f32 / w as f32, (k / w) as f32 / h as f32);
            [x * 84.0 - 42.0, 0.0, y * 84.0 - 42.0]
        })
        .collect();
    let origins = upload_shadow_origins(d, &points);
    let visibility = create_shadow_visibility(d, points.len() as u32);
    let targets = ShadowTargets {
        origins: &origins,
        visibility: &visibility,
        sample_count: points.len() as u32,
    };
    let params = ShadowParams::toward([0.3, 1.0, 0.2]).expect("params");
    let time = |label: &str, record: &dyn Fn(&mut wgpu::CommandEncoder)| {
        let run = |n: usize| {
            let mut encoder =
                d.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) });
            for _ in 0..n {
                record(&mut encoder);
            }
            let start = std::time::Instant::now();
            device.queue.submit([encoder.finish()]);
            d.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
            start.elapsed().as_secs_f64() * 1000.0
        };
        for _ in 0..5 {
            run(1);
            run(4);
        }
        let (mut one, mut four) = (Vec::new(), Vec::new());
        for _ in 0..31 {
            one.push(run(1));
            four.push(run(4));
        }
        let (one, four) = (median(&mut one), median(&mut four));
        println!(
            "{label:>16}: 1 trace {one:7.3} ms, 4 traces {four:7.3} ms per submission (median of 31) -> {:6.3} ms per trace",
            (four - one) / 3.0
        );
    };
    let bvh = ShadowBvh::build(&all).expect("bvh");
    let fallback = ShadowFallbackPass::new(d);
    let scene = ShadowFallbackScene::upload(d, &bvh);
    println!(
        "scene: {} boxes, {} triangles, {} rays",
        transforms.len(),
        all.len(),
        points.len()
    );
    time("compute_fallback", &|e| {
        fallback.encode(d, e, &scene, &params, &targets)
    });
    if !has_rq {
        println!("skipped ray_query: no ray queries on this adapter");
        return;
    }
    let flat: Vec<[f32; 3]> = unit_box.iter().flatten().copied().collect();
    let vertices = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("cost box"),
        contents: bytemuck::cast_slice(&flat),
        usage: wgpu::BufferUsages::BLAS_INPUT,
    });
    let meshes = [AccelMesh {
        key: 1,
        generation: 1,
        vertex_count: flat.len() as u32,
        index_count: 0,
    }];
    let buffers = [GpuAccelMesh {
        key: 1,
        vertex_buffer: &vertices,
        first_vertex: 0,
        vertex_stride: 12,
        index_buffer: None,
        first_index: 0,
        opaque: true,
        geometries: &[],
    }];
    let instances: Vec<AccelInstance> = transforms
        .iter()
        .enumerate()
        .map(|(i, t)| AccelInstance {
            mesh: 1,
            transform: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [t[0], t[1], t[2], 1.0],
            ],
            custom_data: i as u32,
            mask: 0xFF,
        })
        .collect();
    let mut accel = GpuAccel::new(d).expect("ray-query device");
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("cost build"),
    });
    accel
        .build(d, &mut encoder, &meshes, &buffers, &instances)
        .expect("build");
    device.queue.submit([encoder.finish()]);
    d.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    let tlas = accel.tlas().expect("tlas");
    let pass = ShadowRayQueryPass::new(d).expect("ray-query pass");
    time("ray_query", &|e| pass.encode(d, e, tlas, &params, &targets));
}
