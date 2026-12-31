// SPDX-License-Identifier: MPL-2.0
//! The shallow-water compute solver against the CPU reference, and its switch (spec 148 § 10).

use regia_app::prelude::*;
use regia_render::RenderDevice;
use regia_terrain::shallow_water::{
    ShallowBorder, ShallowSourceKind, ShallowWaterConfig, ShallowWaterGpu, ShallowWaterPlugin,
    ShallowWaterSettings, ShallowWaterSim, ShallowWaterState, ShallowWaterStatus,
};
use regia_terrain::{AnalyticBed, WaterClock};

fn device() -> RenderDevice {
    RenderDevice::shared_headless().expect("headless GPU device")
}

/// Rolling hills between about 9 m and 13 m.
fn hills(x: f32, z: f32) -> f32 {
    11.0 + 1.3 * (x * 0.31).sin() + 0.7 * (z * 0.23 + 0.4).cos()
}

fn config(size: u32, cell_size: f32) -> ShallowWaterConfig {
    ShallowWaterConfig {
        size,
        cell_size,
        borders: [ShallowBorder::Closed; 4],
        ..ShallowWaterConfig::default()
    }
}

fn volume(cells: &[[f32; 4]], cell_size: f32) -> f64 {
    cells.iter().map(|c| f64::from(c[1])).sum::<f64>() * f64::from(cell_size) * f64::from(cell_size)
}

#[test]
fn gpu_lake_at_rest_stays_at_rest() {
    let config = ShallowWaterConfig {
        rest_level: Some(11.5),
        ..config(32, 0.5)
    };
    let mut gpu =
        ShallowWaterGpu::new(&device(), config, [0.0, 0.0], &AnalyticBed::new(hills)).expect("solver");
    let before = gpu.readback().expect("readback").cells;
    for _ in 0..100 {
        gpu.step_fixed(0.04, 100);
    }
    let after = gpu.readback().expect("readback").cells;
    for (a, b) in after.iter().zip(&before) {
        assert!(
            (a[1] - b[1]).abs() < 1e-4,
            "depth moved from {} to {}",
            b[1],
            a[1]
        );
        assert!(a[2].abs() < 1e-3 && a[3].abs() < 1e-3, "still water flows: {a:?}");
    }
}

#[test]
fn gpu_closed_basin_keeps_volume() {
    let mut gpu = ShallowWaterGpu::new(&device(), config(32, 0.5), [0.0, 0.0], &AnalyticBed::new(hills))
        .expect("solver");
    gpu.set_depths(|x, z| {
        if (8..18).contains(&x) && (4..20).contains(&z) {
            3.0
        } else {
            0.0
        }
    });
    let start = volume(&gpu.readback().expect("readback").cells, 0.5);
    for _ in 0..100 {
        gpu.step_fixed(0.04, 100);
    }
    let end = gpu.readback().expect("readback").cells;
    assert!(end.iter().all(|c| c[1] >= 0.0 && c[1].is_finite()));
    let drift = (volume(&end, 0.5) / start - 1.0).abs();
    assert!(drift < 1e-3, "volume drifted by {drift:e}");
}

#[test]
fn gpu_matches_cpu_reference() {
    let mut config = ShallowWaterConfig {
        borders: [
            ShallowBorder::Closed,
            ShallowBorder::Open,
            ShallowBorder::Level(11.8),
            ShallowBorder::Closed,
        ],
        ..config(64, 0.5)
    };
    config
        .add_source(ShallowSourceKind::Rain, [0.0, 0.0], 0.0, 0.0005)
        .expect("rain");
    config
        .add_source(ShallowSourceKind::Spring, [6.0, -4.0], 3.0, 0.02)
        .expect("spring");
    config
        .add_source(ShallowSourceKind::Drain, [-8.0, 5.0], 2.0, 0.05)
        .expect("drain");
    let bed = AnalyticBed::new(hills);
    let mut cpu = ShallowWaterSim::new(config.clone(), [0.0, 0.0], &bed).expect("reference");
    let mut gpu = ShallowWaterGpu::new(&device(), config, [0.0, 0.0], &bed).expect("solver");
    let start = |x: u32, z: u32| 0.6 + 0.5 * ((x as f32) * 0.2).sin() * ((z as f32) * 0.15).cos();
    cpu.set_depths(start);
    gpu.set_depths(start);
    for _ in 0..200 {
        cpu.step(0.03);
    }
    gpu.step_fixed(0.03, 200);
    let got = gpu.readback().expect("readback");
    let (mut depth, mut speed) = (0.0f32, 0.0f32);
    for (a, b) in got.cells.iter().zip(cpu.cells()) {
        assert_eq!(a[0].to_bits(), b[0].to_bits(), "ground");
        depth = depth.max((a[1] - b[1]).abs());
        if a[1] > 0.05 {
            speed = speed.max((a[2] - b[2]).abs()).max((a[3] - b[3]).abs());
        }
    }
    println!("largest difference: depth {depth:e} m, speed {speed:e} m/s");
    assert!(depth < 1e-3, "depth differs by {depth} m");
    assert!(speed < 1e-2, "speed differs by {speed} m/s");
}

#[test]
fn gpu_window_scroll_keeps_the_overlap_bit_equal() {
    let bed = AnalyticBed::new(hills);
    let config = ShallowWaterConfig {
        rest_level: Some(11.2),
        ..config(64, 0.5)
    };
    let mut gpu = ShallowWaterGpu::new(&device(), config, [0.0, 0.0], &bed).expect("solver");
    gpu.step_fixed(0.03, 40);
    let (old, was) = (gpu.window(), gpu.readback().expect("readback"));
    assert!(gpu.follow([9.0, 5.0], &bed, false));
    let (new, now) = (gpu.window(), gpu.readback().expect("readback"));
    let shift = [new.origin[0] - old.origin[0], new.origin[1] - old.origin[1]];
    assert_ne!(shift, [0, 0]);
    let mut overlap = 0;
    for z in 0..64i32 {
        for x in 0..64i32 {
            let at = (z * 64 + x) as usize;
            let (ox, oz) = (x + shift[0], z + shift[1]);
            if (0..64).contains(&ox) && (0..64).contains(&oz) {
                let from = (oz * 64 + ox) as usize;
                assert_eq!(now.cells[at].map(f32::to_bits), was.cells[from].map(f32::to_bits));
                assert_eq!(now.flux[at].map(f32::to_bits), was.flux[from].map(f32::to_bits));
                overlap += 1;
            } else {
                assert_eq!(now.flux[at], [0.0; 4]);
            }
        }
    }
    assert!(overlap > 1000, "only {overlap} cells overlap");
}

#[test]
fn gpu_stability_cap_slows_and_counts() {
    let ledge = AnalyticBed::new(|x: f32, _| if x < 0.0 { 30.0 } else { 0.0 });
    let config = ShallowWaterConfig {
        max_substeps: 2,
        ..config(48, 0.1)
    };
    let mut gpu = ShallowWaterGpu::new(&device(), config, [0.0, 0.0], &ledge).expect("solver");
    gpu.set_depths(|x, _| if x < 24 { 5.0 } else { 0.0 });
    let start = volume(&gpu.readback().expect("readback").cells, 0.1);
    for _ in 0..600 {
        assert!(gpu.advance(1.0 / 60.0).substeps <= 2);
    }
    let end = gpu.readback().expect("readback");
    assert!(end.cells.iter().flatten().all(|v| v.is_finite()));
    assert!((volume(&end.cells, 0.1) / start - 1.0).abs() < 1e-3);
    let stats = gpu.stats();
    assert!(stats.capped_frames > 0 && stats.limited_faces > 0, "{stats:?}");
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(ShallowWaterPlugin);
    app.init_resource::<WaterClock>();
    app.insert_resource(device());
    app
}

fn tick(app: &mut App) {
    app.world_mut().resource_mut::<WaterClock>().tick += 1;
    app.world_mut().run_schedule(Render);
}

#[test]
fn switch_off_creates_nothing() {
    let mut app = app();
    for _ in 0..3 {
        tick(&mut app);
    }
    let state = app.world().resource::<ShallowWaterState>();
    assert!(state.gpu().is_none());
    assert_eq!((state.status(), state.gpu_bytes()), (&ShallowWaterStatus::Off, 0));

    // The same app with the switch on does create it, and off again frees it.
    let mut settings = app.world_mut().resource_mut::<ShallowWaterSettings>();
    settings.enabled = true;
    settings.config = config(32, 0.5);
    for _ in 0..3 {
        tick(&mut app);
    }
    let state = app.world().resource::<ShallowWaterState>();
    assert_eq!(state.status(), &ShallowWaterStatus::Running);
    assert!(state.gpu_bytes() >= 32 * 32 * 68);
    app.world_mut().resource_mut::<ShallowWaterSettings>().enabled = false;
    tick(&mut app);
    let state = app.world().resource::<ShallowWaterState>();
    assert_eq!((state.status(), state.gpu_bytes()), (&ShallowWaterStatus::Off, 0));
}

#[test]
fn a_bad_config_reports_and_creates_nothing() {
    let mut app = app();
    let mut settings = app.world_mut().resource_mut::<ShallowWaterSettings>();
    settings.enabled = true;
    settings.config.size = 100;
    tick(&mut app);
    let state = app.world().resource::<ShallowWaterState>();
    assert!(
        matches!(state.status(), ShallowWaterStatus::Failed(_)),
        "{:?}",
        state.status()
    );
    assert_eq!(state.gpu_bytes(), 0);
}

#[test]
fn a_small_device_is_refused() {
    let mut limits = wgpu::Limits::default();
    assert!(ShallowWaterGpu::supported(&limits, 512).is_ok());
    limits.max_storage_buffers_per_shader_stage = 0;
    assert!(ShallowWaterGpu::supported(&limits, 256).is_err());
    let limits = wgpu::Limits {
        max_storage_buffer_binding_size: 1 << 20,
        ..wgpu::Limits::default()
    };
    assert!(ShallowWaterGpu::supported(&limits, 512).is_err());
}
