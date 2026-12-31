// SPDX-License-Identifier: MPL-2.0
//! A 64 m map of rolling ground over one buried tube, closed at both ends: what the voxel cook tests cook.

use std::collections::BTreeMap;

use regia_world_geom::compat::layout::{LAYOUT_VERSION, Passage, PassageKind, SAMPLE_STEP_M, TunnelLayout};
use regia_world_geom::cook::{CookError, CookInputs, CookOutput, GroundInput, cook};
use regia_world_geom::meshlayers::MeshLayersDocument;
use regia_world_geom::passages::PassagesDocument;

/// Samples per side of the ground.
pub const SAMPLES: u32 = 129;
/// Width of the map, meters: half a meter per cell.
pub const WIDTH_M: f32 = 64.0;

/// A smooth wave of period 2 and height 1 out of parabolas: the four operations only, so every target agrees.
fn wave(u: f64) -> f64 {
    let p = u - 2.0 * (u / 2.0).floor();
    if p < 1.0 {
        4.0 * p * (1.0 - p)
    } else {
        4.0 * (p - 1.0) * (p - 2.0)
    }
}

/// The count of the ground sample `(i, j)`: slopes up to about 0.2, inside -1.5 m to 1.5 m.
pub fn ground_count(i: u32, j: u32) -> u16 {
    let at = |k: u32| (f64::from(k) - 64.0) * 0.5;
    let h = 0.9 * wave(at(i) / 22.0) + 0.6 * wave(at(j) / 28.0 + 0.5);
    ((h + 512.0) * 32.0).round_ties_even() as u16
}

/// The height of the ground sample `(i, j)`, meters.
pub fn ground_sample_m(i: u32, j: u32) -> f64 {
    f64::from(ground_count(i, j)) / 32.0 - 512.0
}

/// The ground lattice of the map.
pub fn ground() -> GroundInput {
    GroundInput {
        lattice_n: SAMPLES,
        width_m: WIDTH_M,
        offset_m: -512.0,
        step_m: 1.0 / 32.0,
        counts: (0..SAMPLES * SAMPLES)
            .map(|k| ground_count(k % SAMPLES, k / SAMPLES))
            .collect(),
    }
}

/// The document of the map: one `Passages` layer over [`files`].
pub fn document() -> MeshLayersDocument {
    MeshLayersDocument::from_ron(
        r#"(version: 1, ground_tile_cells: 16, layers: [(id: "tubes", source: Passages(path: "p.ron"))])"#,
    )
    .expect("the document parses")
}

/// The files the document names: the passages of a tube 9 m wide and 10 m high (the least the cook lets a
/// hull through), its floor at -14 m and its ceiling at -4 m, `half_length_m` to each side of the origin along z.
pub fn files(half_length_m: f32) -> BTreeMap<String, Vec<u8>> {
    let layout = TunnelLayout {
        map_id: "voxels".into(),
        version: LAYOUT_VERSION,
        sample_step_m: SAMPLE_STEP_M,
        passages: vec![Passage {
            id: "tube".into(),
            kind: PassageKind::Tube,
            width_m: 9.0,
            ceiling_m: 10.0,
            points: vec![[0.0, -14.0, -half_length_m], [0.0, -14.0, half_length_m]],
        }],
        openings: Vec::new(),
        junctions: Vec::new(),
        crawlways: Vec::new(),
    };
    let ron = PassagesDocument::from_layout(layout)
        .to_ron()
        .expect("the layout writes");
    BTreeMap::from([("p.ron".to_string(), ron.into_bytes())])
}

/// Cooks `doc` with `run`, which gets the inputs.
pub fn cook_with<T>(
    doc: &MeshLayersDocument,
    files: &BTreeMap<String, Vec<u8>>,
    run: impl FnOnce(&CookInputs<'_>) -> T,
) -> T {
    let ron = doc.to_ron().expect("the document writes");
    let ground = ground();
    let read = |path: &str| files.get(path).cloned().ok_or_else(|| format!("{path}: missing"));
    run(&CookInputs {
        document: ron.as_bytes(),
        ground: &ground,
        terrain: None,
        read_file: &read,
    })
}

/// Cooks `doc` with the default options.
pub fn cook_doc(
    doc: &MeshLayersDocument,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<CookOutput, CookError> {
    cook_with(doc, files, cook)
}

/// The hash as lower-case hex.
pub fn hex(hash: &blake3::Hash) -> String {
    hash.to_hex().to_string()
}
