// SPDX-License-Identifier: MPL-2.0
//! Guards for two properties of tier-1 GPU physics (spec 146 § 1, § 9): it is off unless a build
//! asks for it, and its shaders run on the WebGPU baseline without subgroups.

use std::fs;
use std::path::{Path, PathBuf};

use regia_phys_core::{Mode, World, WorldDef};
use regia_phys_gpu::{GpuPhysicsMode, GpuPhysicsTier, PickerConfig, WorldAuthority};

const FEATURE: &str = "experimental_gpu_physics";

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &Path) -> String {
    match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => panic!("read {}: {err}", path.display()),
    }
}

fn files_with_extension(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => panic!("list {}: {err}", dir.display()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_with_extension(&path, ext, out);
        } else if path.extension().is_some_and(|e| e == ext) {
            out.push(path);
        }
    }
}

/// Removes `//` line comments, which is the only comment form the crate's shaders use.
fn strip_line_comments(source: &str) -> String {
    source
        .lines()
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The entries of the `default = [...]` list in a manifest's `[features]` table.
fn default_features(manifest: &str) -> String {
    let features = manifest.split("\n[features]").nth(1).unwrap_or("");
    let features = features.split("\n[").next().unwrap_or("");
    let Some(list) = features.split("\ndefault = [").nth(1) else {
        panic!("manifest has no default feature list");
    };
    list.split(']').next().unwrap_or("").to_string()
}

#[test]
fn gpu_physics_is_off_by_default() {
    for manifest in ["Cargo.toml", "../regia/Cargo.toml", "../regia_agent/Cargo.toml"] {
        let text = read(&crate_dir().join(manifest));
        assert!(text.contains(FEATURE), "{manifest} no longer declares {FEATURE}");
        let defaults = default_features(&text);
        assert!(
            !defaults.contains(FEATURE),
            "{manifest} enables {FEATURE} by default"
        );
    }

    // A tier built the way the default build builds it creates no buffer and records no pass.
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        ..WorldDef::default()
    });
    let mut tier = GpuPhysicsTier::with_no_compute(WorldAuthority::Fast, PickerConfig::default());
    for _ in 0..3 {
        let outcome = match tier.step_frame(&mut world, 1.0 / 60.0) {
            Ok(outcome) => outcome,
            Err(err) => panic!("step: {err}"),
        };
        assert_eq!(outcome.mode, GpuPhysicsMode::Cpu);
        assert_eq!(outcome.gpu_integrate_dispatches, 0);
    }
    let status = tier.status(&world);
    assert_eq!(status.mode, GpuPhysicsMode::Cpu);
    assert_eq!(tier.buffer_creations(), 0);
}

#[test]
fn gpu_physics_baseline_uses_no_subgroups() {
    let src = crate_dir().join("src");
    let mut shaders = Vec::new();
    files_with_extension(&src, "wgsl", &mut shaders);
    assert!(!shaders.is_empty(), "no shader found under {}", src.display());
    for path in &shaders {
        let code = strip_line_comments(&read(path));
        for banned in [
            "subgroup",
            "quadBroadcast",
            "quadSwap",
            "enable ",
            "requires ",
            "u64",
            "i64",
            "f64",
            "f16",
        ] {
            assert!(
                !code.contains(banned),
                "{} uses `{banned}`, which the baseline limits do not offer",
                path.display()
            );
        }
    }

    // The crate may read the subgroup feature bit, but never asks a device to enable it.
    let mut sources = Vec::new();
    files_with_extension(&src, "rs", &mut sources);
    for path in &sources {
        for line in strip_line_comments(&read(path)).lines() {
            if line.contains("Features::SUBGROUP") {
                assert!(
                    line.contains(".contains(wgpu::Features::SUBGROUP)"),
                    "{} requests subgroups: {line}",
                    path.display()
                );
            }
        }
    }
}

#[cfg(feature = "experimental_gpu_physics")]
#[test]
fn gpu_physics_baseline_uses_no_subgroups_on_an_opened_device() {
    use regia_phys_gpu::gpu::GpuPhysicsDevice;
    use regia_phys_gpu::picker::ShaderPipelineVariant;

    let device = match GpuPhysicsDevice::open() {
        Ok(device) => device,
        Err(err) => panic!("open GPU device: {err}"),
    };
    assert!(!device.adapter_probe().has_subgroups, "{}", device.adapter_line());
    assert_eq!(device.bound_pipeline_variant(), ShaderPipelineVariant::Baseline);
}
