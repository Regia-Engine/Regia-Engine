// SPDX-License-Identifier: MPL-2.0
//! ADR-10973: the DX12 shader bytecode disk cache (patched wgpu-hal, `vendor/wgpu-hal`).
//!
//! Windows with a DX12 adapter only (elsewhere the file is empty; without an adapter the test says
//! so and returns). Each device has its own in-memory shader cache, so a second device can only
//! skip the compiler by reading the first one's files. Counts, not times: the cache's own
//! hit/miss/write counters.
#![cfg(windows)]

use std::path::Path;

use wgpu::hal::dx12::{DxilDiskCacheStats, dxil_disk_cache_stats, set_dxil_disk_cache_dir};

/// A compute shader no other test in this binary compiles (its constant is the run's pid).
fn shader_source() -> String {
    format!(
        "@group(0) @binding(0) var<storage, read_write> out: array<u32>;\n\
         @compute @workgroup_size(64) fn main(@builtin(global_invocation_id) id: vec3<u32>) {{\n\
             out[id.x] = id.x * {}u + 7u;\n\
         }}\n",
        std::process::id() % 100_000 + 3
    )
}

/// Builds the compute pipeline on a fresh DX12 device; `None` without a DX12 adapter.
fn build_on_a_new_device(source: &str) -> Option<()> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    let instance = wgpu::Instance::new(descriptor);
    let adapter =
        regia_core::tasks::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .ok()?;
    let (device, _queue) =
        regia_core::tasks::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("dxil cache probe"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let _pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("dxil cache probe"),
        layout: None,
        module: &module,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    });
    let error = regia_core::tasks::block_on(scope.pop());
    assert!(error.is_none(), "the pipeline must build: {error:?}");
    Some(())
}

fn files(dir: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "dxil"))
                .collect()
        })
        .unwrap_or_default()
}

fn delta(after: DxilDiskCacheStats, before: DxilDiskCacheStats) -> (u64, u64, u64) {
    (
        after.hits - before.hits,
        after.misses - before.misses,
        after.writes - before.writes,
    )
}

#[test]
fn a_second_dx12_device_reads_the_first_ones_shaders_and_a_damaged_file_is_compiled_again() {
    let dir = regia_test_utils::unique_temp_dir("dxil-disk-cache").join("dxil");
    set_dxil_disk_cache_dir(Some(dir.clone()));
    let source = shader_source();

    // 1. First device: the shader is compiled and written.
    let s0 = dxil_disk_cache_stats();
    if build_on_a_new_device(&source).is_none() {
        eprintln!("no DX12 adapter: skipped");
        set_dxil_disk_cache_dir(None);
        return;
    }
    let s1 = dxil_disk_cache_stats();
    let (hits, misses, writes) = delta(s1, s0);
    assert_eq!(hits, 0, "{s0:?} -> {s1:?}");
    assert!(misses >= 1 && writes == misses, "{s0:?} -> {s1:?}");
    let written = files(&dir);
    assert_eq!(written.len() as u64, writes, "{written:?}");

    // 2. Second device: every shader comes from the disk; nothing is compiled or written.
    build_on_a_new_device(&source).expect("the adapter is still there");
    let s2 = dxil_disk_cache_stats();
    assert_eq!(delta(s2, s1), (misses, 0, 0), "{s1:?} -> {s2:?}");

    // 3. Damaged files (the bytecode cut off, then a different key under the name) are misses: the
    // shader compiles again, the pipeline still builds, and the files are rewritten.
    for (i, path) in written.iter().enumerate() {
        let data = std::fs::read(path).expect("cache file");
        let damaged = if i % 2 == 0 {
            data[..data.len() / 2].to_vec()
        } else {
            b"not a cache file".to_vec()
        };
        std::fs::write(path, damaged).expect("damage the file");
    }
    build_on_a_new_device(&source).expect("the adapter is still there");
    let s3 = dxil_disk_cache_stats();
    assert_eq!(delta(s3, s2), (0, misses, misses), "{s2:?} -> {s3:?}");

    // 4. And they are whole again.
    build_on_a_new_device(&source).expect("the adapter is still there");
    let s4 = dxil_disk_cache_stats();
    assert_eq!(delta(s4, s3), (misses, 0, 0), "{s3:?} -> {s4:?}");
    set_dxil_disk_cache_dir(None);
}
