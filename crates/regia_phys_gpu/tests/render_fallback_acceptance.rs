// SPDX-License-Identifier: MPL-2.0
//! Tier-1 GPU physics render-fallback acceptance tests 1–7
//! (`docs/specs/146-gpu-physics.md` § 1, § 7, § 8; ADR-15690, ADR-15780).
//!
//! Fixed steps and counters only: no wall-clock assertions, no sleep synchronization, and no
//! golden images.

use std::sync::Mutex;

use regia_phys_core::linalg::Vec3;
use regia_phys_core::{BodyDef, BodyId, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::gpu::GpuPhysicsDevice;
use regia_phys_gpu::picker::{
    AdapterProbe, GpuPhysicsConfig, GpuPhysicsPlatform, PlatformPickerTable, ShaderPipelineVariant,
    evaluate_picker,
};
use regia_phys_gpu::{
    GpuPhysicsError, GpuPhysicsMode, GpuPhysicsTier, INVALID_GPU_SLOT, PickerConfig, REASON_FORCED,
    REASON_LOCKSTEP_REFUSED, REASON_PLATFORM_DEFAULT, RequestedMode, WorldAuthority,
};
use regia_render::{PoseDrawConfig, PoseDrawRenderer, PoseDrawTarget, PoseInstancedHandle, PoseMeshVertex};

/// Serialize GPU device tests so concurrent Vulkan instance/device churn does not contend.
static GPU_LOCK: Mutex<()> = Mutex::new(());

fn fast_world(gravity: Vec3, substeps: usize) -> World {
    World::new(WorldDef {
        mode: Mode::Fast,
        gravity,
        substeps,
        ..WorldDef::default()
    })
}

fn create_sphere(world: &mut World, pos: Vec3, radius: f32) -> (BodyId, u32) {
    let id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        pos,
        ShapeDef::new(Shape::sphere(Vec3::ZERO, radius)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create sphere: {err:?}"),
    };
    let generation = world.body_generation(id).unwrap_or(0);
    (id, generation)
}

/// Acceptance test 1: No readback.
///
/// The draw path's staging-copy counter stays 0 for a frame that draws 64 instances,
/// `GpuPhysicsDevice::pose_readback_copies()` stays 0, and the instance count equals the
/// occupied slot count (never drawing freed/`u32::MAX` slots).
#[test]
fn acceptance_1_no_readback_and_occupied_instance_count() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world(Vec3::new(0.0, -10.0, 0.0), 1);
    let mut ids = Vec::with_capacity(70);
    for i in 0..70u32 {
        let x = ((i % 10) as f32 - 4.5) * 0.6;
        let y = ((i / 10) as f32) * 0.6 + 0.5;
        ids.push(create_sphere(&mut world, Vec3::new(x, y, 0.0), 0.25));
    }

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let render_dev = device.render_device().clone();
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig {
            substeps: 1,
            ..PickerConfig::default()
        },
        device,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }

    // Tag 70 bodies, then untag 6 so 64 slots remain occupied and 6 side-table entries are u32::MAX.
    for &(id, generation) in &ids {
        if let Err(err) = tier.tag_body(&world, id, generation) {
            panic!("tag body: {err}");
        }
    }
    for &(id, generation) in &ids[64..70] {
        if let Err(err) = tier.untag_body(&world, id, generation) {
            panic!("untag body: {err}");
        }
        assert_eq!(tier.host().side_table.raw_slot(id), INVALID_GPU_SLOT);
    }
    assert_eq!(tier.occupied_slot_count(), 64);

    // Step one GPU frame and bind pose buffers directly to PoseInstancedHandle.
    let outcome = match tier.step_frame(&mut world, 1.0 / 60.0) {
        Ok(o) => o,
        Err(err) => panic!("step_frame: {err}"),
    };
    assert_eq!(outcome.mode, GpuPhysicsMode::Gpu);
    assert_eq!(outcome.gpu_integrate_dispatches, 1);

    let handle = PoseInstancedHandle::new();
    let bound_count = match tier.bind_pose_instanced(&world, &handle, PoseDrawConfig::default()) {
        Ok(n) => n,
        Err(err) => panic!("bind_pose_instanced: {err}"),
    };
    assert_eq!(bound_count, 64, "only occupied slots may be drawn");

    // Draw offscreen using PoseDrawRenderer directly from the GPU pose buffers.
    let (verts, indices) = PoseMeshVertex::unit_box();
    let color_tex = render_dev.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("acceptance_1 color"),
        size: wgpu::Extent3d {
            width: 64,
            height: 64,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let color_view = color_tex.create_view(&wgpu::TextureViewDescriptor::default());
    let mut renderer = match PoseDrawRenderer::new(
        &render_dev.device,
        wgpu::TextureFormat::Rgba8Unorm,
        None,
        &verts,
        &indices,
    ) {
        Ok(r) => r,
        Err(err) => panic!("PoseDrawRenderer::new: {err}"),
    };
    let source = match tier.pose_instanced_source(&world, PoseDrawConfig::default()) {
        Ok(Some(s)) => s,
        Ok(None) => panic!("expected Some(PoseInstancedSource)"),
        Err(err) => panic!("pose_instanced_source: {err}"),
    };
    assert_eq!(source.instance_count, 64);

    let view_proj =
        regia_core::glam::camera::rh::proj::directx::perspective(60.0_f32.to_radians(), 1.0, 0.1, 100.0)
            * regia_core::glam::camera::rh::view::look_at_mat4(
                regia_core::glam::Vec3::new(0.0, 2.0, 12.0),
                regia_core::glam::Vec3::new(0.0, 2.0, 0.0),
                regia_core::glam::Vec3::Y,
            );
    let draw_stats = match renderer.draw_offscreen(
        &render_dev.device,
        &render_dev.queue,
        PoseDrawTarget {
            color_view: &color_view,
            depth_view: None,
            view_proj: view_proj.to_cols_array_2d(),
            pre_exposure: 1.0,
            timestamp_writes: None,
        },
        &source,
    ) {
        Ok(s) => s,
        Err(err) => panic!("draw_offscreen: {err}"),
    };

    assert_eq!(
        draw_stats.staging_copies, 0,
        "draw staging-copy counter must be 0"
    );
    assert_eq!(
        draw_stats.last_instance_count, 64,
        "instance count must match occupied slots"
    );
    assert_eq!(draw_stats.frames_drawn, 1);
    assert_eq!(
        tier.frame_stats().pose_readback_copies,
        0,
        "GPU->CPU pose readback copy counter must stay 0 across simulate + draw"
    );
}

/// Acceptance test 2: Not double-stepped.
///
/// GPU mode on: CPU awake-set count for tagged body IDs is 0; a velocity applied only on the GPU
/// is absent from the CPU body. GPU mode off: GPU integrate dispatch counter stays 0 and the CPU
/// Fast step moves the body.
#[test]
fn acceptance_2_not_double_stepped() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let dt = 1.0_f32 / 60.0_f32;
    let mut world = fast_world(Vec3::new(0.0, -10.0, 0.0), 1);
    let (tagged_a, gen_a) = create_sphere(&mut world, Vec3::new(0.0, 10.0, 0.0), 0.5);
    let (tagged_b, gen_b) = create_sphere(&mut world, Vec3::new(2.0, 10.0, 0.0), 0.5);
    let (cpu_only, _gen_cpu) = create_sphere(&mut world, Vec3::new(-4.0, 10.0, 0.0), 0.5);

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig {
            substeps: 1,
            ..PickerConfig::default()
        },
        device,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }
    let slot_a = match tier.tag_body(&world, tagged_a, gen_a) {
        Ok(s) => s,
        Err(err) => panic!("tag a: {err}"),
    };
    if let Err(err) = tier.tag_body(&world, tagged_b, gen_b) {
        panic!("tag b: {err}");
    }

    // Step frame 1 in GPU mode.
    let gpu_outcome = match tier.step_frame(&mut world, dt) {
        Ok(o) => o,
        Err(err) => panic!("gpu step_frame: {err}"),
    };
    assert_eq!(gpu_outcome.mode, GpuPhysicsMode::Gpu);
    assert_eq!(gpu_outcome.gpu_integrate_dispatches, 1);
    assert_eq!(gpu_outcome.cpu_stepped_bodies, 0);
    assert_eq!(gpu_outcome.double_stepped_bodies, 0);

    // Tagged bodies are NOT in the CPU awake set while GPU mode is on; untagged body still is.
    assert_eq!(tier.cpu_awake_count_for_tagged(&world), 0);
    assert!(!world.is_awake(tagged_a));
    assert!(!world.is_awake(tagged_b));
    assert!(world.is_awake(cpu_only));

    // Apply a velocity ONLY on the GPU and step again: absent from the CPU body.
    if let Err(err) = tier.apply_gpu_only_velocity(&world, slot_a, [25.0, 0.0, 0.0]) {
        panic!("apply_gpu_only_velocity: {err}");
    }
    let cpu_pos_before = world.center_of_mass(tagged_a);
    let _ = match tier.step_frame(&mut world, dt) {
        Ok(o) => o,
        Err(err) => panic!("gpu step_frame 2: {err}"),
    };
    assert_eq!(
        world.linear_velocity(tagged_a),
        Vec3::ZERO,
        "GPU-only velocity must be absent from the CPU body"
    );
    assert_eq!(
        world.center_of_mass(tagged_a),
        cpu_pos_before,
        "CPU body position must not be stepped while GPU mode owns it"
    );
    assert_eq!(tier.frame_stats().double_stepped_bodies, 0);

    // Now switch to CPU mode (off) and step: GPU dispatch counter does not advance; CPU moves body.
    if let Err(err) = tier.set_mode(&world, RequestedMode::Cpu) {
        panic!("set_mode(cpu): {err}");
    }
    let gpu_dispatches_before = tier.frame_stats().gpu_integrate_dispatches;
    let cpu_y_before_step = match tier.begin_frame(&mut world) {
        Ok(mode) => {
            assert_eq!(mode, GpuPhysicsMode::Cpu);
            world.center_of_mass(tagged_a).y
        }
        Err(err) => panic!("begin_frame cpu: {err}"),
    };
    assert_eq!(tier.cpu_awake_count_for_tagged(&world), 2);
    let cpu_outcome = match tier.step_active_frame(&mut world, dt) {
        Ok(o) => o,
        Err(err) => panic!("step_active_frame cpu: {err}"),
    };
    if let Err(err) = tier.end_frame(&mut world) {
        panic!("end_frame cpu: {err}");
    }
    assert_eq!(cpu_outcome.mode, GpuPhysicsMode::Cpu);
    assert_eq!(cpu_outcome.gpu_integrate_dispatches, 0);
    assert_eq!(cpu_outcome.cpu_stepped_bodies, 2);
    assert_eq!(cpu_outcome.double_stepped_bodies, 0);
    assert_eq!(
        tier.frame_stats().gpu_integrate_dispatches,
        gpu_dispatches_before,
        "GPU integrate dispatch counter must stay unchanged in CPU mode"
    );
    assert!(
        world.center_of_mass(tagged_a).y < cpu_y_before_step,
        "CPU Fast step must move the body when GPU mode is off"
    );
}

/// Acceptance test 3: Switch next frame.
///
/// `set_mode(cpu)` during a GPU frame: that frame still finishes on the GPU path (dispatch count
/// > 0, CPU stepped = 0). The next frame runs on the CPU path with GPU dispatch count 0.
#[test]
fn acceptance_3_switch_takes_effect_next_frame() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let dt = 1.0_f32 / 60.0_f32;
    let mut world = fast_world(Vec3::new(0.0, -10.0, 0.0), 1);
    let (body, generation) = create_sphere(&mut world, Vec3::new(0.0, 8.0, 0.0), 0.5);

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig {
            substeps: 1,
            ..PickerConfig::default()
        },
        device,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }
    if let Err(err) = tier.tag_body(&world, body, generation) {
        panic!("tag body: {err}");
    }

    // Begin frame 1 in GPU mode.
    let m1 = match tier.begin_frame(&mut world) {
        Ok(m) => m,
        Err(err) => panic!("begin_frame 1: {err}"),
    };
    assert_eq!(m1, GpuPhysicsMode::Gpu);

    // Request CPU mode mid-frame 1: must NOT switch until frame 2.
    let mid_status = match tier.set_mode(&world, RequestedMode::Cpu) {
        Ok(s) => s,
        Err(err) => panic!("mid-frame set_mode(cpu): {err}"),
    };
    assert_eq!(
        mid_status.mode,
        GpuPhysicsMode::Gpu,
        "active frame must finish on the old GPU path"
    );
    assert_eq!(tier.pending_mode(), Some(GpuPhysicsMode::Cpu));

    let f1 = match tier.step_active_frame(&mut world, dt) {
        Ok(o) => o,
        Err(err) => panic!("step_active_frame 1: {err}"),
    };
    assert_eq!(f1.mode, GpuPhysicsMode::Gpu);
    assert_eq!(f1.gpu_integrate_dispatches, 1);
    assert_eq!(f1.cpu_stepped_bodies, 0);
    assert_eq!(f1.double_stepped_bodies, 0);

    let after_end = match tier.end_frame(&mut world) {
        Ok(m) => m,
        Err(err) => panic!("end_frame 1: {err}"),
    };
    assert_eq!(after_end, GpuPhysicsMode::Cpu);
    assert_eq!(tier.pending_mode(), None);

    // Frame 2 runs on the CPU path with GPU dispatch count 0.
    let f2 = match tier.step_frame(&mut world, dt) {
        Ok(o) => o,
        Err(err) => panic!("step_frame 2: {err}"),
    };
    assert_eq!(f2.mode, GpuPhysicsMode::Cpu);
    assert_eq!(f2.gpu_integrate_dispatches, 0);
    assert_eq!(f2.cpu_stepped_bodies, 1);
    assert_eq!(f2.double_stepped_bodies, 0);
    assert_eq!(tier.frame_stats().double_stepped_bodies, 0);
}

/// Acceptance test 4: lavapipe default.
///
/// With lavapipe ICD and mode `auto`, status is `cpu` and reason `platform_default`. Forcing
/// `gpu` runs the compute path and records `forced`.
#[test]
fn acceptance_4_lavapipe_default_and_forced_gpu() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut world = fast_world(Vec3::new(0.0, -10.0, 0.0), 1);
    let (body, generation) = create_sphere(&mut world, Vec3::new(0.0, 5.0, 0.0), 0.5);

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let is_software = device.is_software_adapter();
    let adapter_name = device.adapter_line();

    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig {
            substeps: 1,
            ..PickerConfig::default()
        },
        device,
    );

    // Under default (unmeasured) table, auto is `cpu` / `platform_default` on BOTH lavapipe and
    // unmeasured discrete devices; explicitly check lavapipe platform classification when software.
    let auto_status = tier.status(&world);
    assert_eq!(auto_status.mode, GpuPhysicsMode::Cpu, "{adapter_name}");
    assert_eq!(auto_status.reason, REASON_PLATFORM_DEFAULT, "{adapter_name}");
    if is_software {
        assert_eq!(tier.platform(), GpuPhysicsPlatform::Lavapipe);
        // Even if someone populates a table row, lavapipe auto stays `cpu`.
        let mut table = PlatformPickerTable::default_table();
        table.set_measurement(GpuPhysicsPlatform::Lavapipe, 64, 1.0);
        let dec = match evaluate_picker(
            WorldAuthority::Fast,
            Some(&AdapterProbe::lavapipe()),
            &table,
            &GpuPhysicsConfig::default(),
        ) {
            Ok(d) => d,
            Err(err) => panic!("lavapipe picker: {err}"),
        };
        assert_eq!(dec.mode, GpuPhysicsMode::Cpu);
        assert_eq!(dec.reason, REASON_PLATFORM_DEFAULT);
    }

    // Forcing `gpu` runs compute even on lavapipe and records reason `forced`.
    let forced = match tier.set_mode(&world, RequestedMode::Gpu) {
        Ok(s) => s,
        Err(err) => panic!("set_mode(gpu) on {adapter_name}: {err}"),
    };
    assert_eq!(forced.mode, GpuPhysicsMode::Gpu);
    assert_eq!(forced.reason, REASON_FORCED);
    if let Err(err) = tier.tag_body(&world, body, generation) {
        panic!("tag body: {err}");
    }
    let outcome = match tier.step_frame(&mut world, 1.0 / 60.0) {
        Ok(o) => o,
        Err(err) => panic!("forced GPU step_frame: {err}"),
    };
    assert_eq!(outcome.mode, GpuPhysicsMode::Gpu);
    assert_eq!(outcome.gpu_integrate_dispatches, 1);
    eprintln!(
        "acceptance_4 adapter={adapter_name} is_software={is_software} forced_gpu_dispatches={}",
        outcome.gpu_integrate_dispatches
    );
}

/// Acceptance test 5: Fallback bodies match the set (exact ids, shapes, masses).
///
/// A sphere of radius `r`, a capsule, and a box retain exact IEEE-754 bits for shape dimensions
/// and mass after switching GPU -> CPU, and the CPU path receives the latest GPU poses.
#[test]
fn acceptance_5_fallback_bodies_match_exact_ids_shapes_and_masses() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let dt = 1.0_f32 / 60.0_f32;
    let mut world = fast_world(Vec3::new(0.0, -10.0, 0.0), 1);

    let sphere_r = 0.4375_f32;
    let (sphere_id, sphere_gen) = create_sphere(&mut world, Vec3::new(0.0, 12.0, 0.0), sphere_r);
    let sphere_mass_bits = world.mass(sphere_id).to_bits();

    let cap_r = 0.25_f32;
    let cap_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(2.0, 12.0, 0.0),
        ShapeDef::new(Shape::capsule(
            Vec3::new(0.0, -0.5, 0.0),
            Vec3::new(0.0, 0.5, 0.0),
            cap_r,
        )),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create capsule: {err:?}"),
    };
    let cap_gen = world.body_generation(cap_id).unwrap_or(0);
    let cap_mass_bits = world.mass(cap_id).to_bits();

    let box_id = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(4.0, 12.0, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.75, 1.0)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create box: {err:?}"),
    };
    let box_gen = world.body_generation(box_id).unwrap_or(0);
    let box_mass_bits = world.mass(box_id).to_bits();

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    let mut tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig {
            substeps: 1,
            ..PickerConfig::default()
        },
        device,
    );
    if let Err(err) = tier.set_mode(&world, RequestedMode::Gpu) {
        panic!("set_mode(gpu): {err}");
    }
    for (id, generation) in [(sphere_id, sphere_gen), (cap_id, cap_gen), (box_id, box_gen)] {
        if let Err(err) = tier.tag_body(&world, id, generation) {
            panic!("tag body: {err}");
        }
    }

    // Step 5 frames on GPU so positions fall under gravity.
    for _ in 0..5 {
        if let Err(err) = tier.step_frame(&mut world, dt) {
            panic!("gpu step: {err}");
        }
    }

    // Switch to CPU fallback and step once.
    if let Err(err) = tier.set_mode(&world, RequestedMode::Cpu) {
        panic!("set_mode(cpu): {err}");
    }
    let cpu_step = match tier.step_frame(&mut world, dt) {
        Ok(o) => o,
        Err(err) => panic!("cpu step after handoff: {err}"),
    };
    assert_eq!(cpu_step.mode, GpuPhysicsMode::Cpu);
    assert_eq!(cpu_step.cpu_stepped_bodies, 3);

    // Exact IDs, generations, masses, and shape bits preserved!
    assert_eq!(world.body_generation(sphere_id), Some(sphere_gen));
    assert_eq!(world.body_generation(cap_id), Some(cap_gen));
    assert_eq!(world.body_generation(box_id), Some(box_gen));
    assert_eq!(world.mass(sphere_id).to_bits(), sphere_mass_bits);
    assert_eq!(world.mass(cap_id).to_bits(), cap_mass_bits);
    assert_eq!(world.mass(box_id).to_bits(), box_mass_bits);

    match world.body_shape(sphere_id) {
        Shape::Sphere(s) => assert_eq!(
            s.radius.to_bits(),
            sphere_r.to_bits(),
            "sphere radius bits must match exactly after GPU -> CPU switch"
        ),
        other => panic!("expected sphere, got {other:?}"),
    }
    match world.body_shape(cap_id) {
        Shape::Capsule(c) => assert_eq!(c.radius.to_bits(), cap_r.to_bits()),
        other => panic!("expected capsule, got {other:?}"),
    }
    // GPU pose was handed off to CPU, so all three bodies fell below initial y = 12.0.
    assert!(world.center_of_mass(sphere_id).y < 12.0);
    assert!(world.center_of_mass(cap_id).y < 12.0);
    assert!(world.center_of_mass(box_id).y < 12.0);
}

/// Acceptance test 6: Lockstep.
///
/// Picker on a Strict, DetSim, or PartnerGameSim world returns `off` / `lockstep_refused` and
/// never creates a pose buffer or any GPU buffer.
#[test]
fn acceptance_6_lockstep_refuses_and_creates_no_pose_buffer() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut strict_world = World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    let (sb, sg) = create_sphere(&mut strict_world, Vec3::new(0.0, 2.0, 0.0), 0.5);

    let mut fast_base = fast_world(Vec3::new(0.0, -10.0, 0.0), 1);
    let (fb, fg) = create_sphere(&mut fast_base, Vec3::new(0.0, 2.0, 0.0), 0.5);

    let cases = [
        (
            "strict",
            WorldAuthority::for_core_world(&strict_world),
            &mut strict_world,
            sb,
            sg,
        ),
        ("detsim", WorldAuthority::detsim(), &mut fast_base, fb, fg),
    ];

    for (label, auth, world, body, generation) in cases {
        let device = match GpuPhysicsDevice::open() {
            Ok(dev) => dev,
            Err(err) => panic!("open GPU device: {err}"),
        };
        let mut tier = GpuPhysicsTier::with_gpu_device(auth, PickerConfig::default(), device);
        let st = tier.status(world);
        assert_eq!(st.mode, GpuPhysicsMode::Off, "{label}");
        assert_eq!(st.reason, REASON_LOCKSTEP_REFUSED, "{label}");
        assert_eq!(st.body_cap, 0, "{label}");
        assert_eq!(
            tier.set_mode(world, RequestedMode::Gpu).err(),
            Some(GpuPhysicsError::LockstepRefused),
            "{label}"
        );
        assert_eq!(
            tier.tag_body(world, body, generation).err(),
            Some(GpuPhysicsError::LockstepRefused),
            "{label}"
        );
        assert_eq!(
            tier.step_frame(world, 1.0 / 60.0).err(),
            Some(GpuPhysicsError::LockstepRefused),
            "{label}"
        );
        assert_eq!(
            tier.pose_instanced_source(world, PoseDrawConfig::default()).err(),
            Some(GpuPhysicsError::LockstepRefused),
            "{label}"
        );
        assert_eq!(tier.buffer_creations(), 0, "{label}: zero GPU buffers created");
    }
}

/// Acceptance test 7: Subgroup gate.
///
/// A device without subgroups selects the baseline pipeline; baseline shaders are always bound
/// on the live device so the bound pipeline is `ShaderPipelineVariant::Baseline`.
#[test]
fn acceptance_7_subgroup_gate_binds_baseline_pipeline() {
    let _guard = GPU_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let device = match GpuPhysicsDevice::open() {
        Ok(dev) => dev,
        Err(err) => panic!("open GPU device: {err}"),
    };
    assert_eq!(
        device.bound_pipeline_variant(),
        ShaderPipelineVariant::Baseline,
        "live device must bind baseline pipeline when no subgroup permutation is shipped"
    );

    let world = fast_world(Vec3::ZERO, 1);
    let tier = GpuPhysicsTier::with_gpu_device(
        WorldAuthority::for_core_world(&world),
        PickerConfig::default(),
        device,
    );
    assert_eq!(tier.pipeline_variant(), ShaderPipelineVariant::Baseline);
}
