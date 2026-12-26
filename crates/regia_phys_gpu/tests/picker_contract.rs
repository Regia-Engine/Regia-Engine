// SPDX-License-Identifier: MPL-2.0
//! Feature-independent platform picker, config override, subgroup gate, and CPU fallback contract
//! tests for `regia_phys_gpu` (spec 146 § 1, § 7, § 8; ADR-15690, ADR-15780).
//!
//! Runs even when `experimental_gpu_physics` is off. No wall-clock assertions, no sleeps.

use regia_phys_core::linalg::Vec3;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::picker::{
    AdapterProbe, GpuPhysicsConfig, GpuPhysicsPlatform, PlatformPickerTable, ShaderPipelineVariant,
    classify_platform, evaluate_picker,
};
use regia_phys_gpu::{
    GpuPhysicsError, GpuPhysicsMode, GpuPhysicsTier, REASON_COMPUTE_UNAVAILABLE, REASON_FORCED,
    REASON_LOCKSTEP_REFUSED, REASON_OVER_BUDGET, REASON_PLATFORM_DEFAULT, RequestedMode, WorldAuthority,
};

#[test]
fn picker_classifies_every_shipping_platform_distinctly() {
    assert_eq!(
        classify_platform(&AdapterProbe::rtx_5080_linux()),
        GpuPhysicsPlatform::LinuxDiscrete
    );
    assert_eq!(
        classify_platform(&AdapterProbe::windows_discrete()),
        GpuPhysicsPlatform::WindowsDiscrete
    );
    assert_eq!(
        classify_platform(&AdapterProbe::steam_deck()),
        GpuPhysicsPlatform::SteamDeck
    );
    assert_eq!(
        classify_platform(&AdapterProbe::macos_metal()),
        GpuPhysicsPlatform::MacOsMetal
    );
    assert_eq!(
        classify_platform(&AdapterProbe::ios_metal()),
        GpuPhysicsPlatform::IosMetal
    );
    assert_eq!(
        classify_platform(&AdapterProbe::android_mali()),
        GpuPhysicsPlatform::AndroidMali
    );
    assert_eq!(
        classify_platform(&AdapterProbe::android_adreno()),
        GpuPhysicsPlatform::AndroidAdreno
    );
    assert_eq!(
        classify_platform(&AdapterProbe::lavapipe()),
        GpuPhysicsPlatform::Lavapipe
    );
}

#[test]
fn picker_default_table_starts_on_cpu_until_measured_and_never_inherits_mali_onto_adreno() {
    let mut table = PlatformPickerTable::default_table();
    let cfg = GpuPhysicsConfig::default();

    // Unmeasured platforms default to CPU with reason `platform_default`.
    for probe in [
        AdapterProbe::rtx_5080_linux(),
        AdapterProbe::windows_discrete(),
        AdapterProbe::steam_deck(),
        AdapterProbe::macos_metal(),
        AdapterProbe::ios_metal(),
        AdapterProbe::android_mali(),
        AdapterProbe::android_adreno(),
        AdapterProbe::lavapipe(),
    ] {
        let decision = match evaluate_picker(WorldAuthority::Fast, Some(&probe), &table, &cfg) {
            Ok(d) => d,
            Err(err) => panic!("auto decision must not error on {:?}: {err}", probe.adapter_name),
        };
        assert_eq!(decision.mode, GpuPhysicsMode::Cpu, "{}", probe.adapter_name);
        assert_eq!(decision.reason, REASON_PLATFORM_DEFAULT, "{}", probe.adapter_name);
    }

    // Recording a passing Mali measurement flips Mali to GPU, NEVER Adreno.
    table.set_measurement(GpuPhysicsPlatform::AndroidMali, 2_000, 28.0);
    let mali_dec = match evaluate_picker(
        WorldAuthority::Fast,
        Some(&AdapterProbe::android_mali()),
        &table,
        &cfg,
    ) {
        Ok(d) => d,
        Err(err) => panic!("mali decision failed: {err}"),
    };
    assert_eq!(mali_dec.mode, GpuPhysicsMode::Gpu);
    assert_eq!(mali_dec.reason, REASON_PLATFORM_DEFAULT);
    assert_eq!(mali_dec.picker_config.substeps, 1);
    assert_eq!(mali_dec.picker_config.max_gs_colors, 8);

    let adreno_dec = match evaluate_picker(
        WorldAuthority::Fast,
        Some(&AdapterProbe::android_adreno()),
        &table,
        &cfg,
    ) {
        Ok(d) => d,
        Err(err) => panic!("adreno decision failed: {err}"),
    };
    assert_eq!(
        adreno_dec.mode,
        GpuPhysicsMode::Cpu,
        "Adreno must never inherit Mali's measured row"
    );
    assert_eq!(adreno_dec.reason, REASON_PLATFORM_DEFAULT);

    // Clearing Mali's measurement returns Mali to CPU.
    table.clear_measurement(GpuPhysicsPlatform::AndroidMali);
    let mali_cleared = match evaluate_picker(
        WorldAuthority::Fast,
        Some(&AdapterProbe::android_mali()),
        &table,
        &cfg,
    ) {
        Ok(d) => d,
        Err(err) => panic!("mali cleared decision failed: {err}"),
    };
    assert_eq!(mali_cleared.mode, GpuPhysicsMode::Cpu);
    assert_eq!(mali_cleared.reason, REASON_PLATFORM_DEFAULT);

    // Over-budget measurement selects CPU with reason `over_budget`.
    table.set_measurement(GpuPhysicsPlatform::AndroidAdreno, 2_000, 42.5);
    let adreno_slow = match evaluate_picker(
        WorldAuthority::Fast,
        Some(&AdapterProbe::android_adreno()),
        &table,
        &cfg,
    ) {
        Ok(d) => d,
        Err(err) => panic!("adreno over-budget decision failed: {err}"),
    };
    assert_eq!(adreno_slow.mode, GpuPhysicsMode::Cpu);
    assert_eq!(adreno_slow.reason, REASON_OVER_BUDGET);
}

#[test]
fn picker_config_overrides_and_compute_unavailable_refusal() {
    let mut table = PlatformPickerTable::default_table();
    table.set_measurement(GpuPhysicsPlatform::LinuxDiscrete, 100_000, 11.2);
    let discrete = AdapterProbe::rtx_5080_linux();

    // Auto picks GPU when measured under 16.6 ms.
    let auto_dec = match evaluate_picker(
        WorldAuthority::Fast,
        Some(&discrete),
        &table,
        &GpuPhysicsConfig::default(),
    ) {
        Ok(d) => d,
        Err(err) => panic!("auto discrete failed: {err}"),
    };
    assert_eq!(auto_dec.mode, GpuPhysicsMode::Gpu);
    assert_eq!(auto_dec.reason, REASON_PLATFORM_DEFAULT);

    // Config forcing CPU overrides a passing GPU row.
    let force_cpu = GpuPhysicsConfig {
        mode: RequestedMode::Cpu,
        body_cap_override: Some(4_096),
        substeps_override: Some(1),
        max_gs_colors_override: Some(16),
        ..GpuPhysicsConfig::default()
    };
    let cpu_dec = match evaluate_picker(WorldAuthority::Fast, Some(&discrete), &table, &force_cpu) {
        Ok(d) => d,
        Err(err) => panic!("forced cpu failed: {err}"),
    };
    assert_eq!(cpu_dec.mode, GpuPhysicsMode::Cpu);
    assert_eq!(cpu_dec.reason, REASON_FORCED);
    assert_eq!(cpu_dec.picker_config.body_cap, 4_096);
    assert_eq!(cpu_dec.picker_config.substeps, 1);
    assert_eq!(cpu_dec.picker_config.max_gs_colors, 16);

    // Config forcing GPU on a no-compute device returns `compute_unavailable`.
    let force_gpu = GpuPhysicsConfig {
        mode: RequestedMode::Gpu,
        ..GpuPhysicsConfig::default()
    };
    let no_compute = AdapterProbe::no_compute();
    assert_eq!(
        evaluate_picker(WorldAuthority::Fast, Some(&no_compute), &table, &force_gpu).err(),
        Some(GpuPhysicsError::ComputeUnavailable)
    );
    let auto_no_compute = match evaluate_picker(
        WorldAuthority::Fast,
        Some(&no_compute),
        &table,
        &GpuPhysicsConfig::default(),
    ) {
        Ok(d) => d,
        Err(err) => panic!("auto no_compute failed: {err}"),
    };
    assert_eq!(auto_no_compute.mode, GpuPhysicsMode::Cpu);
    assert_eq!(auto_no_compute.reason, REASON_COMPUTE_UNAVAILABLE);

    // Lockstep always refuses forced GPU and reports off / lockstep_refused on auto.
    for auth in [
        WorldAuthority::Strict,
        WorldAuthority::DetSim,
        WorldAuthority::PartnerGameSim,
    ] {
        let auto_lock = match evaluate_picker(auth, Some(&discrete), &table, &GpuPhysicsConfig::default()) {
            Ok(d) => d,
            Err(err) => panic!("auto lockstep failed: {err}"),
        };
        assert_eq!(auto_lock.mode, GpuPhysicsMode::Off);
        assert_eq!(auto_lock.reason, REASON_LOCKSTEP_REFUSED);
        assert_eq!(auto_lock.picker_config.body_cap, 0);
        assert_eq!(
            evaluate_picker(auth, Some(&discrete), &table, &force_gpu).err(),
            Some(GpuPhysicsError::LockstepRefused)
        );
    }
}

#[test]
fn subgroup_gate_selects_baseline_when_missing_or_on_mobile_metal_ios() {
    let table = PlatformPickerTable::default_table();
    let cfg = GpuPhysicsConfig::default();

    // Without subgroups, every device selects Baseline and is not eligible for subgroup fast path.
    let mut no_subgroups = AdapterProbe::rtx_5080_linux();
    no_subgroups.has_subgroups = false;
    let dec = match evaluate_picker(WorldAuthority::Fast, Some(&no_subgroups), &table, &cfg) {
        Ok(d) => d,
        Err(err) => panic!("no subgroups: {err}"),
    };
    assert_eq!(dec.pipeline_variant, ShaderPipelineVariant::Baseline);
    assert!(!dec.subgroup_fast_path_eligible);

    // Even if Mali, Adreno, Metal, iOS, or lavapipe advertise subgroups, baseline is required.
    for mut probe in [
        AdapterProbe::android_mali(),
        AdapterProbe::android_adreno(),
        AdapterProbe::macos_metal(),
        AdapterProbe::ios_metal(),
        AdapterProbe::lavapipe(),
    ] {
        probe.has_subgroups = true;
        let dec = match evaluate_picker(WorldAuthority::Fast, Some(&probe), &table, &cfg) {
            Ok(d) => d,
            Err(err) => panic!("mobile/metal/lavapipe subgroup gate: {err}"),
        };
        assert_eq!(
            dec.pipeline_variant,
            ShaderPipelineVariant::Baseline,
            "{} must run baseline pipeline",
            probe.adapter_name
        );
        assert!(
            !dec.subgroup_fast_path_eligible,
            "{} must not select subgroup fast path",
            probe.adapter_name
        );
    }

    // Discrete GPU with subgroups advertised: eligible for optional subgroup fast path,
    // while bound pipeline remains Baseline because no subgroup shader permutation is shipped.
    let mut discrete_sg = AdapterProbe::rtx_5080_linux();
    discrete_sg.has_subgroups = true;
    let dec = match evaluate_picker(WorldAuthority::Fast, Some(&discrete_sg), &table, &cfg) {
        Ok(d) => d,
        Err(err) => panic!("discrete subgroup probe: {err}"),
    };
    assert!(dec.subgroup_fast_path_eligible);
    assert_eq!(dec.pipeline_variant, ShaderPipelineVariant::Baseline);
}

#[test]
fn cpu_fallback_steps_bodies_without_gpu_feature_and_preserves_exact_shapes() {
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        gravity: Vec3::new(0.0, -10.0, 0.0),
        substeps: 1,
        ..WorldDef::default()
    });
    let radius = 0.375_f32;
    let body = match world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(1.0, 5.0, -2.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, radius)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create sphere: {err:?}"),
    };
    let generation = world.body_generation(body).unwrap_or(0);
    let mass_bits = world.mass(body).to_bits();

    let mut tier = GpuPhysicsTier::with_config_no_compute(
        WorldAuthority::for_core_world(&world),
        PlatformPickerTable::default_table(),
        GpuPhysicsConfig::default(),
        None,
    );
    let slot = match tier.tag_body(&world, body, generation) {
        Ok(s) => s,
        Err(err) => panic!("tag body: {err}"),
    };
    assert_eq!(slot, 0);

    let y_before = world.center_of_mass(body).y;
    let outcome = match tier.step_frame(&mut world, 1.0 / 60.0) {
        Ok(o) => o,
        Err(err) => panic!("step_frame CPU fallback: {err}"),
    };
    assert_eq!(outcome.mode, GpuPhysicsMode::Cpu);
    assert_eq!(outcome.gpu_integrate_dispatches, 0);
    assert_eq!(outcome.cpu_stepped_bodies, 1);
    assert_eq!(outcome.double_stepped_bodies, 0);
    assert!(
        world.center_of_mass(body).y < y_before,
        "CPU Fast step moved body"
    );
    assert_eq!(world.mass(body).to_bits(), mass_bits);
    match world.body_shape(body) {
        Shape::Sphere(s) => assert_eq!(s.radius.to_bits(), radius.to_bits()),
        other => panic!("expected sphere, got {other:?}"),
    }
}
