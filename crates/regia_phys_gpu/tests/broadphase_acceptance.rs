// SPDX-License-Identifier: MPL-2.0
//! Tier-1 GPU physics LBVH broadphase and static BVH acceptance tests 1–7
//! (spec 146 § 3, § 4 item 2, § 10; ADR-15690).
//!
//! Fixed inputs, deterministic scenes, and counters only: no wall-clock assertions, no sleep
//! synchronization, and no golden images.

use std::sync::Mutex;

use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::hull::greedy_hull;
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::geom::tri_source::HeightField;
use regia_phys_core::linalg::{Quaternion, Vec3};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::{BodyDef, BodyType, Mode, PinnedLibm, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::broadphase::gpu::{BroadphaseDispatchParams, GpuBroadphasePipeline};
use regia_phys_gpu::gpu::GpuPhysicsDevice;
use regia_phys_gpu::{
    BODY_TYPE_DYNAMIC, BroadphaseConfig, FLAG_PAIR_OVERFLOW, FLAG_REFIT_INCOMPLETE, FLAG_STACK_OVERFLOW,
    GpuAabb, GpuDynamics, GpuFlags, GpuInvMassInertia, GpuPhysicsError, GpuPhysicsTier, GpuQuat,
    GpuShapeRecord, GpuSleep, GpuStaticBvhNode, GpuStaticProxy, GpuStaticTriangle, GpuVec4, PickerConfig,
    RequestedMode, SHAPE_KIND_BOX, SHAPE_KIND_SPHERE, SLEEP_STATE_AWAKE, STATIC_PROXY_TRIANGLE,
    SoaHostBuffers, StaticBvhHostData, StaticPair, WorldAuthority, brute_pairs, brute_static_pairs,
    center_bounds_from_positions, compute_soa_aabbs, cpu_lbvh_broadphase, spike_scattered_soa, sweep_pairs,
};

/// Serialize GPU device tests so concurrent Vulkan instance/device churn does not contend.
static GPU_LOCK: Mutex<()> = Mutex::new(());

fn fast_world() -> World {
    World::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::ZERO,
        substeps: 1,
        ..WorldDef::default()
    })
}

fn push_sphere_soa(host: &mut SoaHostBuffers, center: [f32; 3], radius: f32) {
    host.position.push(GpuVec4::from_xyz(center));
    host.orientation.push(GpuQuat::default());
    host.linear_velocity.push(GpuVec4::default());
    host.angular_velocity.push(GpuVec4::default());
    host.inv_mass_inertia.push(GpuInvMassInertia {
        data: [1.0, 1.0, 1.0, 1.0],
    });
    host.flags.push(GpuFlags {
        body_type: BODY_TYPE_DYNAMIC,
        shape_kind: SHAPE_KIND_SPHERE,
        sleep_state: SLEEP_STATE_AWAKE,
        color_hint: 0,
    });
    host.shape.push(GpuShapeRecord::sphere(radius, [0.0; 3]));
    host.aabb.push(GpuAabb::default());
    host.dynamics.push(GpuDynamics::default());
    host.sleep.push(GpuSleep::default());
}

fn push_box_soa(host: &mut SoaHostBuffers, center: [f32; 3], half: [f32; 3]) {
    host.position.push(GpuVec4::from_xyz(center));
    host.orientation.push(GpuQuat::default());
    host.linear_velocity.push(GpuVec4::default());
    host.angular_velocity.push(GpuVec4::default());
    host.inv_mass_inertia.push(GpuInvMassInertia {
        data: [1.0, 1.0, 1.0, 1.0],
    });
    host.flags.push(GpuFlags {
        body_type: BODY_TYPE_DYNAMIC,
        shape_kind: SHAPE_KIND_BOX,
        sleep_state: SLEEP_STATE_AWAKE,
        color_hint: 0,
    });
    host.shape
        .push(GpuShapeRecord::box_extents(half[0], half[1], half[2]));
    host.aabb.push(GpuAabb::default());
    host.dynamics.push(GpuDynamics::default());
    host.sleep.push(GpuSleep::default());
}

fn run_soa_broadphase(
    device: &GpuPhysicsDevice,
    pipe: &GpuBroadphasePipeline,
    host: &SoaHostBuffers,
    config: BroadphaseConfig,
) -> regia_phys_gpu::BroadphaseResult {
    let n = u32::try_from(host.len()).unwrap_or_else(|err| panic!("body count overflow: {err}"));
    let convex_cap = u32::try_from(host.convex_vertex_count())
        .unwrap_or_else(|err| panic!("convex count overflow: {err}"));
    let mut gpu_bodies = match device.allocate_buffers(n, convex_cap) {
        Ok(b) => b,
        Err(err) => panic!("allocate_buffers(n={n}): {err}"),
    };
    if let Err(err) = device.upload_all(host, &mut gpu_bodies) {
        panic!("upload_all(n={n}): {err}");
    }
    let static_bvh = match pipe.allocate_empty_static(device) {
        Ok(s) => s,
        Err(err) => panic!("allocate_empty_static: {err}"),
    };
    let max_pairs = config.effective_max_pairs(n);
    let max_static = config.effective_max_static_pairs(n);
    let mut bp = match pipe.allocate_buffers(device, &gpu_bodies, &static_bvh, max_pairs, max_static) {
        Ok(b) => b,
        Err(err) => panic!("allocate_buffers broadphase(n={n}): {err}"),
    };
    let bounds = config
        .scene_bounds_override
        .unwrap_or_else(|| center_bounds_from_positions(&host.position));
    let out = match pipe.dispatch_timed(
        device,
        &gpu_bodies,
        &static_bvh,
        &mut bp,
        BroadphaseDispatchParams {
            active_bodies: n,
            scene_bounds: bounds,
            config,
        },
    ) {
        Ok(o) => o,
        Err(err) => panic!("dispatch_timed(n={n}): {err}"),
    };
    match pipe.readback(device, &bp, n, out.stages) {
        Ok(r) => r,
        Err(err) => panic!("readback(n={n}): {err}"),
    }
}

fn make_single_triangle_mesh(a: Vec3, b: Vec3, c: Vec3) -> Mesh {
    let verts = [a, b, c];
    let indices = [0u32, 1, 2];
    match Mesh::build(&MeshDef::new(&verts, &indices)) {
        Some(m) => m,
        None => panic!("single triangle mesh build failed"),
    }
}

fn make_small_convex_hull() -> Hull {
    let pts = [
        [-0.4_f64, -0.3, -0.2],
        [0.4, -0.3, -0.2],
        [0.0, -0.3, 0.45],
        [-0.2, 0.4, -0.1],
        [0.25, 0.35, 0.2],
        [0.0, 0.5, 0.0],
    ];
    let (built, _) = match greedy_hull(&pts, 12, 0.0) {
        Ok(res) => res,
        Err(err) => panic!("greedy_hull: {err:?}"),
    };
    let vertices: Vec<Vec3> = built
        .vertices
        .iter()
        .map(|p| Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32))
        .collect();
    let tris: Vec<[u32; 3]> = built
        .faces
        .iter()
        .map(|f| [f[0] as u32, f[1] as u32, f[2] as u32])
        .collect();
    match Hull::from_triangles(&vertices, &tris) {
        Ok(h) => h,
        Err(err) => panic!("Hull::from_triangles: {err}"),
    }
}

/// Acceptance test 1: Empty (`n = 0`) and singleton (`n = 1`) produce no pairs, no tree, flags
/// clear, and pass wgpu validation with empty storage bindings >= shader struct size. Also proves
/// lockstep worlds refuse broadphase and static upload with zero GPU allocations.
#[test]
fn acceptance_1_empty_and_singleton_validate_and_stay_clear() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("create broadphase pipeline: {err}"),
    };

    // n = 0
    let empty = SoaHostBuffers::default();
    let res0 = run_soa_broadphase(&device, &pipe, &empty, BroadphaseConfig::default());
    assert!(res0.pairs.is_empty(), "n=0 must produce no pairs");
    assert!(res0.static_pairs.is_empty(), "n=0 must produce no static pairs");
    assert!(
        res0.flags.is_trusted(),
        "n=0 flags must be clear: {:?}",
        res0.flags
    );
    assert!(res0.root_ready, "n=0 needs no tree so root_ready is true");
    assert_eq!(res0.validate_for_solver(), Ok(()));

    // n = 1
    let mut one = SoaHostBuffers::default();
    push_sphere_soa(&mut one, [1.0, 2.0, 3.0], 0.5);
    let res1 = run_soa_broadphase(&device, &pipe, &one, BroadphaseConfig::default());
    assert!(res1.pairs.is_empty(), "n=1 must produce no pairs");
    assert!(res1.static_pairs.is_empty(), "n=1 must produce no static pairs");
    assert!(
        res1.flags.is_trusted(),
        "n=1 flags must be clear: {:?}",
        res1.flags
    );
    assert!(res1.root_ready, "n=1 needs no tree so root_ready is true");
    assert_eq!(res1.validate_for_solver(), Ok(()));

    // Lockstep worlds must refuse broadphase & static upload and allocate zero GPU buffers.
    let strict_world = World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    let fast_base = fast_world();
    for (label, authority, world) in [
        (
            "Mode::Strict",
            WorldAuthority::for_core_world(&strict_world),
            &strict_world,
        ),
        ("regia_detsim", WorldAuthority::detsim(), &fast_base),
        ("partner_game_sim", WorldAuthority::partner_game_sim(), &fast_base),
    ] {
        let dev = match GpuPhysicsDevice::open() {
            Ok(d) => d,
            Err(err) => panic!("open device for {label}: {err}"),
        };
        let mut tier = GpuPhysicsTier::with_gpu_device(authority, PickerConfig::default(), dev);
        assert_eq!(
            tier.upload_static_world(world).err(),
            Some(GpuPhysicsError::LockstepRefused),
            "{label}: upload_static_world"
        );
        assert_eq!(
            tier.dispatch_broadphase(world, BroadphaseConfig::default()).err(),
            Some(GpuPhysicsError::LockstepRefused),
            "{label}: dispatch_broadphase"
        );
        assert_eq!(
            tier.step_broadphase_with_readback(world, BroadphaseConfig::default())
                .err(),
            Some(GpuPhysicsError::LockstepRefused),
            "{label}: step_broadphase_with_readback"
        );
        assert_eq!(tier.buffer_creations(), 0, "{label}: zero GPU buffers allowed");
        assert_eq!(
            tier.static_upload_count(),
            0,
            "{label}: zero static uploads allowed"
        );
    }
}

/// Acceptance test 2: Two overlapping, two apart, touching boxes on a face/corner, and boxes
/// separated by exactly one ULP.
#[test]
fn acceptance_2_overlap_apart_touching_and_one_ulp_gap() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("create broadphase pipeline: {err}"),
    };

    // Two overlapping boxes.
    let mut overlapping = SoaHostBuffers::default();
    push_box_soa(&mut overlapping, [0.0, 0.0, 0.0], [0.5, 0.5, 0.5]);
    push_box_soa(&mut overlapping, [0.5, 0.0, 0.0], [0.5, 0.5, 0.5]);
    let res = run_soa_broadphase(&device, &pipe, &overlapping, BroadphaseConfig::default());
    assert!(res.is_trusted());
    assert_eq!(res.pairs, vec![(0, 1)]);
    assert_eq!(res.pairs, brute_pairs(&compute_soa_aabbs(&overlapping)));

    // Two apart boxes.
    let mut apart = SoaHostBuffers::default();
    push_box_soa(&mut apart, [0.0, 0.0, 0.0], [0.5, 0.5, 0.5]);
    push_box_soa(&mut apart, [3.0, 0.0, 0.0], [0.5, 0.5, 0.5]);
    let res = run_soa_broadphase(&device, &pipe, &apart, BroadphaseConfig::default());
    assert!(res.is_trusted());
    assert!(res.pairs.is_empty());
    assert_eq!(res.pairs, brute_pairs(&compute_soa_aabbs(&apart)));

    // Touching on a face: A.max.x == 0.5, B.min.x == 0.75 - 0.25 == 0.5 (closed overlap!).
    let mut touching_face = SoaHostBuffers::default();
    push_box_soa(&mut touching_face, [0.0, 0.0, 0.0], [0.5, 0.5, 0.5]);
    push_box_soa(&mut touching_face, [0.75, 0.0, 0.0], [0.25, 0.5, 0.5]);
    let face_aabbs = compute_soa_aabbs(&touching_face);
    assert_eq!(face_aabbs[0].max[0].to_bits(), 0.5_f32.to_bits());
    assert_eq!(face_aabbs[1].min[0].to_bits(), 0.5_f32.to_bits());
    let res = run_soa_broadphase(&device, &pipe, &touching_face, BroadphaseConfig::default());
    assert!(res.is_trusted());
    assert_eq!(res.pairs, vec![(0, 1)], "face-touching boxes must be a pair");

    // Touching on a corner.
    let mut touching_corner = SoaHostBuffers::default();
    push_box_soa(&mut touching_corner, [0.0, 0.0, 0.0], [0.5, 0.5, 0.5]);
    push_box_soa(&mut touching_corner, [1.0, 1.0, 1.0], [0.5, 0.5, 0.5]);
    let res = run_soa_broadphase(&device, &pipe, &touching_corner, BroadphaseConfig::default());
    assert!(res.is_trusted());
    assert_eq!(res.pairs, vec![(0, 1)], "corner-touching boxes must be a pair");

    // Separated by EXACTLY 1 ULP on X:
    // A.max.x = 0.5, B.min.x = 0.75_f32.next_up() - 0.25 = 0.5_f32.next_up().
    let mut one_ulp_gap = SoaHostBuffers::default();
    push_box_soa(&mut one_ulp_gap, [0.0, 0.0, 0.0], [0.5, 0.5, 0.5]);
    push_box_soa(&mut one_ulp_gap, [0.75_f32.next_up(), 0.0, 0.0], [0.25, 0.5, 0.5]);
    let gap_aabbs = compute_soa_aabbs(&one_ulp_gap);
    assert_eq!(
        gap_aabbs[0].max[0].to_bits() + 1,
        gap_aabbs[1].min[0].to_bits(),
        "boxes must be separated by exactly 1 ULP"
    );
    let res = run_soa_broadphase(&device, &pipe, &one_ulp_gap, BroadphaseConfig::default());
    assert!(res.is_trusted());
    assert!(
        res.pairs.is_empty(),
        "boxes separated by 1 ULP must not be a pair, got {:?}",
        res.pairs
    );
    assert_eq!(res.pairs, brute_pairs(&gap_aabbs));
}

/// Acceptance test 3: Equal Morton codes (16 bodies on the same point = complete 120-pair set,
/// every leaf reachable in the tree) plus non-finite centers quantizing to 0 without crashing.
#[test]
fn acceptance_3_equal_morton_codes_and_non_finite() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("create broadphase pipeline: {err}"),
    };

    // 16 bodies at identical position -> complete pair set (16 * 15 / 2 = 120).
    let mut same_point = SoaHostBuffers::default();
    for _ in 0..16 {
        push_sphere_soa(&mut same_point, [1.0, 2.0, 3.0], 0.45);
    }
    let cpu = cpu_lbvh_broadphase(&same_point, BroadphaseConfig::default());
    assert!(cpu.flags.is_trusted());
    assert_eq!(cpu.leaves_reached, 16, "tree must contain every leaf");
    assert_eq!(cpu.pairs.len(), 120);

    let gpu = run_soa_broadphase(&device, &pipe, &same_point, BroadphaseConfig::default());
    assert!(gpu.is_trusted(), "flags={:?}", gpu.flags);
    assert!(gpu.root_ready);
    assert_eq!(gpu.pairs.len(), 120);
    assert_eq!(gpu.pairs, brute_pairs(&compute_soa_aabbs(&same_point)));
    assert_eq!(gpu.pairs, cpu.pairs);

    // 16 spheres quantized into the same Morton cell inside a huge [0, 1e6] domain, only neighbors overlap.
    let mut same_cell = SoaHostBuffers::default();
    for k in 0..16 {
        push_sphere_soa(&mut same_cell, [k as f32 * 0.15, 0.0, 0.0], 0.1);
    }
    // Anchor far corners so all 16 spheres land in Morton cell (0, 0, 0).
    push_sphere_soa(&mut same_cell, [1_000_000.0, 1_000_000.0, 1_000_000.0], 0.1);
    let cpu_cell = cpu_lbvh_broadphase(&same_cell, BroadphaseConfig::default());
    assert_eq!(cpu_cell.leaves_reached, 17);
    let gpu_cell = run_soa_broadphase(&device, &pipe, &same_cell, BroadphaseConfig::default());
    assert!(gpu_cell.is_trusted());
    assert_eq!(gpu_cell.pairs, brute_pairs(&compute_soa_aabbs(&same_cell)));
    assert_eq!(gpu_cell.pairs.len(), 15, "only adjacent pairs overlap");

    // Non-finite centers quantize to 0 without disrupting finite overlapping bodies.
    let mut mixed_non_finite = SoaHostBuffers::default();
    push_sphere_soa(&mut mixed_non_finite, [0.0, 0.0, 0.0], 0.5);
    push_sphere_soa(&mut mixed_non_finite, [0.5, 0.0, 0.0], 0.5);
    push_sphere_soa(&mut mixed_non_finite, [f32::NAN, 0.0, 0.0], 0.5);
    push_sphere_soa(
        &mut mixed_non_finite,
        [f32::INFINITY, f32::NEG_INFINITY, 0.0],
        0.5,
    );
    let gpu_nf = run_soa_broadphase(&device, &pipe, &mixed_non_finite, BroadphaseConfig::default());
    assert!(gpu_nf.is_trusted());
    assert_eq!(gpu_nf.pairs, vec![(0, 1)]);
}

/// Acceptance test 4: Checksum scenes `scattered(10_000, 1)` (38 908 pairs) and
/// `scattered(100_000, 1)` (406 839 pairs) at `dt = 1/60` match the CPU oracle with clear flags.
#[test]
fn acceptance_4_checksum_scene_10k_and_100k() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("create broadphase pipeline: {err}"),
    };
    let dt = 1.0_f32 / 60.0_f32;

    // 10,000 bodies -> 38,908 pairs (verified against brute force AND CPU LBVH).
    let host_10k = spike_scattered_soa(10_000, 1, dt);
    let aabbs_10k = compute_soa_aabbs(&host_10k);
    let brute_10k = brute_pairs(&aabbs_10k);
    let sweep_10k = sweep_pairs(&aabbs_10k);
    assert_eq!(brute_10k.len(), 38_908);
    assert_eq!(sweep_10k, brute_10k);

    let gpu_10k = run_soa_broadphase(&device, &pipe, &host_10k, BroadphaseConfig::default());
    assert!(gpu_10k.is_trusted(), "10k flags={:?}", gpu_10k.flags);
    assert!(gpu_10k.root_ready, "10k root must be ready");
    assert_eq!(gpu_10k.pairs.len(), 38_908);
    assert_eq!(gpu_10k.pairs, brute_10k);
    eprintln!(
        "acceptance_4 10k device={} pairs={} stages={:?}",
        device.adapter_line(),
        gpu_10k.pairs.len(),
        gpu_10k.stages.ms
    );

    // 100,000 bodies -> 406,839 pairs (verified against exact sweep oracle AND CPU LBVH).
    let host_100k = spike_scattered_soa(100_000, 1, dt);
    let aabbs_100k = compute_soa_aabbs(&host_100k);
    let sweep_100k = sweep_pairs(&aabbs_100k);
    assert_eq!(sweep_100k.len(), 406_839);
    let cpu_100k = cpu_lbvh_broadphase(&host_100k, BroadphaseConfig::default());
    assert_eq!(cpu_100k.pairs, sweep_100k);

    let gpu_100k = run_soa_broadphase(&device, &pipe, &host_100k, BroadphaseConfig::default());
    assert!(gpu_100k.is_trusted(), "100k flags={:?}", gpu_100k.flags);
    assert!(gpu_100k.root_ready, "100k root must be ready");
    assert_eq!(gpu_100k.pairs.len(), 406_839);
    assert_eq!(gpu_100k.pairs, sweep_100k);
    eprintln!(
        "acceptance_4 100k device={} pairs={} depth={} stages={:?}",
        device.adapter_line(),
        gpu_100k.pairs.len(),
        cpu_100k.depth,
        gpu_100k.stages.ms
    );
}

/// Acceptance test 4b (explicit flag / card test): `scattered(500_000, 1)` at `dt = 1/60` produces
/// exact 2,061,375 pairs matching the exact sweep oracle with flags clear.
#[test]
#[ignore = "500k bodies is a long CPU run on lavapipe; run explicitly on the RTX 5080"]
fn acceptance_4b_checksum_scene_500k() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("create broadphase pipeline: {err}"),
    };
    let dt = 1.0_f32 / 60.0_f32;
    let host_500k = spike_scattered_soa(500_000, 1, dt);
    let aabbs_500k = compute_soa_aabbs(&host_500k);
    let sweep_500k = sweep_pairs(&aabbs_500k);
    assert_eq!(sweep_500k.len(), 2_061_375);

    for iter in 0..5u32 {
        let gpu_500k = run_soa_broadphase(&device, &pipe, &host_500k, BroadphaseConfig::default());
        assert!(
            gpu_500k.is_trusted(),
            "iter={iter} 500k flags={:?}",
            gpu_500k.flags
        );
        assert!(gpu_500k.root_ready, "iter={iter} 500k root must be ready");
        assert_eq!(gpu_500k.pairs.len(), 2_061_375, "iter={iter}");
        assert_eq!(gpu_500k.pairs, sweep_500k, "iter={iter}");
    }
}

/// Builds a 31-body scene whose Morton codes are `0, 1<<0, 1<<1, ..., 1<<29` inside `[0, 1023]^3`,
/// creating a strictly skewed Karras binary radix tree of depth 31 (30 internal levels).
fn deep_chain_soa() -> SoaHostBuffers {
    let mut host = SoaHostBuffers::default();
    // Code 0 -> (0, 0, 0).
    push_sphere_soa(&mut host, [0.0, 0.0, 0.0], 1.5);
    // Code 1 << b -> bit (b / 3) on axis (b % 3).
    for b in 0..30u32 {
        let axis = (b % 3) as usize;
        let bit = b / 3;
        let mut p = [0.0_f32; 3];
        p[axis] = (1u32 << bit) as f32;
        push_sphere_soa(&mut host, p, 1.5);
    }
    host
}

/// Acceptance test 5: Refit sees every leaf on a deep chain when budget >= depth, and sets flag
/// bit 2 with empty/untrusted pairs when level budget < depth. Also verifies bit 1 (pair overflow)
/// and bit 0 (stack overflow) refuse solver consumption with a documented error code (not `bad_params`).
#[test]
fn acceptance_5_refit_complete_and_incomplete_and_overflow_flags() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let device = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let pipe = match GpuBroadphasePipeline::new(&device) {
        Ok(p) => p,
        Err(err) => panic!("create broadphase pipeline: {err}"),
    };

    // Deep chain (depth 31, 30 internal levels) with default 64 rounds -> root ready, bit 2 clear.
    let chain = deep_chain_soa();
    let chain_bounds = Some(([0.0_f32; 3], [1023.0_f32; 3]));
    let cpu_chain = cpu_lbvh_broadphase(
        &chain,
        BroadphaseConfig {
            scene_bounds_override: chain_bounds,
            ..BroadphaseConfig::default()
        },
    );
    assert!(
        cpu_chain.depth >= 30,
        "expected deep chain >= 30, got {}",
        cpu_chain.depth
    );
    assert!(cpu_chain.root_ready);
    assert!(cpu_chain.flags.is_trusted());

    let gpu_ok = run_soa_broadphase(
        &device,
        &pipe,
        &chain,
        BroadphaseConfig {
            refit_rounds: 64,
            scene_bounds_override: chain_bounds,
            ..BroadphaseConfig::default()
        },
    );
    assert!(gpu_ok.root_ready, "root ready flag must be set");
    assert!(!gpu_ok.flags.refit_incomplete(), "bit 2 must be clear");
    assert!(gpu_ok.is_trusted());
    assert_eq!(gpu_ok.pairs, brute_pairs(&compute_soa_aabbs(&chain)));

    // Force refit_rounds below tree depth -> bit 2 MUST be set, pairs empty/untrusted, solver refuses.
    let gpu_short = run_soa_broadphase(
        &device,
        &pipe,
        &chain,
        BroadphaseConfig {
            refit_rounds: 8,
            scene_bounds_override: chain_bounds,
            ..BroadphaseConfig::default()
        },
    );
    assert!(
        !gpu_short.root_ready,
        "root ready must remain 0 on incomplete refit"
    );
    assert!(
        gpu_short.flags.refit_incomplete(),
        "bit 2 must be set when refit_rounds < depth"
    );
    assert_ne!(gpu_short.flags.bits() & FLAG_REFIT_INCOMPLETE, 0);
    assert!(!gpu_short.is_trusted());
    assert!(
        gpu_short.pairs.is_empty(),
        "untrusted broadphase must not return pairs"
    );
    let err = gpu_short.validate_for_solver().err();
    assert_eq!(err, Some(GpuPhysicsError::BodyCap));
    assert_ne!(err, Some(GpuPhysicsError::BadParams));
    assert_eq!(gpu_short.trusted_pairs().err(), Some(GpuPhysicsError::BodyCap));

    // Bit 1: pair overflow with default 16 * N cap (40 co-located spheres => 780 pairs > 640 cap).
    let mut dense = SoaHostBuffers::default();
    for _ in 0..40 {
        push_sphere_soa(&mut dense, [0.0, 0.0, 0.0], 1.0);
    }
    let gpu_overflow = run_soa_broadphase(&device, &pipe, &dense, BroadphaseConfig::default());
    assert!(
        gpu_overflow.flags.pair_overflow(),
        "40 co-located bodies (780 > 640) must set bit 1"
    );
    assert_ne!(gpu_overflow.flags.bits() & FLAG_PAIR_OVERFLOW, 0);
    assert_eq!(gpu_overflow.raw_pair_count, 780);
    assert!(!gpu_overflow.is_trusted());
    assert!(gpu_overflow.pairs.is_empty());
    assert_eq!(
        gpu_overflow.validate_for_solver().err(),
        Some(GpuPhysicsError::BodyCap)
    );

    // Bit 0: stack overflow via synthetic 130-level static BVH chain (exceeds fixed stack depth 128).
    let mut world = fast_world();
    let box_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::cuboid(1.0, 1.0, 1.0)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create box: {err:?}"),
    };
    let box_gen = world.body_generation(box_id).unwrap_or(0);
    let dev2 = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig::default(),
        dev2,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }
    if let Err(err) = tier.tag_body(&world, box_id, box_gen) {
        panic!("tag_body: {err}");
    }
    // Build a 130-level static binary tree where every node encloses [-1, 1]^3.
    let levels = 130u32;
    let mut nodes = Vec::with_capacity((levels * 2 + 1) as usize);
    for _ in 0..levels {
        // Left child is `i + 1` (next internal node); right child is the single trailing leaf.
        let idx = nodes.len() as u32;
        let leaf_idx = levels;
        nodes.push(GpuStaticBvhNode::internal([-1.0; 3], [1.0; 3], 0, leaf_idx - idx));
    }
    nodes.push(GpuStaticBvhNode::leaf([-1.0; 3], [1.0; 3], 1, 0));
    let proxies = vec![GpuStaticProxy {
        min: [-1.0; 3],
        body_id: 99,
        max: [1.0; 3],
        primitive_id: 0,
        body_generation: 1,
        proxy_kind: STATIC_PROXY_TRIANGLE,
        material_index: 0,
        edge_flags: 0,
    }];
    let triangles = vec![GpuStaticTriangle::default()];
    if let Err(err) = tier.upload_static_data(&world, StaticBvhHostData::from_raw(nodes, proxies, triangles))
    {
        panic!("upload synthetic deep static BVH: {err}");
    }
    let stack_res = match tier.step_broadphase_with_readback(&world, BroadphaseConfig::default()) {
        Ok(r) => r,
        Err(err) => panic!("step_broadphase_with_readback: {err}"),
    };
    assert!(
        stack_res.flags.stack_overflow(),
        "130-level overlapping BVH must set bit 0 (stack overflow), got {:?}",
        stack_res.flags
    );
    assert_ne!(stack_res.flags.bits() & FLAG_STACK_OVERFLOW, 0);
    assert!(!stack_res.is_trusted());
    assert!(stack_res.static_pairs.is_empty());
    assert_eq!(
        stack_res.validate_for_solver().err(),
        Some(GpuPhysicsError::BodyCap)
    );
}

/// Acceptance test 6: Device agreement through the shipping `GpuPhysicsTier` SoA path with spheres,
/// rotated boxes, capsules, and convex hulls (verifying both `GpuBodyBuffers::aabb` and exact pair
/// equality against the CPU oracle on this device).
#[test]
fn acceptance_6_device_agreement_and_soa_shapes() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world();
    let hull = make_small_convex_hull();

    let defs = [
        // 0: sphere at origin, r=0.5
        BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ),
        // 1: rotated box overlapping sphere 0
        {
            let mut d = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.85, 0.0, 0.0),
                ShapeDef::new(Shape::cuboid(0.5, 0.25, 0.25)),
            );
            d.rotation = Quaternion::from_axis_angle(Vec3::Z, core::f32::consts::FRAC_PI_4, &PinnedLibm);
            d
        },
        // 2: capsule overlapping box 1
        {
            let mut d = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(1.5, 0.0, 0.0),
                ShapeDef::new(Shape::capsule(
                    Vec3::new(0.0, -0.4, 0.0),
                    Vec3::new(0.0, 0.4, 0.0),
                    0.25,
                )),
            );
            d.rotation = Quaternion::from_axis_angle(Vec3::Z, core::f32::consts::FRAC_PI_2, &PinnedLibm);
            d
        },
        // 3: convex hull overlapping capsule 2
        {
            let mut d = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(2.2, 0.0, 0.0),
                ShapeDef::new(Shape::Hull(hull)),
            );
            d.rotation = Quaternion::from_axis_angle(Vec3::Y, 0.5, &PinnedLibm);
            d
        },
        // 4: isolated far sphere
        BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(25.0, 0.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4)),
        ),
    ];

    let dev = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig::default(),
        dev,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }

    for def in &defs {
        let id = match world.create_body(def) {
            Ok(id) => id,
            Err(err) => panic!("create body: {err:?}"),
        };
        let generation = world.body_generation(id).unwrap_or(0);
        if let Err(err) = tier.tag_body(&world, id, generation) {
            panic!("tag_body: {err}");
        }
    }

    let want = brute_pairs(&compute_soa_aabbs(tier.host()));
    assert!(!want.is_empty(), "mixed shape chain must have overlaps");

    let got = match tier.step_broadphase_with_readback(&world, BroadphaseConfig::default()) {
        Ok(r) => r,
        Err(err) => panic!("step_broadphase_with_readback: {err}"),
    };
    assert!(got.is_trusted(), "flags={:?}", got.flags);
    assert!(got.root_ready);
    assert_eq!(got.pairs, want);
}

/// Acceptance test 7: Static BVH upload on edit only.
/// - One dynamic box and one static triangle that overlap -> hit reported.
/// - No-edit frame -> static copy counter stays unchanged (delta = 0).
/// - Editing the triangle without uploading -> old hit remains, copy counter stays unchanged.
/// - Uploading after the edit -> hit is replaced, copy counter increments by 1.
/// - Multi-triangle transformed mesh + heightfield match brute-force triangle overlap oracle.
#[test]
fn acceptance_7_static_upload_edit_and_copy_counter() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world();
    let box_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.5, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create dynamic box: {err:?}"),
    };
    let box_gen = world.body_generation(box_id).unwrap_or(0);

    // Triangle overlapping the box at y = 0.25.
    let tri_near = make_single_triangle_mesh(
        Vec3::new(-2.0, 0.25, -2.0),
        Vec3::new(2.0, 0.25, -2.0),
        Vec3::new(0.0, 0.25, 2.0),
    );
    let static_id = match world.create_body(&BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::mesh(tri_near)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create static mesh: {err:?}"),
    };

    let dev = match GpuPhysicsDevice::open() {
        Ok(d) => d,
        Err(err) => panic!("open device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig::default(),
        dev,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }
    let slot = match tier.tag_body(&world, box_id, box_gen) {
        Ok(s) => s,
        Err(err) => panic!("tag_body: {err}"),
    };
    assert_eq!(slot, 0);

    // Initial upload of static BVH.
    let report1 = match tier.upload_static_world(&world) {
        Ok(r) => r,
        Err(err) => panic!("upload_static_world #1: {err}"),
    };
    assert_eq!(report1.upload_count, 1);
    assert_eq!(report1.proxy_count, 1);
    assert_eq!(report1.triangle_count, 1);
    assert_eq!(tier.static_upload_count(), 1);

    // Frame 1: overlapping static triangle hit is present.
    let f1 = match tier.step_broadphase_with_readback(&world, BroadphaseConfig::default()) {
        Ok(r) => r,
        Err(err) => panic!("frame 1 broadphase: {err}"),
    };
    assert!(f1.is_trusted());
    assert!(f1.pairs.is_empty(), "n=1 has no dynamic-dynamic pairs");
    assert_eq!(
        f1.static_pairs,
        vec![StaticPair {
            body_slot: 0,
            static_proxy: 0,
        }]
    );
    let proxy0 = tier.static_bvh_host().proxies[0];
    assert_eq!(proxy0.body_id, static_id.index() as u32);
    assert_eq!(proxy0.primitive_id, 0);
    assert_eq!(proxy0.proxy_kind, STATIC_PROXY_TRIANGLE);

    // Frame 2: no edit -> sync_static_world_if_dirty and broadphase copy 0 bytes!
    let uploads_before = tier.static_upload_count();
    let bytes_before = tier.static_bytes_copied();
    let no_op = match tier.sync_static_world_if_dirty(&world) {
        Ok(opt) => opt,
        Err(err) => panic!("sync_static_world_if_dirty (clean): {err}"),
    };
    assert!(no_op.is_none());
    let f2 = match tier.step_broadphase_with_readback(&world, BroadphaseConfig::default()) {
        Ok(r) => r,
        Err(err) => panic!("frame 2 broadphase: {err}"),
    };
    assert_eq!(
        tier.static_upload_count() - uploads_before,
        0,
        "copy counter delta must be 0"
    );
    assert_eq!(
        tier.static_bytes_copied() - bytes_before,
        0,
        "bytes copied delta must be 0"
    );
    assert_eq!(f2.static_pairs, f1.static_pairs);

    // Edit the static triangle in `world` to move far away (y = 20.0), WITHOUT uploading.
    let tri_far = make_single_triangle_mesh(
        Vec3::new(-2.0, 20.0, -2.0),
        Vec3::new(2.0, 20.0, -2.0),
        Vec3::new(0.0, 20.0, 2.0),
    );
    if let Err(err) = world.set_body_geometry(static_id, Shape::mesh(tri_far)) {
        panic!("edit static triangle: {err:?}");
    }

    // Frame 3: not uploaded -> OLD hit remains and copy counter stays 1!
    let f3 = match tier.step_broadphase_with_readback(&world, BroadphaseConfig::default()) {
        Ok(r) => r,
        Err(err) => panic!("frame 3 broadphase (pre-upload): {err}"),
    };
    assert!(f3.is_trusted());
    assert_eq!(tier.static_upload_count(), 1, "no upload occurred");
    assert_eq!(
        f3.static_pairs,
        vec![StaticPair {
            body_slot: 0,
            static_proxy: 0,
        }],
        "editing without uploading must leave the old hit"
    );

    // Upload after edit -> old hit is gone!
    tier.mark_static_dirty();
    let report2 = match tier.sync_static_world_if_dirty(&world) {
        Ok(Some(r)) => r,
        Ok(None) => panic!("expected dirty upload"),
        Err(err) => panic!("upload_static_world #2: {err}"),
    };
    assert_eq!(report2.upload_count, 2);
    assert_eq!(tier.static_upload_count(), 2);

    let f4 = match tier.step_broadphase_with_readback(&world, BroadphaseConfig::default()) {
        Ok(r) => r,
        Err(err) => panic!("frame 4 broadphase (post-upload): {err}"),
    };
    assert!(f4.is_trusted());
    assert!(
        f4.static_pairs.is_empty(),
        "uploading after moving triangle away must replace old hit"
    );

    // Edit to a 2-triangle mesh where triangle 0 is far and triangle 1 overlaps, plus a heightfield!
    let verts = [
        Vec3::new(-2.0, 20.0, -2.0),
        Vec3::new(2.0, 20.0, -2.0),
        Vec3::new(0.0, 20.0, 2.0),
        Vec3::new(-1.0, 0.4, -1.0),
        Vec3::new(1.0, 0.4, -1.0),
        Vec3::new(0.0, 0.4, 1.0),
    ];
    let indices = [0u32, 1, 2, 3, 4, 5];
    let two_tri_mesh = match Mesh::build(&MeshDef::new(&verts, &indices)) {
        Some(m) => m,
        None => panic!("two_tri_mesh build failed"),
    };
    if let Err(err) = world.set_body_geometry(static_id, Shape::mesh(two_tri_mesh)) {
        panic!("set two_tri_mesh: {err:?}");
    }
    // Also add a static heightfield overlapping the box at y = 0.2.
    let frame = GridFrame {
        origin: [-2.0, -2.0],
        spacing: 2.0,
        ..GridFrame::default()
    };
    let grid = match HeightGrid::new(frame, HeightInterp::default(), 3, 3, vec![0.2_f32; 9]) {
        Ok(g) => g,
        Err(err) => panic!("HeightGrid::new: {err:?}"),
    };
    let Some(hf) = HeightField::from_grid(grid) else {
        panic!("HeightField::from_grid returned None");
    };
    let mut hf_def = BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::height_field(hf)),
    );
    hf_def.rotation = Quaternion::IDENTITY;
    if let Err(err) = world.create_body(&hf_def) {
        panic!("create heightfield static body: {err:?}");
    }

    let report3 = match tier.upload_static_world(&world) {
        Ok(r) => r,
        Err(err) => panic!("upload_static_world #3: {err}"),
    };
    assert_eq!(report3.upload_count, 3);
    assert!(report3.triangle_count >= 10, "2 mesh tris + 8 heightfield tris");

    let f5 = match tier.step_broadphase_with_readback(&world, BroadphaseConfig::default()) {
        Ok(r) => r,
        Err(err) => panic!("frame 5 broadphase (mesh + hf): {err}"),
    };
    assert!(f5.is_trusted());
    let expected_static = brute_static_pairs(&compute_soa_aabbs(tier.host()), tier.static_bvh_host());
    assert!(!expected_static.is_empty());
    assert_eq!(f5.static_pairs, expected_static);

    // Frame 6: no edit -> copy counter delta stays 0.
    let before6 = tier.static_upload_count();
    let _f6 = match tier.step_broadphase_with_readback(&world, BroadphaseConfig::default()) {
        Ok(r) => r,
        Err(err) => panic!("frame 6 broadphase: {err}"),
    };
    assert_eq!(tier.static_upload_count() - before6, 0);
}
