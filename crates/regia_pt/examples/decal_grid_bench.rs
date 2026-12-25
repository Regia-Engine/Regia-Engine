// SPDX-License-Identifier: MPL-2.0
//! `decal_grid_bench`: times a trace with many projected decals so the world-space grid
//! (ADR-16295) can be compared against the old linear walk.
//!
//! ```text
//! cargo run --release -p regia_pt --example decal_grid_bench -- \
//!     [--decals 10,100,1000,10000] [--spp 64] [--bounces 1] [--runs 3] [--size 128x96]
//! ```
//!
//! For each decal count it scatters that many small decals over a 40 m plane, traces the scene
//! once to warm up (compiles the decal kernels), then times `--runs` further traces and prints
//! one JSON object per run. The per-hit decal walk is what differs: the old linear walk pays
//! O(decal count) per surface hit, the grid pays one cell probe (plus at most 8 large decals), so
//! as `--decals` grows the grid time stays flat while the linear time rises.
//!
//! No wall-clock assertion is made; the numbers are printed for a report table.

use std::process::ExitCode;
use std::time::Instant;

use regia_core::glam::{Mat4, Quat, Vec3};
use regia_pt::decal::CHANNEL_ALBEDO;
use regia_pt::{PathTracer, PtCamera, PtDecal, PtImage, PtMaterial, PtScene, PtSettings, scenes};
use serde_json::json;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("decal_grid_bench: {e}");
            ExitCode::from(1)
        }
    }
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn parse<T: std::str::FromStr>(args: &[String], name: &str, default: T) -> Result<T, String> {
    match flag(args, name) {
        Some(v) => v.parse().map_err(|_| format!("{name}: bad value {v}")),
        None => Ok(default),
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let decals: String = parse(args, "--decals", "10,100,1000,10000".to_string())?;
    let spp: u32 = parse(args, "--spp", 64)?;
    let bounces: u32 = parse(args, "--bounces", 1)?;
    let runs: u32 = parse(args, "--runs", 3)?.max(1);
    let (w, h) = match flag(args, "--size").and_then(|s| s.split_once('x')) {
        Some((a, b)) => (
            a.parse::<u32>().map_err(|_| "bad --size")?,
            b.parse::<u32>().map_err(|_| "bad --size")?,
        ),
        None => (128u32, 96u32),
    };

    let device = regia_render::RenderDevice::headless().map_err(|e| e.to_string())?;
    let info = device.adapter.get_info();
    println!("device {} ({:?})", info.name, info.backend);
    let tracer = PathTracer::new(&device).map_err(|e| e.to_string())?;

    for n in decals.split(',') {
        let n: usize = n
            .trim()
            .parse()
            .map_err(|_| format!("--decals: bad count {n:?}"))?;
        let scene = scene_with_decals(n, w, h);
        // Warm-up: uploads the scene and compiles the decal kernels once.
        render(&tracer, &scene, spp, bounces)?;
        for rep in 0..runs {
            let start = Instant::now();
            let img = render(&tracer, &scene, spp, bounces)?;
            let seconds = start.elapsed().as_secs_f64();
            println!(
                "{}",
                json!({
                    "bench": "decal_grid",
                    "decals": n,
                    "spp": spp,
                    "bounces": bounces,
                    "size": [w, h],
                    "rep": rep,
                    "seconds": seconds,
                    "centre": {
                        "r": img.albedo[(h / 2 * w + w / 2) as usize][0],
                        "g": img.albedo[(h / 2 * w + w / 2) as usize][1],
                    },
                })
            );
        }
    }
    Ok(())
}

fn render(tracer: &PathTracer, scene: &PtScene, spp: u32, bounces: u32) -> Result<PtImage, String> {
    tracer
        .render(
            scene,
            &PtSettings {
                spp,
                max_bounces: bounces,
                seed: 7,
                jitter: false,
                ..PtSettings::default()
            },
        )
        .map_err(|e| e.to_string())
}

/// A 40 m grey plane seen from above, with `n` small decals scattered over a ±6 m field (the
/// centre is kept clear so the centre pixel stays the plane's grey, away from every decal).
fn scene_with_decals(n: usize, w: u32, h: u32) -> PtScene {
    let mut scene = PtScene::new(PtCamera::pinhole([0.0, 20.0, 0.0], [0.0, 0.0, 0.0], 0.9, w, h));
    let floor = scene.add_mesh(scenes::quad([
        [-20.0, 0.0, -20.0],
        [-20.0, 0.0, 20.0],
        [20.0, 0.0, 20.0],
        [20.0, 0.0, -20.0],
    ]));
    let grey = scene.add_material(PtMaterial {
        base_color: [0.5, 0.5, 0.5, 1.0],
        roughness: 0.8,
        ..PtMaterial::default()
    });
    scene.add_instance(floor, grey, Mat4::IDENTITY);

    let rot = Quat::from_rotation_arc(Vec3::Z, Vec3::Y);
    let mut seed = 0x1234_5678_u32;
    let mut next = move || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as f32 / (1u32 << 24) as f32
    };
    let mut decals = Vec::with_capacity(n);
    for _ in 0..n {
        let x = (next() - 0.5) * 12.0;
        let z = (next() - 0.5) * 12.0;
        if x.abs() < 1.0 && z.abs() < 1.0 {
            continue; // keep the origin clear
        }
        let mut d = PtDecal::from_box(
            Vec3::new(x, 0.0, z),
            rot,
            Vec3::new(0.4, 0.4, 0.2),
            [0.8, 0.1, 0.1, 1.0],
        );
        d.edge_softness = 0.0;
        d.angle_fade = [0.0, 0.0];
        d.channels = CHANNEL_ALBEDO;
        d.blend = 1.0;
        decals.push(d);
    }
    scene.decals = decals;
    scene
}
