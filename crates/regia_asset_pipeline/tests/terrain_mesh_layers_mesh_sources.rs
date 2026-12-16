// SPDX-License-Identifier: MPL-2.0
//! ADR-10738 (spec 26 § 2a.9, KI-WD-016): `Gltf` and `Collision` mesh-layer sources and the
//! blocker plugs of such a layer cook to canonical triangles, as `Volume` sources do since
//! ADR-10071.
//!
//! Fixtures are binary glTF files written by this test (no partner data): rock boxes under flat
//! synthetic ground, with node transforms (a translation, and a mirror that must keep the
//! winding).

// Test fixtures panic on a broken fixture.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use regia_asset::AssetId;
use regia_asset_pipeline::terrain_mesh_layers::{
    MaterialResolveError, MeshLayersCookError, MeshLayersCookOutcome, MeshLayersCookRequest, cook_mesh_layers,
};
use regia_terrain::CdlodConfig;
use regia_world_geom::cook::{GroundInput, provided_kind};
use regia_world_geom::cooked::TriKind;
use regia_world_geom::{BlockerId, SurfaceKind, WorldGeom, m_to_mm};

const WIDTH_M: f32 = 128.0;
const N: u32 = 257;

type Tri = [[f32; 3]; 3];

/// Flat ground at y = 0, a 0.5 m lattice.
fn flat_ground() -> GroundInput {
    GroundInput {
        lattice_n: N,
        width_m: WIDTH_M,
        offset_m: 0.0,
        step_m: 1.0 / 32.0,
        counts: vec![0; (N * N) as usize],
    }
}

/// The 12 triangles of a closed box, outward winding.
fn box_tris(min: [f32; 3], max: [f32; 3]) -> Vec<Tri> {
    let c = |i: usize| {
        [
            if i & 1 == 0 { min[0] } else { max[0] },
            if i & 2 == 0 { min[1] } else { max[1] },
            if i & 4 == 0 { min[2] } else { max[2] },
        ]
    };
    // Faces as corner quads (a, b, c, d), counter-clockwise seen from outside.
    let faces = [
        [0, 4, 6, 2], // -x
        [1, 3, 7, 5], // +x
        [0, 1, 5, 4], // -y
        [2, 6, 7, 3], // +y
        [0, 2, 3, 1], // -z
        [4, 5, 7, 6], // +z
    ];
    let mut out = Vec::new();
    for [a, b, cc, d] in faces {
        out.push([c(a), c(b), c(cc)]);
        out.push([c(a), c(cc), c(d)]);
    }
    out
}

/// One fixture node: name, translation, scale and its mesh's triangles (local space).
struct Node {
    name: &'static str,
    translation: [f32; 3],
    scale: [f32; 3],
    tris: Vec<Tri>,
}

/// A binary glTF: one mesh per node, positions and u32 indices in the binary chunk, every node a
/// root of scene 0.
fn glb(nodes: &[Node]) -> Vec<u8> {
    let mut bin: Vec<u8> = Vec::new();
    let mut accessors = Vec::new();
    let mut views = Vec::new();
    let mut meshes = Vec::new();
    let mut json_nodes = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        let points: Vec<[f32; 3]> = n.tris.iter().flatten().copied().collect();
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        let start = bin.len();
        for p in &points {
            for (k, &c) in p.iter().enumerate() {
                lo[k] = lo[k].min(c);
                hi[k] = hi[k].max(c);
                bin.extend_from_slice(&c.to_le_bytes());
            }
        }
        views.push(serde_json::json!({"buffer": 0, "byteOffset": start, "byteLength": bin.len() - start}));
        accessors.push(serde_json::json!({
            "bufferView": 2 * i, "componentType": 5126, "count": points.len(), "type": "VEC3",
            "min": lo, "max": hi
        }));
        let start = bin.len();
        for k in 0..points.len() as u32 {
            bin.extend_from_slice(&k.to_le_bytes());
        }
        views.push(serde_json::json!({"buffer": 0, "byteOffset": start, "byteLength": bin.len() - start}));
        accessors.push(serde_json::json!({
            "bufferView": 2 * i + 1, "componentType": 5125, "count": points.len(), "type": "SCALAR"
        }));
        meshes.push(
            serde_json::json!({"primitives": [{"attributes": {"POSITION": 2 * i}, "indices": 2 * i + 1}]}),
        );
        json_nodes.push(serde_json::json!({
            "name": n.name, "mesh": i, "translation": n.translation, "scale": n.scale
        }));
    }
    let roots: Vec<usize> = (0..nodes.len()).collect();
    let json = serde_json::json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": roots}],
        "nodes": json_nodes,
        "meshes": meshes,
        "accessors": accessors,
        "bufferViews": views,
        "buffers": [{"byteLength": bin.len()}],
    });
    let mut text = serde_json::to_vec(&json).unwrap();
    while !text.len().is_multiple_of(4) {
        text.push(b' ');
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let total = 12 + 8 + text.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&text);
    out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&bin);
    out
}

/// A node's triangles in the map frame: scale, then translate; a mirror (odd count of negative
/// scales) flips the winding back.
fn world(n: &Node) -> Vec<Tri> {
    let flip = !n.scale.iter().filter(|s| **s < 0.0).count().is_multiple_of(2);
    n.tris
        .iter()
        .map(|t| {
            let p = t.map(|v| [0, 1, 2].map(|k| v[k] * n.scale[k] + n.translation[k]));
            if flip { [p[0], p[2], p[1]] } else { p }
        })
        .collect()
}

/// A triangle as the cook keys it: its kind and its world millimetre vertices.
type Key = (u8, [[i32; 3]; 3]);

fn kind_byte(k: TriKind) -> u8 {
    k as u8
}

/// The fixture's expected canonical triangles (sorted) and their hash.
fn expected(tris: &[Tri], kind: Option<TriKind>) -> (Vec<Key>, String) {
    let mut keys: Vec<Key> = tris
        .iter()
        .map(|t| {
            let mm = t.map(|p| p.map(m_to_mm));
            (kind_byte(kind.unwrap_or_else(|| provided_kind(&mm))), mm)
        })
        .collect();
    keys.sort_unstable();
    let h = hash(&keys);
    (keys, h)
}

fn hash(keys: &[Key]) -> String {
    let mut h = blake3::Hasher::new();
    for (k, v) in keys {
        h.update(&[*k]);
        for c in v.iter().flatten() {
            h.update(&c.to_le_bytes());
        }
    }
    h.finalize().to_hex().to_string()
}

/// The cooked canonical triangles of `layer`, split into its own ones and its plug (`Blocker`)
/// ones, each sorted, and their hashes.
fn cooked(geom: &WorldGeom, layer: u16) -> (Vec<Key>, Vec<Key>) {
    let mut own = Vec::new();
    let mut plug = Vec::new();
    for (origin, t) in geom.cooked().triangles_sorted() {
        if t.layer != layer {
            continue;
        }
        let mm = t.v.map(|p| [origin[0] + p[0], p[1], origin[1] + p[2]]);
        if t.kind == TriKind::Blocker {
            plug.push((kind_byte(t.kind), mm));
        } else {
            own.push((kind_byte(t.kind), mm));
        }
    }
    own.sort_unstable();
    plug.sort_unstable();
    (own, plug)
}

struct Fixture {
    tag: &'static str,
    document: String,
    files: BTreeMap<&'static str, Vec<u8>>,
}

fn cook(f: &Fixture) -> (PathBuf, Result<MeshLayersCookOutcome, MeshLayersCookError>) {
    let dir = regia_test_utils::unique_temp_dir(f.tag);
    let ground = flat_ground();
    let out = dir.join("assets/maps/rock.meshlayers");
    let cooked = dir.join("cooked");
    let read = |p: &str| f.files.get(p).cloned().ok_or_else(|| format!("{p}: no file"));
    let req = MeshLayersCookRequest {
        document: f.document.as_bytes(),
        ground: &ground,
        terrain: None,
        read_file: &read,
        map_id: AssetId::sub_asset(AssetId::default(), f.tag),
        out_file: &out,
        cooked_dir: &cooked,
        cdlod: CdlodConfig::default(),
        origin: [0.0, 0.0],
        resolve_material: &|_| Err(MaterialResolveError::Missing),
    };
    let result = cook_mesh_layers(&req);
    (dir, result)
}

/// The `Gltf` fixture: a rock room (the collision node, translated) and a separate render node.
fn gltf_nodes() -> Vec<Node> {
    vec![
        Node {
            name: "render",
            translation: [0.0, 0.0, 0.0],
            scale: [1.0, 1.0, 1.0],
            tris: box_tris([-3.0, -9.0, -3.0], [3.0, -4.0, 3.0]),
        },
        Node {
            name: "rock",
            translation: [1.25, -6.0, -2.5],
            scale: [1.0, 1.0, 1.0],
            tris: box_tris([-2.0, -1.5, -3.0], [2.0, 1.5, 3.0]),
        },
    ]
}

/// The `Collision` fixture: a mirrored rock room, the whole scene.
fn collision_nodes() -> Vec<Node> {
    vec![Node {
        name: "collision",
        translation: [-4.5, -5.0, 3.25],
        scale: [-1.0, 1.0, 1.0],
        tris: box_tris([-1.0, -2.0, -6.0], [3.0, 1.0, 6.0]),
    }]
}

/// The blocker-plug fixture: a rock tube (whole scene) and a rubble node that is its plug.
fn plug_nodes() -> Vec<Node> {
    vec![
        Node {
            name: "tube",
            translation: [0.0, -5.0, 0.0],
            scale: [1.0, 1.0, 1.0],
            tris: box_tris([-2.0, -1.5, -10.0], [2.0, 1.5, 10.0]),
        },
        Node {
            name: "rubble",
            translation: [0.0, -5.5, 1.0],
            scale: [1.0, 1.0, 1.0],
            tris: box_tris([-1.5, -1.0, -2.0], [1.5, 1.0, 2.0]),
        },
    ]
}

fn fixtures() -> [Fixture; 3] {
    [
        Fixture {
            tag: "meshlayer-gltf-source",
            document: "(version: 1, layers: [(id: \"rock\", source: Gltf(path: \"rock.glb\", node: Some(\"render\"), collision_node: Some(\"rock\")))])".into(),
            files: BTreeMap::from([("rock.glb", glb(&gltf_nodes()))]),
        },
        Fixture {
            tag: "meshlayer-collision-source",
            document: "(version: 1, layers: [(id: \"rock\", source: Collision(path: \"rock.glb\", detail: (normal_displace: 0.0, noise_amplitude: 0.0, noise_scale: 0.9, seed: 7)))])".into(),
            files: BTreeMap::from([("rock.glb", glb(&collision_nodes()))]),
        },
        Fixture {
            tag: "meshlayer-blocker-plug",
            document: "(version: 1, layers: [(id: \"rock\", source: Gltf(path: \"rock.glb\"), blockers: [(passage: \"rubble\", from_s_m: 0.0, to_s_m: 4.0, initially_active: true)])])".into(),
            files: BTreeMap::from([("rock.glb", glb(&plug_nodes()))]),
        },
    ]
}

/// KI-WD-016: each source's canonical triangles are its fixture's, by hash; a plug's triangles are
/// its node's, kind `Blocker`, in a section of their own that `GeomState` flips. None of the
/// three is `cook_not_built`.
#[test]
fn gltf_collision_and_blocker_plug_cook_to_canonical_triangles() {
    let [gltf, collision, plug] = fixtures();
    let mut failures = Vec::new();

    // glTF: the collision node is canonical; the render node is not.
    let (dir, result) = cook(&gltf);
    match result {
        Err(e) => failures.push(format!("{}: {e} ({})", gltf.tag, e.code())),
        Ok(outcome) => {
            let nodes = gltf_nodes();
            let (want, want_hash) = expected(&world(&nodes[1]), None);
            let geom =
                WorldGeom::from_cooked(&std::fs::read(dir.join("assets/maps/rock.meshlayers")).unwrap())
                    .expect("loads");
            let (own, plug_tris) = cooked(&geom, 0);
            assert_eq!(own, want, "{}: canonical = the collision node", gltf.tag);
            assert_eq!(hash(&own), want_hash);
            assert!(plug_tris.is_empty());
            let report = outcome.report.expect("cooked");
            assert_eq!(report.layers[0].triangles, 12);
            assert!(!outcome.presentation.layers[0].chunks.is_empty(), "it is drawn");
            // The query reads the rock: its top (at -4.5 m) is the floor under a point over it.
            let hit = geom.surface_at(&geom.new_state(), 1.25, -2.5, -3.0, 0.0);
            let under = hit.under.expect("the rock's top");
            assert_eq!(under.kind, SurfaceKind::Floor, "{hit:?}");
            assert!((under.y + 4.5).abs() <= 1e-3, "{hit:?}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);

    // Collision: the whole scene, mirrored by its node with the winding kept.
    let (dir, result) = cook(&collision);
    match result {
        Err(e) => failures.push(format!("{}: {e} ({})", collision.tag, e.code())),
        Ok(_) => {
            let (want, want_hash) = expected(&world(&collision_nodes()[0]), None);
            let geom =
                WorldGeom::from_cooked(&std::fs::read(dir.join("assets/maps/rock.meshlayers")).unwrap())
                    .expect("loads");
            let (own, _) = cooked(&geom, 0);
            assert_eq!(own, want, "{}: canonical = the scene", collision.tag);
            assert_eq!(hash(&own), want_hash);
            let floors = own
                .iter()
                .filter(|(k, _)| *k == kind_byte(TriKind::Floor))
                .count();
            let roofs = own.iter().filter(|(k, _)| *k == kind_byte(TriKind::Roof)).count();
            assert_eq!((floors, roofs), (2, 2), "the mirror kept the outward winding");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);

    // Blocker plug: the rubble node is the plug, left out of the canonical tube.
    let (dir, result) = cook(&plug);
    match result {
        Err(e) => failures.push(format!("{}: {e} ({})", plug.tag, e.code())),
        Ok(outcome) => {
            let nodes = plug_nodes();
            let (want, want_hash) = expected(&world(&nodes[0]), None);
            let (want_plug, want_plug_hash) = expected(&world(&nodes[1]), Some(TriKind::Blocker));
            let geom =
                WorldGeom::from_cooked(&std::fs::read(dir.join("assets/maps/rock.meshlayers")).unwrap())
                    .expect("loads");
            let (own, plugged) = cooked(&geom, 0);
            assert_eq!(own, want, "{}: canonical = the tube", plug.tag);
            assert_eq!(hash(&own), want_hash);
            assert_eq!(plugged, want_plug, "{}: the plug = the rubble node", plug.tag);
            assert_eq!(hash(&plugged), want_plug_hash);
            let report = outcome.report.expect("cooked");
            assert_eq!(report.layers[0].plug_triangles, 12);
            assert_eq!(report.layers[0].sections, 1);
            let plugs = geom.blockers();
            assert_eq!(plugs.len(), 1);
            let section = &geom.cooked().sections[usize::from(plugs[0].section)];
            assert_eq!(section.source, "rock/rubble");
            assert_eq!(section.blocker, Some(plugs[0].id));
            assert_eq!(section.triangles, vec![plugs[0].triangles]);
            // Starts active; flips like a passage plug.
            let mut state = geom.new_state();
            assert!(state.blocker_active(BlockerId(0)));
            let g0 = state.generation();
            state.set_blocker(&geom, BlockerId(0), false).expect("flips");
            assert!(!state.blocker_active(BlockerId(0)));
            assert_ne!(state.generation(), g0);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);

    assert!(failures.is_empty(), "sources that did not cook: {failures:#?}");
}

/// An open-topped pit (floor and four walls, faces pointing into it) whose rim lies on the flat
/// ground: `size` metres square at `at`, `depth` deep.
fn pit_tris(at: [f32; 2], size: f32, depth: f32) -> Vec<Tri> {
    let (x0, z0, x1, z1) = (at[0], at[1], at[0] + size, at[1] + size);
    let y0 = -depth;
    let quad = |a: [f32; 3], b: [f32; 3], c: [f32; 3], d: [f32; 3]| [[a, b, c], [a, c, d]];
    let mut out = Vec::new();
    // Floor, facing up.
    out.extend(quad([x0, y0, z0], [x0, y0, z1], [x1, y0, z1], [x1, y0, z0]));
    // Walls, facing into the pit.
    out.extend(quad([x0, y0, z0], [x1, y0, z0], [x1, 0.0, z0], [x0, 0.0, z0]));
    out.extend(quad([x1, y0, z0], [x1, y0, z1], [x1, 0.0, z1], [x1, 0.0, z0]));
    out.extend(quad([x1, y0, z1], [x0, y0, z1], [x0, 0.0, z1], [x1, 0.0, z1]));
    out.extend(quad([x0, y0, z1], [x0, y0, z0], [x0, 0.0, z0], [x0, 0.0, z1]));
    out
}

/// A `Gltf` layer that fills a hole: its rim (a boundary loop on the ground) is the mouth. The
/// lattice is cut there and the query answers the pit floor, with open sky over it; a fill count
/// that does not match the rim loops, and a missing node, are refused with their codes.
#[test]
fn a_gltf_pit_fills_its_mouth_with_its_rim_loop() {
    let pit = Node {
        name: "pit",
        translation: [0.0, 0.0, 0.0],
        scale: [1.0, 1.0, 1.0],
        tris: pit_tris([-1.75, -2.25], 4.0, 3.0),
    };
    let file = glb(&[pit]);
    let fixture = |tag: &'static str, layer: &str| Fixture {
        tag,
        document: format!("(version: 1, layers: [{layer}])"),
        files: BTreeMap::from([("pit.glb", file.clone())]),
    };
    let ok = fixture(
        "meshlayer-gltf-pit",
        "(id: \"pit\", source: Gltf(path: \"pit.glb\"), fills: [\"pit_mouth\"])",
    );
    let (dir, result) = cook(&ok);
    let outcome = result.unwrap_or_else(|e| panic!("pit cook: {e} ({})", e.code()));
    let report = outcome.report.expect("cooked");
    let mouth = report
        .ground
        .mouths
        .iter()
        .find(|m| m.id == "pit_mouth")
        .expect("the filled mouth is cut");
    assert!(mouth.cut_triangles > 0, "the rim cuts lattice triangles");
    assert_eq!(mouth.rings.len(), 1, "one ring");
    let geom = WorldGeom::from_cooked(&std::fs::read(dir.join("assets/maps/rock.meshlayers")).unwrap())
        .expect("loads");
    let hit = geom.surface_at(&geom.new_state(), 0.25, -0.25, 0.5, 0.0);
    let under = hit.under.expect("a floor under the mouth");
    assert_eq!(
        under.kind,
        SurfaceKind::Floor,
        "the pit floor, not the ground: {hit:?}"
    );
    assert!(
        (under.y + 3.0).abs() <= 0.05,
        "pit floor at {} (want -3)",
        under.y
    );
    assert!(hit.over.is_none(), "open sky over the mouth: {hit:?}");
    let _ = std::fs::remove_dir_all(&dir);

    let two = fixture(
        "meshlayer-gltf-pit-two",
        "(id: \"pit\", source: Gltf(path: \"pit.glb\"), fills: [\"a\", \"b\"])",
    );
    let (dir, result) = cook(&two);
    assert_eq!(result.err().map(|e| e.code()), Some("meshlayers_mesh_mouths"));
    let _ = std::fs::remove_dir_all(&dir);
    let missing = fixture(
        "meshlayer-gltf-pit-node",
        "(id: \"pit\", source: Gltf(path: \"pit.glb\", collision_node: Some(\"gone\")))",
    );
    let (dir, result) = cook(&missing);
    assert_eq!(result.err().map(|e| e.code()), Some("meshlayers_mesh_source"));
    let _ = std::fs::remove_dir_all(&dir);
    let displaced = fixture(
        "meshlayer-collision-displaced",
        "(id: \"pit\", source: Collision(path: \"pit.glb\", detail: (normal_displace: 0.02, noise_amplitude: 0.0, noise_scale: 0.9, seed: 7)))",
    );
    let (dir, result) = cook(&displaced);
    assert_eq!(
        result.err().map(|e| e.code()),
        Some("cook_not_built"),
        "displaced detail is not built"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let over = fixture(
        "meshlayer-collision-default-detail",
        "(id: \"pit\", source: Collision(path: \"pit.glb\"))",
    );
    let (dir, result) = cook(&over);
    assert_eq!(
        result.err().map(|e| e.code()),
        Some("render_off_collision"),
        "spec 26 § 2a.9: the default 0.05 + 0.12 m detail is off the collision surface"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
