// SPDX-License-Identifier: MPL-2.0
//! `terrain-mesh-layers` v2 (ADR-10408): a v1 document reads as v2, a shell document round-trips,
//! and a passages file steps its family version without touching the layout version.

#![allow(clippy::unwrap_used)]

use regia_world_geom::compat::layout::{LAYOUT_VERSION, Passage, PassageKind, TunnelLayout};
use regia_world_geom::cook::{CookInputs, GroundInput, cook};
use regia_world_geom::cooked::content_hash_of;
use regia_world_geom::meshlayers::{MESH_LAYERS_FORMAT_VERSION, MeshLayersDocument};
use regia_world_geom::passages::PassagesDocument;

fn flat_ground() -> GroundInput {
    GroundInput {
        lattice_n: 4,
        width_m: 1280.0,
        offset_m: -512.0,
        step_m: 1.0 / 32.0,
        counts: vec![8192; 16],
    }
}

fn cook_text(doc: &str) -> [u8; 32] {
    let ground = flat_ground();
    let read = |path: &str| Err(format!("{path}: not found"));
    let out = cook(&CookInputs {
        document: doc.as_bytes(),
        ground: &ground,
        terrain: None,
        read_file: &read,
    })
    .unwrap_or_else(|e| panic!("cook: {e}"));
    content_hash_of(&out.file.canonical).unwrap()
}

/// A v1 document with no shells reads as the same v2 value, and cooking the v1 text and its v2
/// rewrite (the version number only) keeps `content_hash`.
#[test]
fn a_v1_meshlayers_document_reads_as_v2_without_shells() {
    let v1 = "(version: 1, layers: [])";
    let doc = MeshLayersDocument::from_ron(v1).unwrap();
    assert_eq!(doc, MeshLayersDocument::new());
    assert_eq!(doc.version, MESH_LAYERS_FORMAT_VERSION);
    assert!(doc.layers.is_empty());
    let v2 = format!("(version: {MESH_LAYERS_FORMAT_VERSION}, layers: [])");
    assert_eq!(cook_text(v1), cook_text(&v2));
    assert_ne!(v1, v2);
}

/// A v2 document reads at the current version, and the writer of a document with one canonical layer and
/// one render-only shell round-trips.
#[test]
fn a_v2_meshlayers_document_with_a_shell_round_trips() {
    let text = r#"(
        version: 2,
        layers: [
            (id: "rock", source: Gltf(path: "rock.glb")),
            (
                id: "north_wall",
                source: Gltf(path: "shells/north_wall.glb"),
                render_only: true,
                cover: Some((
                    path: "shells/north_wall.cover",
                    size: (8, 8),
                    origin_m: (0.0, 0.0),
                    cell_m: 4.0,
                    hide: 0.5,
                )),
            ),
        ],
    )"#;
    let doc = MeshLayersDocument::from_ron(text).unwrap();
    assert_eq!(doc.version, MESH_LAYERS_FORMAT_VERSION);
    assert!(!doc.layers[0].render_only);
    assert!(doc.layers[0].cover.is_none());
    assert!(doc.layers[1].render_only);
    assert_eq!(
        doc.layers[1].cover.as_ref().map(|c| c.path.as_str()),
        Some("shells/north_wall.cover")
    );
    let once = doc.to_ron().unwrap();
    let twice = MeshLayersDocument::from_ron(&once).unwrap().to_ron().unwrap();
    assert_eq!(once, twice);
}

fn demo_layout() -> TunnelLayout {
    TunnelLayout {
        map_id: "demo".into(),
        version: LAYOUT_VERSION,
        sample_step_m: 2.0,
        passages: vec![Passage {
            id: "core".into(),
            kind: PassageKind::Tube,
            width_m: 9.0,
            ceiling_m: 10.0,
            points: vec![[-40.0, -20.0, 0.0], [40.0, -20.0, 0.0]],
        }],
        openings: Vec::new(),
        junctions: Vec::new(),
        crawlways: Vec::new(),
    }
}

/// A v1 passages file reads as v2 with the same layout. The layout's own version stays put.
#[test]
fn a_v1_passages_file_reads_as_v2_unchanged() {
    let current = PassagesDocument::from_layout(demo_layout());
    assert_eq!(current.version, MESH_LAYERS_FORMAT_VERSION);
    assert_eq!(current.layout.version, LAYOUT_VERSION);
    let v2 = current.to_ron().unwrap();
    let v1 = v2.replacen(&format!("version: {MESH_LAYERS_FORMAT_VERSION}"), "version: 1", 1);
    assert!(
        v1.starts_with("(version: 1,") || v1.contains("version: 1"),
        "{v1}"
    );
    let read = PassagesDocument::from_ron(&v1).unwrap();
    assert_eq!(read, current);
    assert_eq!(read.layout.version, LAYOUT_VERSION);
    assert_eq!(read.version, MESH_LAYERS_FORMAT_VERSION);
}
