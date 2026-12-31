// SPDX-License-Identifier: MPL-2.0
//! Bakes the hash of every engine shader source (`src/shader_sources.rs`) into
//! `REGIA_ENGINE_SHADER_SOURCES`, the shader part of the pipeline-cache key (ADR-161 addendum),
//! and checks that the build has the engine's vendored wgpu-hal and naga (`build_vendored.rs`).

#[allow(dead_code)]
#[path = "src/shader_sources.rs"]
mod shader_sources;

#[allow(dead_code)]
#[path = "src/blue_noise/generate.rs"]
mod blue_noise_generate;

#[allow(dead_code)]
#[path = "build_vendored.rs"]
mod vendored;

use std::path::PathBuf;

/// Generates the spatiotemporal blue-noise table (ADR-2075) once per revision and output directory:
/// this script also reruns on every shader edit, and the table takes seconds in an unoptimized
/// build script. `src/blue_noise.rs` embeds the file and a test compares it with the generator.
fn blue_noise_table() {
    println!("cargo:rerun-if-changed=src/blue_noise/generate.rs");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default());
    let path = out.join(format!("stbn-r{}.bin", blue_noise_generate::REVISION));
    let fresh = std::fs::metadata(&path).is_ok_and(|m| m.len() == blue_noise_generate::BYTES as u64);
    if !fresh {
        let tmp = out.join(format!("stbn-r{}.tmp", blue_noise_generate::REVISION));
        if let Err(err) = std::fs::write(&tmp, blue_noise_generate::generate()) {
            panic!("writing {}: {err}", tmp.display());
        }
        if let Err(err) = std::fs::rename(&tmp, &path) {
            panic!("renaming {}: {err}", tmp.display());
        }
    }
    println!("cargo:rustc-env=REGIA_STBN_TABLE={}", path.display());
}

/// Reads `DEP_<LINKS>_API` of a vendored dependency (0 when missing: the upstream crate).
fn dep_api(var: &str) -> u32 {
    std::env::var(var)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

/// Sets `cfg(regia_vendored_wgpu_hal)` and `cfg(regia_vendored_naga)` when this build has the
/// engine's vendored copies (ADR-12561, ADR-14772), and stops the build when it does not
/// (`build_vendored.rs`). Each vendored build script exports its API level to direct dependents
/// through its `links` key; the upstream crates have no `links` key.
fn vendored_graphics_crates() {
    println!("cargo:rerun-if-changed=build_vendored.rs");
    println!("cargo::rustc-check-cfg=cfg(regia_vendored_wgpu_hal)");
    println!("cargo::rustc-check-cfg=cfg(regia_vendored_naga)");
    println!("cargo::rustc-check-cfg=cfg(regia_prepare_capture)");
    println!("cargo::rustc-check-cfg=cfg(regia_present_wait)");
    println!("cargo::rustc-check-cfg=cfg(regia_acquire_poll)");
    println!("cargo::rustc-check-cfg=cfg(regia_submit_observer)");
    let hal_api = dep_api("DEP_REGIA_WGPU_HAL_API");
    let naga_api = dep_api("DEP_REGIA_NAGA_API");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let opt_out = std::env::var_os("CARGO_FEATURE_UPSTREAM_WGPU_HAL").is_some();
    match vendored::decide(&arch, hal_api, naga_api, opt_out) {
        vendored::Decision::Fail { wgpu_hal, naga } => {
            let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
            // A panic is the one build-script output Cargo shows for git and registry dependencies.
            panic!("{}", vendored::failure_message(&version, wgpu_hal, naga));
        }
        vendored::Decision::Build { wgpu_hal, naga } => {
            // API level 1: the DX12 shader-compiler disk cache (`wgpu::hal::dx12::*dxil_disk_cache*`).
            if wgpu_hal {
                println!("cargo::rustc-cfg=regia_vendored_wgpu_hal");
            }
            if naga {
                println!("cargo::rustc-cfg=regia_vendored_naga");
            }
        }
    }
    // Only native builds depend directly on the HAL and receive its observer capability.
    if hal_api >= 2 && std::env::var_os("CARGO_FEATURE_PREPARE_RECORD").is_some() {
        println!("cargo::rustc-cfg=regia_prepare_capture");
    }
    // API level 3: Vulkan present id and present wait (`wgpu::hal::vulkan::set_present_wait_wanted`
    // and the `regia_*present*` surface methods), the present timing source on drivers without
    // `VK_GOOGLE_display_timing` (ADR-14604).
    if hal_api >= 3 {
        println!("cargo::rustc-cfg=regia_present_wait");
    }
    if hal_api >= 4 {
        println!("cargo::rustc-cfg=regia_acquire_poll");
    }
    // API level 5: a callback for every queue submission, so the suspended-submit audit also counts
    // submits that do not go through `TrackedQueue`.
    if hal_api >= 5 {
        println!("cargo::rustc-cfg=regia_submit_observer");
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    vendored_graphics_crates();
    blue_noise_table();
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let crates_dir = manifest.parent().map(PathBuf::from).unwrap_or_default();
    let sources = shader_sources::collect(&crates_dir);
    for s in &sources {
        if s.rel.ends_with(": missing") {
            println!(
                "cargo:warning=engine shader crate {} not found next to regia_render: the pipeline-cache shader hash cannot cover it",
                s.rel.trim_end_matches(": missing")
            );
        } else {
            println!("cargo:rerun-if-changed={}", s.path.display());
        }
    }
    for dir in shader_sources::watch_dirs(&crates_dir, "regia_render", &sources) {
        println!("cargo:rerun-if-changed={}", dir.display());
    }
    println!(
        "cargo:rustc-env=REGIA_ENGINE_SHADER_SOURCES={}",
        shader_sources::hash(&sources)
    );
}
