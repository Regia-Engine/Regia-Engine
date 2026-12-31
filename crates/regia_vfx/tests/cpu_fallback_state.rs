// SPDX-License-Identifier: MPL-2.0
//! The CPU effects path keeps its particles in step with the scene (ADR-16019): a held render-out
//! job puts them back with the instances, and a scene replaced by one with other systems does not
//! leave particles that name a system it does not have.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_render::{RenderCapabilities, RenderDevice, RuntimeRenderer};
use regia_vfx::cpu_fallback::VfxCpuFallback;
use regia_vfx::live_state::LiveEffectsCapture;
use regia_vfx::scene::VfxLibrary;
use regia_vfx::{VfxPlugin, VfxRuntimePlugin, VfxScene};

/// Serializes device creation and teardown across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A software device with WebGPU's default of 8 storage buffers per stage, under what the GPU path
/// binds.
fn limited_device() -> RenderDevice {
    let full = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let limits = wgpu::Limits {
        max_storage_buffers_per_shader_stage: 8,
        ..full.adapter.limits()
    };
    let (device, queue) = regia_core::tasks::block_on(full.adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: limits,
        ..Default::default()
    }))
    .expect("limited device");
    let capabilities = RenderCapabilities::from_adapter(&full.adapter, &device);
    RenderDevice::from_parts(
        full.instance.clone(),
        full.adapter.clone(),
        device,
        queue,
        capabilities,
    )
}

/// An app on the CPU path with one smoke effect, and that effect's id.
fn smoking_app() -> (App, u64) {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    app.insert_resource(limited_device());
    app.init_resource::<RuntimeRenderer>();
    let mut library = VfxLibrary::new();
    library.add(regia_vfx::showcase::smoke()).expect("smoke");
    app.insert_resource(VfxScene::new(library));
    app.add_plugins((VfxPlugin, VfxRuntimePlugin));
    let id = app
        .world_mut()
        .resource_mut::<VfxScene>()
        .spawn("smoke", Vec3::ZERO, Vec3::Z, 7)
        .expect("spawn smoke");
    for _ in 0..60 {
        app.update();
    }
    (app, id)
}

fn live(app: &App) -> usize {
    app.world().resource::<VfxCpuFallback>().live_particles()
}

#[test]
fn a_held_job_puts_the_particles_back() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (mut app, id) = smoking_app();
    let before = live(&app);
    assert!(before > 0, "the smoke has particles");
    let capture = LiveEffectsCapture::capture(app.world_mut());
    app.world_mut().resource_mut::<VfxScene>().remove(id);
    for _ in 0..2000 {
        app.update();
        if live(&app) == 0 {
            break;
        }
    }
    assert_eq!(live(&app), 0, "the job outlived the smoke");
    capture.restore(app.world_mut());
    assert_eq!(live(&app), before, "the smoke's particles are back");
}

#[test]
fn a_scene_without_the_old_systems_drops_their_particles() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (mut app, _) = smoking_app();
    assert!(live(&app) > 0, "the smoke has particles");
    app.insert_resource(VfxScene::new(VfxLibrary::new()));
    app.update();
    assert_eq!(live(&app), 0, "no system left to draw them");
}
