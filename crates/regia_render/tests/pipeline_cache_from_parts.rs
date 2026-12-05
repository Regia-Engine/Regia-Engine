// SPDX-License-Identifier: MPL-2.0
//! A device a host builds itself and hands over with `RenderDevice::from_parts` (the editor's
//! window device) gets the persistent pipeline cache through `device_cache_dir` and
//! `RenderDevice::attach_pipeline_cache` (ADR-8886), and a second "launch" loads what the first
//! saved.
//!
//! Regression: the editor built its device without
//! `Features::PIPELINE_CACHE` and never installed a cache, so `cache_for` answered `None` for
//! every editor pipeline: each launch, and each second renderer on the device (the exit
//! thumbnail's screenshot slot), compiled every pipeline again in the driver.
//!
//! One test in its own binary: the install slot and the cache directory are process-wide.

use regia_render::{RenderCapabilities, RenderDevice, pipeline_cache};

const SHADER: &str = "@compute @workgroup_size(1) fn main() {}";

/// What every engine creation site does: passes `cache_for(device)` in the descriptor.
fn create_pipeline(device: &wgpu::Device) {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("pipeline_cache_from_parts"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let _pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("pipeline_cache_from_parts"),
        layout: None,
        module: &module,
        entry_point: Some("main"),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: pipeline_cache::cache_for(device).as_deref(),
    });
}

/// The editor's device path (`regia_editor` main.rs) without the window: its own instance and
/// adapter, the cache plan asked before the device, `PIPELINE_CACHE` requested when planned,
/// then `from_parts`. Returns the device before any cache is attached, and the plan.
fn host_device() -> Option<(RenderDevice, Option<std::path::PathBuf>)> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = regia_render::instance_backends();
    let instance = regia_render::create_window_instance(descriptor);
    let adapter =
        regia_core::tasks::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .ok()?;
    let info = adapter.get_info();
    let plan = pipeline_cache::device_cache_dir(&info, adapter.features(), true);
    let mut features = regia_render::baseline_optional_features(adapter.features());
    if plan.is_some() {
        features |= wgpu::Features::PIPELINE_CACHE;
    }
    let (device, queue) = regia_render::request_device_locked(
        &adapter,
        &wgpu::DeviceDescriptor {
            required_limits: adapter.limits(),
            required_features: features,
            ..Default::default()
        },
    )
    .ok()?;
    let capabilities = RenderCapabilities::from_adapter(&adapter, &device);
    Some((
        RenderDevice::from_parts(instance, adapter, device, queue, capabilities),
        plan,
    ))
}

#[test]
fn a_from_parts_device_gets_the_persistent_cache_and_the_next_launch_loads_it() {
    // A directory from the environment would win over the one this test sets.
    #[allow(unsafe_code)]
    // SAFETY: one test, before any warm worker or driver exists.
    unsafe {
        std::env::remove_var("REGIA_PIPELINE_CACHE_DIR");
        std::env::remove_var("FERRITE_PIPELINE_CACHE_DIR");
        std::env::remove_var("REGIA_PIPELINE_CACHE");
        std::env::remove_var("FERRITE_PIPELINE_CACHE");
        std::env::remove_var("REGIA_SHIPPED_PIPELINE_CACHE_DIR");
        std::env::remove_var("FERRITE_SHIPPED_PIPELINE_CACHE_DIR");
    }
    let dir = regia_test_utils::unique_temp_dir("fpc-from-parts");

    // Without a configured directory there is no plan, and nothing is attached.
    pipeline_cache::set_directory(None);
    let (mut bare, plan) = host_device().expect("no GPU adapter (install Mesa lavapipe)");
    assert_eq!(plan, None, "no directory, no cache");
    assert!(!bare.attach_pipeline_cache(plan.as_deref()));
    assert!(pipeline_cache::cache_for(&bare).is_none());
    drop(bare);

    pipeline_cache::set_directory(Some(dir.clone()));
    let (mut first, plan) = host_device().expect("no GPU adapter (install Mesa lavapipe)");
    if plan.is_none() {
        eprintln!("adapter has no PIPELINE_CACHE (or the driver rule skips it); nothing to attach");
        pipeline_cache::set_directory(None);
        return;
    }
    assert_eq!(plan.as_deref(), Some(dir.as_path()));
    // The regression: a `from_parts` device alone carries no cache.
    assert!(
        pipeline_cache::cache_for(&first).is_none(),
        "from_parts installs nothing by itself"
    );
    assert!(
        first.attach_pipeline_cache(plan.as_deref()),
        "the planned cache opens"
    );
    assert!(
        pipeline_cache::cache_for(&first).is_some(),
        "the host's pipelines now use it"
    );
    assert_eq!(
        pipeline_cache::status().load,
        Some(pipeline_cache::CacheLoad::Missing)
    );
    create_pipeline(&first.device);
    let saved = pipeline_cache::save_installed()
        .expect("a cache is installed")
        .expect("the save writes");
    assert!(saved > 0, "the first launch saved its pipelines");
    // A clone shares the install; the last one ends it.
    let clone = first.clone();
    drop(first);
    assert!(pipeline_cache::installed().is_some());
    drop(clone);
    assert!(
        pipeline_cache::installed().is_none(),
        "the install ends with the last clone"
    );

    // The next launch hands the saved file to the driver.
    let (mut second, plan) = host_device().expect("the adapter is still there");
    assert!(second.attach_pipeline_cache(plan.as_deref()));
    assert!(
        matches!(pipeline_cache::status().load, Some(pipeline_cache::CacheLoad::Loaded(n)) if n > 0),
        "{:?}",
        pipeline_cache::status().load
    );
    create_pipeline(&second.device);
    drop(second);
    pipeline_cache::set_directory(None);
    let _ = std::fs::remove_dir_all(&dir);
}
