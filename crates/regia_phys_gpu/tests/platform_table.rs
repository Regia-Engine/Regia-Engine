// SPDX-License-Identifier: MPL-2.0
//! Per-device measurement table tests for the tier-1 GPU physics picker (spec 146 § 7.1, § 9;
//! ADR-16948).
//!
//! Every frame time in this file is invented test data. The tests check how the picker reads the
//! table, never how fast a device is.

use regia_phys_core::{Mode, World, WorldDef};
use regia_phys_gpu::picker::{
    ALL_PLATFORMS, AdapterProbe, DeviceMeasurement, GpuPhysicsConfig, GpuPhysicsPlatform, MEASURED_DEVICES,
    PickerDecision, PlatformPickerTable, ShaderPipelineVariant, evaluate_picker,
};
use regia_phys_gpu::{
    GpuPhysicsError, GpuPhysicsMode, GpuPhysicsTier, REASON_COMPUTE_UNAVAILABLE, REASON_FORCED,
    REASON_OVER_BUDGET, REASON_PLATFORM_DEFAULT, RequestedMode, WorldAuthority,
};

fn auto() -> GpuPhysicsConfig {
    GpuPhysicsConfig::default()
}

fn decide(probe: &AdapterProbe, table: &PlatformPickerTable, config: &GpuPhysicsConfig) -> PickerDecision {
    match evaluate_picker(WorldAuthority::Fast, Some(probe), table, config) {
        Ok(d) => d,
        Err(err) => panic!("picker failed on {}: {err}", probe.adapter_name),
    }
}

fn measured(
    platform: GpuPhysicsPlatform,
    adapter: &str,
    body_count: u32,
    frame_ms: f32,
) -> DeviceMeasurement {
    let row = PlatformPickerTable::default_table().row(platform);
    DeviceMeasurement {
        platform,
        adapter: adapter.to_string().into(),
        driver: "test driver".into(),
        body_count,
        frame_ms,
        substeps: row.substeps,
        max_gs_colors: row.max_gs_colors,
        pipeline: ShaderPipelineVariant::Baseline,
        revision: "test".into(),
    }
}

fn table_with(rows: impl IntoIterator<Item = DeviceMeasurement>) -> PlatformPickerTable {
    let mut table = PlatformPickerTable::default_table();
    for row in rows {
        table.record_device(row);
    }
    table
}

#[test]
fn gpu_physics_picker_rows_carry_the_spec_bars() {
    let table = PlatformPickerTable::default_table();
    let expected = [
        (GpuPhysicsPlatform::LinuxDiscrete, 100_000, 16.6, 2, 32, 2_000),
        (GpuPhysicsPlatform::WindowsDiscrete, 100_000, 16.6, 2, 32, 2_000),
        (GpuPhysicsPlatform::SteamDeck, 8_000, 16.6, 2, 32, 8_000),
        (GpuPhysicsPlatform::MacOsMetal, 100_000, 16.6, 2, 32, 2_000),
        (GpuPhysicsPlatform::IosMetal, 2_000, 33.3, 1, 8, 2_000),
        (GpuPhysicsPlatform::AndroidMali, 2_000, 33.3, 1, 8, 2_000),
        (GpuPhysicsPlatform::AndroidAdreno, 2_000, 33.3, 1, 8, 2_000),
    ];
    for (platform, bodies, budget_ms, substeps, colors, min_bodies) in expected {
        let row = table.row(platform);
        assert_eq!(row.body_cap, bodies, "{}", platform.as_str());
        assert!(
            (row.frame_budget_ms - budget_ms).abs() < 1.0e-6,
            "{}",
            platform.as_str()
        );
        assert_eq!(row.substeps, substeps, "{}", platform.as_str());
        assert_eq!(row.max_gs_colors, colors, "{}", platform.as_str());
        assert_eq!(row.min_bodies, min_bodies, "{}", platform.as_str());
    }
    // A platform without a recorded measurement never carries an estimated time.
    for platform in ALL_PLATFORMS {
        let row = table.row(platform);
        assert_eq!(row.default_mode, GpuPhysicsMode::Cpu, "{}", platform.as_str());
        assert_eq!(row.measured_frame_ms, None, "{}", platform.as_str());
    }
}

#[test]
fn gpu_physics_picker_compiled_measurements_are_complete() {
    let table = PlatformPickerTable::default_table();
    assert_eq!(table.devices(), MEASURED_DEVICES);
    for m in MEASURED_DEVICES {
        assert!(!m.adapter.is_empty() && !m.driver.is_empty(), "{m:?}");
        assert!(!m.revision.is_empty() && m.body_count > 0, "{m:?}");
        assert!(m.frame_ms.is_finite() && m.frame_ms > 0.0, "{m:?}");
        assert_eq!(m.pipeline, ShaderPipelineVariant::Baseline, "{m:?}");
        assert!(
            !matches!(
                m.platform,
                GpuPhysicsPlatform::Lavapipe | GpuPhysicsPlatform::Unknown
            ),
            "{m:?}"
        );
    }
}

#[test]
fn gpu_physics_picker_measured_device_selects_gpu_and_its_removal_selects_cpu() {
    let probe = AdapterProbe::android_mali();
    let mut table = PlatformPickerTable::default_table();
    table.clear_measurement(GpuPhysicsPlatform::AndroidMali);
    assert_eq!(decide(&probe, &table, &auto()).mode, GpuPhysicsMode::Cpu);

    table.record_device(measured(
        GpuPhysicsPlatform::AndroidMali,
        &probe.adapter_name,
        2_000,
        33.3,
    ));
    let on = decide(&probe, &table, &auto());
    assert_eq!(on.mode, GpuPhysicsMode::Gpu);
    assert_eq!(on.reason, REASON_PLATFORM_DEFAULT);
    assert_eq!(on.picker_config.body_cap, 2_000);
    assert_eq!(on.pipeline_variant, ShaderPipelineVariant::Baseline);
    assert_eq!(
        decide(&AdapterProbe::android_adreno(), &table, &auto()).mode,
        GpuPhysicsMode::Cpu
    );

    table.clear_measurement(GpuPhysicsPlatform::AndroidMali);
    let off = decide(&probe, &table, &auto());
    assert_eq!(off.mode, GpuPhysicsMode::Cpu);
    assert_eq!(off.reason, REASON_PLATFORM_DEFAULT);
}

#[test]
fn gpu_physics_picker_unknown_device_stays_on_cpu() {
    // A different model in the same family does not read a measured neighbor's row.
    let table = table_with([measured(
        GpuPhysicsPlatform::LinuxDiscrete,
        "NVIDIA GeForce RTX 5080",
        50_000,
        4.0,
    )]);
    let mut laptop = AdapterProbe::rtx_5080_linux();
    laptop.adapter_name = "NVIDIA GeForce RTX 5080 Laptop GPU".to_string();
    let dec = decide(&laptop, &table, &auto());
    assert_eq!(dec.mode, GpuPhysicsMode::Cpu);
    assert_eq!(dec.reason, REASON_PLATFORM_DEFAULT);

    // Letter case is the one difference that still counts as the same adapter.
    let mut same = AdapterProbe::rtx_5080_linux();
    same.adapter_name = "nvidia geforce rtx 5080".to_string();
    assert_eq!(decide(&same, &table, &auto()).mode, GpuPhysicsMode::Gpu);

    // An adapter outside every platform row stays on the CPU whatever the table holds.
    let mut unclassified = AdapterProbe::rtx_5080_linux();
    unclassified.device_type = regia_phys_gpu::picker::AdapterDeviceType::IntegratedGpu;
    let mut unknown_table = table_with([measured(
        GpuPhysicsPlatform::Unknown,
        &unclassified.adapter_name,
        100_000,
        1.0,
    )]);
    unknown_table.set_measurement(GpuPhysicsPlatform::Unknown, 100_000, 1.0);
    let dec = decide(&unclassified, &unknown_table, &auto());
    assert_eq!(dec.platform, GpuPhysicsPlatform::Unknown);
    assert_eq!(dec.mode, GpuPhysicsMode::Cpu);
    assert_eq!(dec.reason, REASON_PLATFORM_DEFAULT);
}

#[test]
fn gpu_physics_picker_missed_bar_lowers_the_default_count() {
    let probe = AdapterProbe::macos_metal();
    let name = probe.adapter_name.clone();
    // The bar count misses the budget; a smaller measured count holds it.
    let table = table_with([
        measured(GpuPhysicsPlatform::MacOsMetal, &name, 100_000, 40.0),
        measured(GpuPhysicsPlatform::MacOsMetal, &name, 10_000, 5.0),
        measured(GpuPhysicsPlatform::MacOsMetal, &name, 4_000, 2.0),
    ]);
    let dec = decide(&probe, &table, &auto());
    assert_eq!(dec.mode, GpuPhysicsMode::Gpu);
    assert_eq!(dec.picker_config.body_cap, 10_000);

    // An override may lower the automatic count but not raise it past the measured one.
    for (requested, granted) in [(3_000, 3_000), (50_000, 10_000)] {
        let cfg = GpuPhysicsConfig {
            body_cap_override: Some(requested),
            ..auto()
        };
        assert_eq!(decide(&probe, &table, &cfg).picker_config.body_cap, granted);
    }

    // No measured count holds the budget.
    let slow = table_with([measured(GpuPhysicsPlatform::MacOsMetal, &name, 100_000, 40.0)]);
    let dec = decide(&probe, &slow, &auto());
    assert_eq!(dec.mode, GpuPhysicsMode::Cpu);
    assert_eq!(dec.reason, REASON_OVER_BUDGET);
}

#[test]
fn gpu_physics_picker_count_below_the_platform_floor_stays_on_cpu() {
    // The handheld row needs its whole bar, so a lower measured count is not enough.
    let probe = AdapterProbe::steam_deck();
    let name = probe.adapter_name.clone();
    let short = table_with([measured(GpuPhysicsPlatform::SteamDeck, &name, 4_000, 9.0)]);
    let dec = decide(&probe, &short, &auto());
    assert_eq!(dec.mode, GpuPhysicsMode::Cpu);
    assert_eq!(dec.reason, REASON_OVER_BUDGET);

    let full = table_with([measured(GpuPhysicsPlatform::SteamDeck, &name, 8_000, 16.0)]);
    let dec = decide(&probe, &full, &auto());
    assert_eq!(dec.mode, GpuPhysicsMode::Gpu);
    assert_eq!(dec.picker_config.body_cap, 8_000);
}

#[test]
fn gpu_physics_picker_low_memory_lowers_the_count_then_falls_back_to_cpu() {
    let mut probe = AdapterProbe::rtx_5080_linux();
    let table = table_with([measured(
        GpuPhysicsPlatform::LinuxDiscrete,
        &probe.adapter_name,
        100_000,
        5.0,
    )]);

    // The contact buffer needs 4096 bytes per body in one storage binding.
    probe.max_storage_buffer_binding_size = 128 * 1024 * 1024;
    assert_eq!(probe.max_bodies_for_full_frame(), 32_768);
    let dec = decide(&probe, &table, &auto());
    assert_eq!(dec.mode, GpuPhysicsMode::Gpu);
    assert_eq!(dec.picker_config.body_cap, 32_768);

    // A binding that cannot hold the smallest useful scene keeps the device on the CPU.
    probe.max_storage_buffer_binding_size = 4 * 1024 * 1024;
    let dec = decide(&probe, &table, &auto());
    assert_eq!(dec.mode, GpuPhysicsMode::Cpu);
    assert_eq!(dec.reason, REASON_OVER_BUDGET);

    // Forcing the GPU path is still allowed.
    let forced = GpuPhysicsConfig {
        mode: RequestedMode::Gpu,
        ..auto()
    };
    let dec = decide(&probe, &table, &forced);
    assert_eq!(dec.mode, GpuPhysicsMode::Gpu);
    assert_eq!(dec.reason, REASON_FORCED);
}

#[test]
fn gpu_physics_picker_no_compute_reports_compute_unavailable() {
    let probe = AdapterProbe::no_compute();
    let mut table = table_with([measured(
        GpuPhysicsPlatform::LinuxDiscrete,
        &probe.adapter_name,
        100_000,
        1.0,
    )]);
    table.set_measurement(GpuPhysicsPlatform::Unknown, 100_000, 1.0);
    let dec = decide(&probe, &table, &auto());
    assert_eq!(dec.mode, GpuPhysicsMode::Cpu);
    assert_eq!(dec.reason, REASON_COMPUTE_UNAVAILABLE);

    let forced = GpuPhysicsConfig {
        mode: RequestedMode::Gpu,
        ..auto()
    };
    assert_eq!(
        evaluate_picker(WorldAuthority::Fast, Some(&probe), &table, &forced).err(),
        Some(GpuPhysicsError::ComputeUnavailable)
    );
    let no_device = match evaluate_picker(WorldAuthority::Fast, None, &table, &auto()) {
        Ok(d) => d,
        Err(err) => panic!("no device: {err}"),
    };
    assert_eq!(no_device.mode, GpuPhysicsMode::Cpu);
    assert_eq!(no_device.reason, REASON_COMPUTE_UNAVAILABLE);
}

#[test]
fn gpu_physics_picker_measurement_covers_only_equal_or_cheaper_settings() {
    let probe = AdapterProbe::rtx_5080_linux();
    let table = table_with([measured(
        GpuPhysicsPlatform::LinuxDiscrete,
        &probe.adapter_name,
        50_000,
        5.0,
    )]);
    let cheaper = GpuPhysicsConfig {
        substeps_override: Some(1),
        max_gs_colors_override: Some(8),
        ..auto()
    };
    assert_eq!(decide(&probe, &table, &cheaper).mode, GpuPhysicsMode::Gpu);
    for dearer in [
        GpuPhysicsConfig {
            substeps_override: Some(4),
            ..auto()
        },
        GpuPhysicsConfig {
            max_gs_colors_override: Some(64),
            ..auto()
        },
    ] {
        let dec = decide(&probe, &table, &dearer);
        assert_eq!(dec.mode, GpuPhysicsMode::Cpu);
        assert_eq!(dec.reason, REASON_PLATFORM_DEFAULT);
    }
}

#[test]
fn gpu_physics_picker_mode_switch_applies_the_cap_of_the_new_mode() {
    let world = World::new(WorldDef {
        mode: Mode::Fast,
        ..WorldDef::default()
    });
    let mut probe = AdapterProbe::rtx_5080_linux();
    probe.max_storage_buffer_binding_size = 128 * 1024 * 1024;
    let table = table_with([measured(
        GpuPhysicsPlatform::LinuxDiscrete,
        &probe.adapter_name,
        20_000,
        5.0,
    )]);
    let mut tier = GpuPhysicsTier::with_config_no_compute(WorldAuthority::Fast, table, auto(), Some(probe));
    assert_eq!(tier.picker().body_cap, 20_000);
    if let Err(err) = tier.set_mode(&world, RequestedMode::Cpu) {
        panic!("force cpu: {err}");
    }
    assert_eq!(tier.picker().body_cap, 100_000);

    let mut world = world;
    if let Err(err) = tier.request_mode_next_frame(&world, RequestedMode::Auto) {
        panic!("queue auto: {err}");
    }
    assert_eq!(tier.picker().body_cap, 100_000);
    if let Err(err) = tier.step_frame(&mut world, 1.0 / 60.0) {
        panic!("step: {err}");
    }
    assert_eq!(tier.picker().body_cap, 20_000);
}
