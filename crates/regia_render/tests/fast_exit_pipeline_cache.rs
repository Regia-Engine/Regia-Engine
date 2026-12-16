// SPDX-License-Identifier: MPL-2.0
//! Fast-exit pipeline cache flush (`ExitMode::Fast`, ADR-8833): the renderer registers a flush
//! hook with `ExitHooks::add_flush` so unsaved pipeline cache entries are written atomically to
//! disk inside the fast-exit flush budget instead of being lost when the process exits.

use std::time::Duration;

use regia_app::prelude::*;
use regia_platform::{ExitHooks, ExitMode, FastExitSettings, request_fast_exit, run_fast_exit_flush};
use regia_render::{RenderDevice, RenderPlugin, pipeline_cache};

/// Minimal compute shader compiled through the installed pipeline cache so the driver records
/// at least one pipeline before the fast exit flushes.
const COMPUTE_WGSL: &str = "@compute @workgroup_size(1) fn main() {}";

#[test]
fn fast_exit_flushes_the_installed_pipeline_cache() {
    let dir = regia_test_utils::unique_temp_dir("regia-fast-exit-pcache");
    pipeline_cache::uninstall();
    pipeline_cache::set_directory(Some(dir.clone()));

    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            pipeline_cache::set_directory(None);
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("skip fast_exit_pipeline_cache: no GPU device ({err})");
            return;
        }
    };

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(RenderPlugin { headless: true })
        .insert_resource(ExitMode::Fast)
        .insert_resource(FastExitSettings {
            hard_deadline: None,
            flush_budget: Duration::from_secs(10),
            ..FastExitSettings::default()
        })
        .insert_resource(device.clone());
    app.finish_plugins();
    app.update();

    assert!(
        app.world().resource::<ExitHooks>().flush_len() > 0,
        "RenderPlugin must register a fast-exit flush hook for the pipeline cache"
    );

    // Compile one pipeline through the installed cache so `has_unsaved_pipelines()` is true.
    let module = device.device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("fast_exit_pipeline_cache_test"),
        source: wgpu::ShaderSource::Wgsl(COMPUTE_WGSL.into()),
    });
    let cache_ref = pipeline_cache::cache_for(&device.device);
    let _pipeline = device
        .device
        .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("fast_exit_pipeline_cache_test"),
            layout: None,
            module: &module,
            entry_point: Some("main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: cache_ref.as_deref(),
        });
    drop(cache_ref);

    let installed = pipeline_cache::installed();
    let expected_path = installed.as_ref().map(|c| c.path().to_path_buf());
    let expected_key = installed.as_ref().map(|c| c.key().clone());
    let had_cache = installed.is_some();

    request_fast_exit(app.world_mut(), 0, "fast exit cache flush test", 0);
    let report = run_fast_exit_flush(app.world_mut()).expect("fast exit flush ran");

    if had_cache {
        let outcome = report
            .flush
            .iter()
            .find(|o| o.name == "pipeline cache")
            .unwrap_or_else(|| {
                panic!(
                    "expected `pipeline cache` flush job in fast-exit report, got: {:?}",
                    report.flush
                )
            });
        assert!(
            outcome.done,
            "pipeline cache flush job must complete: {outcome:?}"
        );
        if let (Some(path), Some(key)) = (&expected_path, &expected_key) {
            if let Ok(bytes) = std::fs::read(path) {
                pipeline_cache::decode(&bytes, key)
                    .unwrap_or_else(|e| panic!("flushed cache {} did not decode: {e}", path.display()));
            } else {
                // Some backends return `None` from `PipelineCache::get_data()`; when data exists
                // it must have been written.
                let cache = installed.as_ref().expect("installed cache");
                assert!(
                    cache.cache().get_data().is_none(),
                    "driver provided pipeline cache data but {} was not written",
                    path.display()
                );
            }
        }

        // A second flush with no new pipelines created skips the save hook.
        if installed.as_ref().is_some_and(|c| !c.has_unsaved_pipelines()) {
            let second = run_fast_exit_flush(app.world_mut()).expect("second flush");
            assert!(
                !second.flush.iter().any(|o| o.name == "pipeline cache"),
                "unchanged pipeline cache should be skipped on repeat flush: {:?}",
                second.flush
            );
        }
    }

    drop(installed);
    pipeline_cache::uninstall();
    pipeline_cache::set_directory(None);
    drop(app);
    drop(device);
    let _ = std::fs::remove_dir_all(&dir);
}
