// SPDX-License-Identifier: MPL-2.0
//! `regia terrain overview-bake --meshlayers` hides covered ground (KI-WD-024, ADR-10491).
//!
//! The CLI passes a cover predicate: the flag is accepted and a roofed map bakes with hidden
//! pixels. Behavior only: no PNG or hash pins.

use std::path::{Path, PathBuf};
use std::process::Command;

use regia_world_geom::cook::{CookInputs, GroundInput, cook};
use regia_world_geom::cooked::{CookedTile, CookedTriangle, TriKind};
use regia_world_geom::overview::{self, HIDDEN_RGB, SIGNAL_WHITE};

fn regia_cli() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_regia"))
}

/// A 32 m flat map at height 0 with a roof 7 m up over `[-10, 10]` (a triangle), cooked to bytes.
fn roofed_map() -> Vec<u8> {
    let input = GroundInput {
        lattice_n: 17,
        width_m: 32.0,
        offset_m: 0.0,
        step_m: 0.031_25,
        counts: vec![0; 17 * 17],
    };
    let mut file = cook(&CookInputs {
        document: b"(version: 1, ground_tile_cells: 16, layers: [])",
        ground: &input,
        terrain: None,
        read_file: &|_| Err("no sources".into()),
    })
    .expect("cook")
    .file;
    file.canonical.tiles = vec![CookedTile {
        origin_mm: [0, 0],
        triangles: vec![CookedTriangle {
            v: [
                [-10_000, 7000, -10_000],
                [0, 7000, 10_000],
                [10_000, 7000, -10_000],
            ],
            kind: TriKind::Roof,
            flags: 0,
            layer: 0,
            index: 0,
            section: None,
            material: 0,
        }],
    }];
    file.encode().expect("encode")
}

fn map_dir(root: &Path, size_m: f64) -> PathBuf {
    let map = root.join("roofed");
    std::fs::create_dir_all(&map).expect("map dir");
    let cells = 8;
    let grid = vec![vec![0.0; cells]; cells];
    std::fs::write(
        map.join("heightfield.json"),
        serde_json::json!({ "size_m": size_m, "cells": cells, "heights": grid }).to_string(),
    )
    .expect("heightfield");
    std::fs::write(map.join("layout.json"), r#"{"surface":"rock"}"#).expect("layout");
    std::fs::write(map.join("tunnels.json"), r#"{"portals":[{"x":1.0,"z":0.0}]}"#).expect("tunnels");
    map
}

fn bake(map: &Path, out: &Path, cooked: Option<&Path>) -> std::process::Output {
    let mut cmd = Command::new(regia_cli());
    cmd.args(["terrain", "overview-bake"])
        .arg(map)
        .arg("--out")
        .arg(out)
        .args(["--size", "64", "--contour-step", "0", "--force"]);
    if let Some(cooked) = cooked {
        cmd.arg("--meshlayers").arg(cooked);
    }
    cmd.output().expect("run regia")
}

fn overview_pixels(out: &Path) -> (usize, Vec<[u8; 3]>) {
    let bytes = std::fs::read(out.join("overview_roofed.png")).expect("overview png");
    let (side, pixels) = overview::decode_rgb_png(&bytes).expect("decode");
    (side as usize, pixels)
}

#[test]
fn overview_bake_with_meshlayers_hides_roofed_ground() {
    let root = regia_test_utils::unique_temp_dir("overview_bake_cover");
    let map = map_dir(&root, 32.0);
    let cooked = root.join("roofed.meshlayers");
    std::fs::write(&cooked, roofed_map()).expect("cooked file");

    let out = root.join("covered");
    let run = bake(&map, &out, Some(&cooked));
    assert!(
        run.status.success(),
        "overview-bake --meshlayers failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let (side, pixels) = overview_pixels(&out);
    let mask = overview::entrance_mask(side, 32.0, &[(1.0, 0.0)]);
    let mut hidden = 0usize;
    for py in 0..side {
        for px in 0..side {
            let i = py * side + px;
            let (x, z) = overview::pixel_world(px, py, 32.0, side);
            // Well inside the roof triangle (-10, -10), (0, 10), (10, -10): its sides are z = -10
            // and z = 10 - 2|x|; a 1.5 m margin keeps clear of the pixel spacing (about 0.5 m).
            let inside = z > -8.5 && z < 8.5 - 2.0 * x.abs();
            let outside = x.abs() > 11.0 || z.abs() > 11.0;
            if mask[i] {
                assert_eq!(pixels[i], SIGNAL_WHITE, "mouth pixel {px},{py} stays an entrance");
            } else if inside {
                assert_eq!(
                    pixels[i], HIDDEN_RGB,
                    "roofed pixel {px},{py} ({x}, {z}) is hidden"
                );
                hidden += 1;
            } else if outside {
                assert_ne!(pixels[i], HIDDEN_RGB, "open pixel {px},{py} ({x}, {z}) is drawn");
            }
        }
    }
    assert!(hidden > 0, "the roof hides some ground");

    // Without the flag the same map hides nothing (the earlier behavior, still the default).
    let plain = root.join("plain");
    let run = bake(&map, &plain, None);
    assert!(run.status.success());
    let (_, pixels) = overview_pixels(&plain);
    assert!(!pixels.contains(&HIDDEN_RGB));

    let _ = std::fs::remove_dir_all(root);
}

/// A cooked map that is not as wide as the directory's heightfield is an input error (exit 2).
#[test]
fn overview_bake_refuses_a_cooked_map_of_another_width() {
    let root = regia_test_utils::unique_temp_dir("overview_bake_cover_width");
    let map = map_dir(&root, 64.0);
    let cooked = root.join("roofed.meshlayers");
    std::fs::write(&cooked, roofed_map()).expect("cooked file");
    let run = bake(&map, &root.join("out"), Some(&cooked));
    assert_eq!(run.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("overview_bake_input"), "{stderr}");
    let junk = root.join("junk.meshlayers");
    std::fs::write(&junk, b"not cooked").expect("junk");
    let run = bake(&map, &root.join("out"), Some(&junk));
    assert_eq!(run.status.code(), Some(2));
    let _ = std::fs::remove_dir_all(root);
}
