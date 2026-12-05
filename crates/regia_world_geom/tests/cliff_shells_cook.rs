// SPDX-License-Identifier: MPL-2.0
//! ADR-8597: cliff shells in `<map>.meshlayers.ron` are render-only layers with a cover
//! mask. The cook writes no canonical triangle for them (`content_hash` does not move), counts their
//! cover windows on a budget of their own, and never turns them into hole shapes.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use regia_world_geom::checks::{only_ramp_facet_failures, waive_ramp_facets};
use regia_world_geom::compat::fixtures::for_map;
use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};
use regia_world_geom::cook::{CookError, CookInputs, CookOutput, GroundInput, MAX_SHELL_COVER_WINDOWS, cook};
use regia_world_geom::cooked::content_hash_of;
use regia_world_geom::meshlayers::MeshLayersDocument;
use regia_world_geom::passages::PassagesDocument;

/// Flat ground at -256 m, as the Stage A sampler sees it.
fn canyon_terrain() -> TerrainSampler {
    TerrainSampler::new(HeightGrid::square(4, vec![8192; 16]).unwrap(), 1280.0).with_zero_counts(16384)
}

/// The same flat ground as the sim lattice reads it (4 samples over 1280 m).
fn canyon_ground() -> GroundInput {
    GroundInput {
        lattice_n: 4,
        width_m: 1280.0,
        offset_m: -512.0,
        step_m: 1.0 / 32.0,
        counts: vec![8192; 16],
    }
}

/// Flat ground, 1025 samples over 1024 m (the terrain draw's 1 m lattice).
fn wide_ground() -> GroundInput {
    GroundInput {
        lattice_n: 1025,
        width_m: 1024.0,
        offset_m: 0.0,
        step_m: 1.0 / 32.0,
        counts: vec![0; 1025 * 1025],
    }
}

/// A render-only shell layer entry with a 9 x 13 cover at `at`.
fn shell_entry(id: &str, at: [f32; 2]) -> String {
    format!(
        "(id: \"{id}\", source: Gltf(path: \"shells/{id}.gltf\"), render_only: true, cover: Some((path: \"shells/{id}.cover\", size: (9, 13), origin_m: ({:.1}, {:.1}), cell_m: 4.0, hide: 0.6)))",
        at[0] - 16.0,
        at[1] - 24.0
    )
}

/// The cover bytes of [`shell_entry`]: a wall band in the middle three columns.
fn cover_bytes() -> Vec<u8> {
    (0..13 * 9)
        .map(|i| if (3..=5).contains(&(i % 9)) { 255 } else { 0 })
        .collect()
}

fn cook_doc(
    doc: &str,
    ground: &GroundInput,
    terrain: Option<&TerrainSampler>,
) -> Result<CookOutput, CookError> {
    let passages = PassagesDocument::from_layout(for_map("switchbacks").unwrap())
        .to_ron()
        .unwrap();
    let mut files: BTreeMap<String, Vec<u8>> =
        [("map.passages.ron".to_string(), passages.into_bytes())].into();
    for k in 0..80 {
        files.insert(format!("shells/shell_{k:02}.cover"), cover_bytes());
        files.insert(format!("shells/shell_{k:02}.gltf"), b"glb".to_vec());
    }
    files.insert("s.gltf".to_string(), b"glb".to_vec());
    let read = |p: &str| files.get(p).cloned().ok_or_else(|| format!("{p}: not found"));
    let run = |document: &str| {
        cook(&CookInputs {
            document: document.as_bytes(),
            ground,
            terrain,
            read_file: &read,
        })
    };
    // The cook refuses the two Switchbacks ramp facets (slope 1.58, limit 1.50) before it returns a
    // file. The shell assertions are unchanged. The waiver is the one the other cook tests on
    // this line use; it does not waive any other check.
    match run(doc) {
        Ok(out) => Ok(out),
        Err(CookError::Checks(report)) if only_ramp_facet_failures(&report) => {
            let waived = waive_ramp_facets(doc, &report).map_err(CookError::Document)?;
            run(&waived)
        }
        Err(error) => Err(error),
    }
}

#[test]
fn render_only_shell_adds_no_canonical_triangle() {
    let tubes = "(id: \"tubes\", source: Passages(path: \"map.passages.ron\"))";
    let base = format!("(version: 1, ground_tile_cells: 16, layers: [{tubes}])");
    let with_shell = format!(
        "(version: 1, ground_tile_cells: 16, layers: [{tubes}, {}])",
        shell_entry("shell_00", [100.0, 40.0])
    );
    let (ground, terrain) = (canyon_ground(), canyon_terrain());
    let a = cook_doc(&base, &ground, Some(&terrain)).unwrap();
    let b = cook_doc(&with_shell, &ground, Some(&terrain)).unwrap();
    assert_eq!(
        content_hash_of(&a.file.canonical).unwrap(),
        content_hash_of(&b.file.canonical).unwrap(),
        "a render-only shell moves content_hash"
    );
    assert_eq!(a.file.canonical, b.file.canonical);
    assert_eq!(b.report.layers.len(), 2);
    assert_eq!(b.report.layers[1].triangles, 0);
    assert_eq!(b.report.shells.len(), 1);
    assert_eq!(b.report.shells[0].id, "shell_00");
    assert_eq!(b.report.shells[0].hidden_nodes, 3 * 13);
    assert!(
        b.report.ground.mouths.iter().all(|m| m.layer == 0),
        "a shell cuts no mouth"
    );
    // The input hash does see the shell and its cover (the cook reruns when they change).
    assert_ne!(a.file.header.input_hash, b.file.header.input_hash);
}

#[test]
fn seventy_shells_cook_without_a_dropped_shape() {
    let shells: Vec<String> = (0..70u32)
        .map(|k| {
            let at = [-450.0 + (k % 10) as f32 * 95.0, -400.0 + (k / 10) as f32 * 120.0];
            shell_entry(&format!("shell_{k:02}"), at)
        })
        .collect();
    let doc = format!(
        "(version: 1, ground_tile_cells: 64, layers: [{}])",
        shells.join(", ")
    );
    let out = cook_doc(&doc, &wide_ground(), None).unwrap();
    assert_eq!(out.report.shells.len(), 70);
    assert!(
        out.report
            .shells
            .iter()
            .all(|s| s.hidden_nodes == 39 && s.cover_windows >= 1)
    );
    assert!(out.report.cover_windows >= 1 && out.report.cover_windows <= MAX_SHELL_COVER_WINDOWS);
    assert!(out.report.ground.mouths.is_empty(), "no shell becomes a hole");
    assert!(out.report.layers.iter().all(|l| l.triangles == 0));
    println!("70 shells: {} cover windows", out.report.cover_windows);
}

#[test]
fn shell_documents_are_checked() {
    let code = |doc: &str| cook_doc(doc, &canyon_ground(), None).map_err(|e| e.code()).err();
    // A cover on a layer that is not render-only.
    let not_ro = "(version: 1, layers: [(id: \"s\", source: Gltf(path: \"s.gltf\"), cover: Some((path: \"shells/shell_00.cover\", size: (9, 13), origin_m: (0.0, 0.0), cell_m: 4.0, hide: 0.6)))])";
    assert_eq!(code(not_ro), Some("meshlayers_invalid"));
    // A render-only layer that fills a hole.
    let fills = "(version: 1, layers: [(id: \"s\", source: Gltf(path: \"s.gltf\"), render_only: true, fills: [\"m\"])])";
    assert_eq!(code(fills), Some("meshlayers_invalid"));
    // A threshold out of range.
    let hide = "(version: 1, layers: [(id: \"s\", source: Gltf(path: \"s.gltf\"), render_only: true, cover: Some((path: \"shells/shell_00.cover\", size: (9, 13), origin_m: (0.0, 0.0), cell_m: 4.0, hide: 1.0)))])";
    assert_eq!(code(hide), Some("meshlayers_invalid"));
    // A cover file of the wrong size.
    let size = "(version: 1, layers: [(id: \"s\", source: Gltf(path: \"s.gltf\"), render_only: true, cover: Some((path: \"shells/shell_00.cover\", size: (9, 12), origin_m: (0.0, 0.0), cell_m: 4.0, hide: 0.6)))])";
    assert_eq!(code(size), Some("shell_cover_invalid"));
    // A missing cover file.
    let missing = "(version: 1, layers: [(id: \"s\", source: Gltf(path: \"s.gltf\"), render_only: true, cover: Some((path: \"nope.cover\", size: (9, 13), origin_m: (0.0, 0.0), cell_m: 4.0, hide: 0.6)))])";
    assert_eq!(code(missing), Some("input_missing"));
    // A render-only layer without a cover cooks (a shell that hides nothing).
    let bare = "(version: 1, layers: [(id: \"s\", source: Gltf(path: \"s.gltf\"), render_only: true)])";
    assert_eq!(code(bare), None);
    // Its source must exist: the input hash reads it.
    let gone = "(version: 1, layers: [(id: \"s\", source: Gltf(path: \"gone.glb\"), render_only: true)])";
    assert_eq!(code(gone), Some("input_missing"));
}

#[test]
fn shell_fields_round_trip_and_stay_out_of_old_documents() {
    let doc = format!(
        "(version: 1, layers: [(id: \"tubes\", source: Passages(path: \"map.passages.ron\")), {}])",
        shell_entry("shell_00", [0.0, 0.0])
    );
    let parsed = MeshLayersDocument::from_ron(&doc).unwrap();
    let text = parsed.to_ron().unwrap();
    assert_eq!(MeshLayersDocument::from_ron(&text).unwrap(), parsed);
    assert!(parsed.layers[1].render_only && parsed.layers[1].cover.is_some());
    // A layer that is not a shell writes neither field, so older documents read back unchanged.
    let tubes_only = MeshLayersDocument {
        layers: parsed.layers[..1].to_vec(),
        ..parsed.clone()
    };
    let text = tubes_only.to_ron().unwrap();
    assert!(
        !text.contains("render_only") && !text.contains("cover: "),
        "{text}"
    );
    assert_eq!(
        parsed.named_files(),
        [
            "map.passages.ron",
            "shells/shell_00.gltf",
            "shells/shell_00.cover"
        ]
    );
}
