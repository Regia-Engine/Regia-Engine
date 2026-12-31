// SPDX-License-Identifier: MPL-2.0
//! `light_tree_bench`: times light-tree NEE against the plain power table at equal samples and
//! reports the tree's memory per light (ADR-16315). Hand-run on a GPU, never part of the gate.
//!
//! ```text
//! cargo run --release -p regia_pt --example light_tree_bench -- \
//!     [--lights 256] [--spp 128] [--size 256] [--runs 3] [--pick tree|power|both]
//! ```
//!
//! The scene is a large diffuse plane under `--lights` point lights scattered in a volume, seen
//! from a camera that looks across it, so next-event estimation runs at every bounce. Each mode is
//! timed as the best of `--runs` (the first run, which builds the pipeline, is reported apart), and
//! one JSON object per line is printed. The tree memory is the packed heap (nodes plus the
//! leaf-to-light map) over the analytic lights.

use std::process::ExitCode;
use std::time::Instant;

use regia_core::glam::Mat4;
use regia_pt::scenes::quad;
use regia_pt::{PathTracer, PickLight, PtCamera, PtLight, PtMaterial, PtScene, PtSettings};
use regia_render::RenderDevice;
use serde_json::json;

fn arg(args: &[String], name: &str, default: u64) -> u64 {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// A scene of a ground plane under `lights` point lights scattered over a fixed hashed grid.
fn scene(lights: u32, size: u32) -> PtScene {
    let mut scene = PtScene::new(PtCamera {
        eye: [0.0, 3.0, 4.0],
        target: [0.0, 0.5, 0.0],
        fov_y: 0.9,
        width: size,
        height: size,
        aperture_radius: 0.0,
        focus_distance: 1.0,
    });
    let mesh = scene.add_mesh(quad([
        [-40.0, 0.0, -40.0],
        [-40.0, 0.0, 40.0],
        [40.0, 0.0, 40.0],
        [40.0, 0.0, -40.0],
    ]));
    let mat = scene.add_material(PtMaterial::diffuse([0.5; 3]));
    scene.add_instance(mesh, mat, Mat4::IDENTITY);
    let side = (f64::from(lights).sqrt().ceil() as u32).max(1);
    for k in 0..lights {
        let (i, j) = (k % side, k / side);
        let at = |n: u32| -30.0 + 60.0 * (n as f32 + 0.5) / side as f32;
        scene.lights.push(PtLight::Point {
            position: [at(i), 1.0 + 2.0 * (k % 3) as f32, at(j)],
            intensity: [1.0, 0.9, 0.7],
        });
    }
    scene
}

/// The packed light-tree memory in bytes over `lights` analytic lights (heap nodes of 7 f32 each
/// plus one f32 leaf slot each, `2·leaf_count` nodes).
fn tree_bytes(lights: u32) -> u64 {
    let mut leaf_count = 1u32;
    while leaf_count < lights {
        leaf_count *= 2;
    }
    u64::from(leaf_count) * (2 * 7 + 1) * 4
}

fn render(tracer: &PathTracer, scene: &PtScene, pick: PickLight, spp: u32, runs: u64) -> u64 {
    let settings = PtSettings {
        spp,
        max_bounces: 4,
        seed: 7,
        rr_start: 3,
        jitter: true,
        samples_per_submit: 32,
        pick_light: pick,
    };
    let mut best = u64::MAX;
    let mut first = 0u64;
    for run in 0..runs {
        let started = Instant::now();
        let _ = tracer.render(scene, &settings).expect("render");
        let ms = started.elapsed().as_millis() as u64;
        if run == 0 {
            first = ms;
        } else {
            best = best.min(ms);
        }
    }
    if runs == 1 {
        best = first;
    }
    best
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let lights = arg(&args, "--lights", 256) as u32;
    let spp = arg(&args, "--spp", 128) as u32;
    let size = arg(&args, "--size", 256) as u32;
    let runs = arg(&args, "--runs", 3).max(1);
    let pick = args
        .iter()
        .position(|a| a == "--pick")
        .and_then(|i| args.get(i + 1))
        .map_or("both", |s| s.as_str());

    let device = match RenderDevice::headless() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("light_tree_bench: no device: {e}");
            return ExitCode::FAILURE;
        }
    };
    let tracer = match PathTracer::new(&device) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("light_tree_bench: {e}");
            return ExitCode::FAILURE;
        }
    };
    let scene = scene(lights, size);

    let mut out = json!({
        "bench": "light_tree",
        "lights": lights,
        "spp": spp,
        "size": size,
        "tree_bytes": tree_bytes(lights),
        "tree_bytes_per_light": tree_bytes(lights) / u64::from(lights.max(1)),
    });
    if pick == "both" || pick == "power" {
        out["power_ms"] = json!(render(&tracer, &scene, PickLight::Power, spp, runs));
    }
    if pick == "both" || pick == "tree" {
        out["tree_ms"] = json!(render(&tracer, &scene, PickLight::Tree, spp, runs));
    }
    println!("{out}");
    ExitCode::SUCCESS
}
