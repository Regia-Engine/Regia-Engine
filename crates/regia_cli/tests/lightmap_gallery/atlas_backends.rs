// SPDX-License-Identifier: MPL-2.0
//! The atlas backends side by side on the lightmap meshes (ADR-16899): the gallery's parts, a
//! tessellated sphere and a torus, then whole bakes of the built-in scenes, the gallery and the
//! lightmap sample.
//!
//! - `both_backends_lay_out_the_lightmap_meshes` checks both layouts and prints the geometry table.
//! - `atlas_backend_bake_report` (hand run, `--ignored --nocapture`) bakes every scene with each
//!   backend and prints charts, fill, seam error and seconds. `REGIA_ATLAS_REPORT_DENSITY` and
//!   `REGIA_ATLAS_REPORT_SAMPLES` set the bake (default 4 texels per meter, 64 samples).

use std::path::Path;
use std::time::Instant;

use regia_asset_pipeline::atlas::{AtlasBackend, AtlasMesh, AtlasOptions, AtlasResult, generate};
use regia_core::glam::{Vec2, Vec3};
use serde_json::Value;

use super::{copy_tree, gallery, json_of, project, regia};

/// Positions and triangles.
type Geometry = (Vec<[f32; 3]>, Vec<u32>);

/// A closed surface of `rings` by `segments` quads over `point(v, u)`, both in `0..1`. Quads that
/// collapse at a pole keep their one good triangle.
fn surface(rings: u32, segments: u32, point: impl Fn(f32, f32) -> Vec3) -> Geometry {
    let mut out: Geometry = (Vec::new(), Vec::new());
    for r in 0..=rings {
        for s in 0..=segments {
            let p = point(r as f32 / rings as f32, s as f32 / segments as f32);
            out.0.push(p.to_array());
        }
    }
    let at = |i: u32| Vec3::from(out.0[i as usize]);
    for r in 0..rings {
        for s in 0..segments {
            let a = r * (segments + 1) + s;
            let d = a + segments + 1;
            for t in [[a, d, d + 1], [a, d + 1, a + 1]] {
                let [p, q, w] = t.map(at);
                if (q - p).cross(w - p).length() > 1e-7 {
                    out.1.extend_from_slice(&t);
                }
            }
        }
    }
    out
}

fn sphere() -> Geometry {
    surface(24, 48, |v, u| {
        let (polar, turn) = (v * std::f32::consts::PI, u * std::f32::consts::TAU);
        Vec3::new(polar.sin() * turn.cos(), polar.cos(), polar.sin() * turn.sin())
    })
}

fn torus() -> Geometry {
    surface(24, 48, |v, u| {
        let (tube, turn) = (v * std::f32::consts::TAU, u * std::f32::consts::TAU);
        let ring = 1.0 + 0.35 * tube.cos();
        Vec3::new(ring * turn.cos(), 0.35 * tube.sin(), ring * turn.sin())
    })
}

/// Root mean square (area weighted) and worst stretch of the map from atlas texels to the surface,
/// 1 where the texels keep their mean size (P. Sander et al., "Texture Mapping Progressive Meshes",
/// SIGGRAPH 2001, the L2 and L-infinity norms, normalized by the total areas).
fn stretch(positions: &[[f32; 3]], atlas: &AtlasResult) -> (f64, f64) {
    let size = Vec2::new(atlas.width as f32, atlas.height as f32);
    let (mut weighted, mut worst) = (0.0f64, 0.0f64);
    let (mut area_3d, mut area_uv) = (0.0f64, 0.0f64);
    for t in atlas.indices.as_chunks::<3>().0 {
        let v = t.map(|i| &atlas.vertices[i as usize]);
        if v[0].chart.is_none() {
            continue;
        }
        let q = v.map(|v| Vec3::from(positions[v.xref as usize]).as_dvec3());
        let p = v.map(|v| (Vec2::from(v.uv) * size).as_dvec2());
        let double_uv = (p[1] - p[0]).perp_dot(p[2] - p[0]);
        let surface = (q[1] - q[0]).cross(q[2] - q[0]).length() * 0.5;
        assert!(
            double_uv.abs() > 0.0,
            "a charted triangle has no area in the atlas"
        );
        let ds = (q[0] * (p[1].y - p[2].y) + q[1] * (p[2].y - p[0].y) + q[2] * (p[0].y - p[1].y)) / double_uv;
        let dt = (q[0] * (p[2].x - p[1].x) + q[1] * (p[0].x - p[2].x) + q[2] * (p[1].x - p[0].x)) / double_uv;
        let (a, b, c) = (ds.length_squared(), ds.dot(dt), dt.length_squared());
        weighted += (a + c) * 0.5 * surface;
        worst = worst.max(((a + c + ((a - c).powi(2) + 4.0 * b * b).sqrt()) * 0.5).sqrt());
        area_3d += surface;
        area_uv += double_uv.abs() * 0.5;
    }
    let scale = (area_uv / area_3d).sqrt();
    ((weighted / area_3d).sqrt() * scale, worst * scale)
}

#[test]
fn both_backends_lay_out_the_lightmap_meshes() {
    let mut meshes: Vec<(&str, Geometry)> = gallery::parts()
        .into_iter()
        .map(|p| (p.name, (p.positions, p.indices)))
        .collect();
    meshes.push(("Sphere", sphere()));
    meshes.push(("Torus", torus()));
    println!("| Mesh | Faces | Backend | Charts | Fill | Stretch L2 | Stretch max | ms |");
    println!("|---|---|---|---|---|---|---|---|");
    for (name, (positions, indices)) in &meshes {
        for backend in AtlasBackend::ALL {
            let options = AtlasOptions {
                backend,
                ..AtlasOptions::default()
            };
            let mesh = AtlasMesh::new(positions, indices);
            let mut times = Vec::new();
            let mut last = None;
            for _ in 0..3 {
                let at = Instant::now();
                last = Some(generate(&mesh, &options).unwrap_or_else(|e| panic!("{name} {backend}: {e}")));
                times.push(at.elapsed().as_secs_f64() * 1e3);
            }
            times.sort_by(f64::total_cmp);
            let atlas = last.expect("three runs");
            assert!(
                atlas.warnings.is_empty(),
                "{name} {backend}: {:?}",
                atlas.warnings
            );
            assert_eq!(atlas.indices.len(), indices.len(), "{name} {backend}");
            assert!(
                atlas.vertices.iter().all(|v| v.chart.is_some()),
                "{name} {backend}: a face was skipped"
            );
            let (rms, worst) = stretch(positions, &atlas);
            assert!(
                rms.is_finite() && rms >= 0.999,
                "{name} {backend}: the L2 stretch cannot be below 1: {rms}"
            );
            println!(
                "| {name} | {} | {backend} | {} | {:.3} | {rms:.3} | {worst:.2} | {:.1} |",
                indices.len() / 3,
                atlas.charts.len(),
                atlas.utilization,
                times[1],
            );
        }
    }
}

#[test]
#[ignore = "hand-run comparison of the atlas backends; bakes five scenes four times each"]
fn atlas_backend_bake_report() {
    let env = |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_string());
    let density = env("REGIA_ATLAS_REPORT_DENSITY", "4");
    let samples = env("REGIA_ATLAS_REPORT_SAMPLES", "64");
    let tmp = project("lightmap_atlas_backends");
    let dir = &tmp.0;
    let sample = dir.join("sample");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../samples/render_lab/lightmap_room"),
        &sample,
    );
    let scenes: [(&str, &Path, &[&str]); 5] = [
        ("cornell", dir, &["cornell"]),
        ("quad-box", dir, &["quad-box"]),
        ("rolling-hills", dir, &["rolling-hills"]),
        ("gallery", dir, &["--scene", gallery::LEVEL]),
        (
            "lightmap room",
            &sample,
            &["--scene", "assets/levels/room.level.ron"],
        ),
    ];
    println!(
        "| Scene | Stitch | Backend | Charts | Chart fill | Atlas | Seam edges | Mean | Worst p95 | Max | s |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for (name, dir, scene) in scenes {
        for stitch in ["on", "off"] {
            for backend in AtlasBackend::ALL {
                let mut args = vec!["bake-lightmaps"];
                args.extend_from_slice(scene);
                args.extend_from_slice(&["--out", "report.flmap", "--backend", backend.name()]);
                args.extend_from_slice(&["--density", &density, "--samples", &samples]);
                args.extend_from_slice(&["--stitch", stitch]);
                let output = regia(dir, &args);
                let v = json_of(&output);
                assert!(output.status.success(), "{name} {backend}: {v}");
                let entries = v["seams"]["entries"].as_array().cloned().unwrap_or_default();
                let edges_of = |e: &Value| e["edges"].as_f64().unwrap_or(0.0);
                let edges: f64 = entries.iter().map(edges_of).sum();
                let mean: f64 = entries
                    .iter()
                    .map(|e| edges_of(e) * e["mean"].as_f64().unwrap_or(0.0))
                    .sum();
                let atlas = &v["atlas"];
                println!(
                    "| {name} | {stitch} | {backend} | {} | {:.3} | {}x{} | {edges} | {:.4} | {:.4} | {:.4} | {:.1} |",
                    atlas["charts"],
                    atlas["chart_fill"].as_f64().unwrap_or(f64::NAN),
                    atlas["width"],
                    atlas["height"],
                    mean / edges.max(1.0),
                    v["seams"]["p95"].as_f64().unwrap_or(f64::NAN),
                    v["seams"]["max"].as_f64().unwrap_or(f64::NAN),
                    v["seconds"]
                        .as_f64()
                        .or(v["report"]["seconds"].as_f64())
                        .unwrap_or(f64::NAN),
                );
            }
        }
    }
}
