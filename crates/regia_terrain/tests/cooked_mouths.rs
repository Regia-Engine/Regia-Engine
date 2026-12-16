// SPDX-License-Identifier: MPL-2.0
//! A level whose `<map>.meshlayers` holds cooked mouths (ADR-14800): the level load reads the
//! mouths back from the cooked cut, so the drawn lattice cut is the canonical cut cell for cell and
//! the holes mask names every mouth. Its pre-cooked chunks stream with their canonical section cells.
//!
//! Fixtures: the Switchbacks tunnel layout (`regia_world_geom`'s `fixtures` feature) cooked over
//! flat synthetic ground; the level's heightfield is a flat map on the same 1025-vertex lattice.
//! The streamed chunk meshes are original single triangles.

// Test fixtures panic on a broken fixture.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use regia_asset::{AssetId, AssetTypeTag, CookedHeader, CpuMesh, MetaSidecar, pack_importer_version};
use regia_scene::components::VisCell;
use regia_scene::level::LevelTerrain;
use regia_scene::stream_plan::{SourceId, SourceView};
use regia_scene::streaming::StreamViews;
use regia_terrain::{
    CdlodConfig, CookedChunkLod, CookedLayer, CookedLayerChunk, HolesMask, LayerChunkCells, LayerChunkGrid,
    NamedHole, TerrainLayerChunk, TerrainLayerStream, TerrainMap, TerrainMeshLayersCooked, holes_ron_path,
    load_level_terrain,
};
use regia_world_geom::checks::{only_ramp_facet_failures, waive_ramp_facets};
use regia_world_geom::compat::fixtures::for_map;
use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};
use regia_world_geom::cook::{CookError, CookInputs, CookOutput, GroundInput, cook};
use regia_world_geom::cooked::TriKind;
use regia_world_geom::cut::{centroid3, cut_set_of};
use regia_world_geom::ground::{GroundLattice, vertex_m};
use regia_world_geom::passages::PassagesDocument;

const LAYERS: &str = include_str!("fixtures/ground.terrain.layers.ron");
/// 1025 vertices over 1280 m: the cooked lattice and the level's sample grid.
const N: u32 = 1025;
const WIDTH_M: f32 = 1280.0;
const LEVEL: &str = "maps/arena.level.ron";

fn cook_switchbacks() -> CookOutput {
    let terrain =
        TerrainSampler::new(HeightGrid::square(4, vec![8192; 16]).unwrap(), WIDTH_M).with_zero_counts(16384);
    let ground = GroundInput {
        lattice_n: N,
        width_m: WIDTH_M,
        offset_m: -512.0,
        step_m: 1.0 / 32.0,
        counts: vec![8192; (N * N) as usize],
    };
    let layout = for_map("switchbacks").unwrap();
    let mouths = regia_world_geom::cut::passage_mouths(&layout, &layout.sample(Some(&terrain)));
    let fills: Vec<String> = mouths.iter().map(|m| format!("{:?}", m.id)).collect();
    let doc = format!(
        "(version: 1, ground_tile_cells: 64, layers: [(id: \"tubes\", source: Passages(path: \"p\"), fills: [{}])])",
        fills.join(", ")
    );
    let passages = PassagesDocument::from_layout(layout).to_ron().unwrap();
    let read = |_: &str| Ok(passages.clone().into_bytes());
    let run = |document: &str| {
        cook(&CookInputs {
            document: document.as_bytes(),
            ground: &ground,
            terrain: Some(&terrain),
            read_file: &read,
        })
    };
    // ADR-8359: a test cook waives the known ramp facets by hash and recooks.
    match run(&doc) {
        Err(CookError::Checks(report)) if only_ramp_facet_failures(&report) => {
            run(&waive_ramp_facets(&doc, &report).unwrap())
        }
        other => other,
    }
    .unwrap()
}

/// A project with a flat `N`×`N` heightfield over `WIDTH_M`, the level `maps/arena.level.ron` and
/// `bytes` as its `maps/arena.meshlayers`.
fn project(tag: &str, bytes: &[u8]) -> (PathBuf, PathBuf, PathBuf) {
    let root = regia_test_utils::unique_temp_dir(tag);
    let assets = root.join("assets");
    let cooked = root.join("cooked");
    std::fs::create_dir_all(assets.join("maps/arena")).unwrap();
    std::fs::create_dir_all(&cooked).unwrap();
    let layers = assets.join("maps/arena/terrain.layers.ron");
    std::fs::write(&layers, LAYERS).unwrap();
    let map_id = AssetId::new_random();
    std::fs::write(
        regia_asset::meta_path_for(&layers),
        MetaSidecar::new("terrain", map_id).to_ron_string().unwrap(),
    )
    .unwrap();
    let map = TerrainMap::from_heights(N, N, vec![0.0; (N * N) as usize], WIDTH_M, 40.0, 0.0).unwrap();
    let tiled = regia_terrain::cook_all_tiles(&map, 32).unwrap();
    let id = regia_terrain::stream::heightfield_asset_id(map_id);
    let payload = postcard::to_allocvec(&tiled).unwrap();
    let header = CookedHeader {
        format_version: regia_asset::COOKED_FORMAT_VERSION,
        type_tag: regia_core::id::TypePathHash::of(regia_terrain::stream::TILED_HEIGHTFIELD_TYPE_PATH),
        asset_id: id,
        importer_version: 1,
        dependencies: Vec::new(),
        payload_len: payload.len() as u64,
    };
    std::fs::write(
        cooked.join(regia_asset::cooked_file_name(id)),
        regia_asset::encode_cooked_file(&header, &payload).unwrap(),
    )
    .unwrap();
    std::fs::write(
        assets.join(LEVEL),
        "SceneFile(\n    format_version: 12,\n    entities: [],\n    resources: {},\n)",
    )
    .unwrap();
    std::fs::write(assets.join("maps/arena.meshlayers"), bytes).unwrap();
    (root, assets, cooked)
}

fn block() -> LevelTerrain {
    LevelTerrain {
        layers: "maps/arena/terrain.layers.ron".into(),
        map: String::new(),
        world_width_m: Some(WIDTH_M),
        height_scale_m: 40.0,
        height_offset_m: 0.0,
        ..Default::default()
    }
}

fn centroid_m(l: &regia_world_geom::cooked::LatticeConstants, i: u32, j: u32, t: u8) -> (f32, f32) {
    let c = centroid3(l, i, j, t);
    ((c[0] as f64 / 3000.0) as f32, (c[1] as f64 / 3000.0) as f32)
}

/// PO-208: the level load gives the cooked layers their mouths, so `lattice_hole_cut` on the
/// level's map cuts exactly the canonical cut cells (every cut lattice triangle, and no uncut one
/// within four cells of a ring), and the holes mask holds one open named hole per mouth that
/// contains every cut cell. A named hole the holes file closes keeps its flag: that mouth is
/// closed and its cells are not cut.
#[test]
fn cooked_mouths_cut_the_canonical_cells() {
    let out = cook_switchbacks();
    let c = &out.file.canonical;
    let l = c.lattice;
    let cells = l.cells();
    let lg = GroundLattice::new(c);
    let canonical = cut_set_of(&l, &c.cut_bitmaps);
    assert!(!canonical.is_empty());
    let bytes = out.file.encode().unwrap();
    let (root, assets, cooked) = project("cooked_mouths_level", &bytes);

    let load = load_level_terrain(&assets, &cooked, LEVEL, Some(&block())).unwrap();
    let terrain = load.terrain.as_ref().expect("the level's terrain");
    assert_eq!((terrain.map.width(), terrain.map.height()), (N, N));
    let layers = load.mesh_layers.as_ref().expect("the cooked layers load");
    let ids: BTreeSet<&str> = layers.mouths().iter().map(|m| m.hole.as_str()).collect();
    let cook_ids: BTreeSet<&str> = out.report.ground.mouths.iter().map(|m| m.id.as_str()).collect();
    assert!(!ids.is_empty(), "the layers have mouths");
    assert!(ids.is_subset(&cook_ids), "{ids:?} are cooked mouth ids");
    // A cook mouth with its own rings comes back with them, at the lattice vertices' world XZ.
    for m in &out.report.ground.mouths {
        let Some(back) = layers.mouth(&m.id) else {
            continue;
        };
        for ring in &m.rings {
            let want: Vec<[f32; 2]> = ring
                .iter()
                .map(|&(i, j)| [vertex_m(&l, i), vertex_m(&l, j)])
                .collect();
            if let Some(got) = back
                .rings
                .iter()
                .find(|r| r.iter().map(|p| [p[0], p[2]]).collect::<Vec<_>>() == want)
            {
                assert!(got.iter().all(|p| p[1].is_finite()));
            }
        }
        assert!(back.open);
    }

    let cut = layers
        .lattice_hole_cut(&terrain.map)
        .expect("the open mouths cut the lattice");
    for &(j, i, t) in &canonical {
        let (x, z) = centroid_m(&l, i, j, t);
        assert!(cut.cuts(x, z), "canonical cut cell ({i},{j},{t}) is cut");
    }
    let mut lo = [u32::MAX; 2];
    let mut hi = [0u32; 2];
    for &(i, j) in out.report.ground.rings.iter().flatten() {
        lo = [lo[0].min(i), lo[1].min(j)];
        hi = [hi[0].max(i), hi[1].max(j)];
    }
    let (mut checked, mut mismatches) = (0u32, Vec::new());
    for j in lo[1].saturating_sub(4)..(hi[1] + 4).min(cells) {
        for i in lo[0].saturating_sub(4)..(hi[0] + 4).min(cells) {
            for t in 0..2u8 {
                let (x, z) = centroid_m(&l, i, j, t);
                checked += 1;
                if cut.cuts(x, z) != lg.is_cut(i, j, t) {
                    mismatches.push((i, j, t));
                }
            }
        }
    }
    println!(
        "{} mouths, {} canonical cut triangles, {checked} lattice triangles checked, {} mismatches",
        ids.len(),
        canonical.len(),
        mismatches.len()
    );
    assert!(
        mismatches.is_empty(),
        "{:?}",
        &mismatches[..mismatches.len().min(12)]
    );

    let holes = load.holes.as_ref().expect("the mouths' named holes");
    for id in &ids {
        let h = holes
            .named_hole(id)
            .unwrap_or_else(|| panic!("named hole `{id}`"));
        assert!(h.open);
    }
    for &(j, i, t) in &canonical {
        let (x, z) = centroid_m(&l, i, j, t);
        assert!(
            holes.contains(x, z),
            "the holes mask holds cut cell ({i},{j},{t})"
        );
    }
    assert_eq!(
        terrain.holes.as_ref(),
        Some(holes),
        "the terrain draws the same mask"
    );

    // The holes file closes one mouth: the load keeps that flag on the hole and the mouth.
    let closed = (*ids.iter().next().unwrap()).to_owned();
    let mut authored = HolesMask::default();
    let shape = holes.named_hole(&closed).unwrap().shape.clone();
    authored
        .set_named(NamedHole {
            id: closed.clone(),
            open: false,
            shape,
        })
        .unwrap();
    std::fs::write(
        holes_ron_path(&assets.join(LEVEL)),
        authored.to_holes_ron().unwrap(),
    )
    .unwrap();
    let again = load_level_terrain(&assets, &cooked, LEVEL, Some(&block())).unwrap();
    let layers = again.mesh_layers.as_ref().unwrap();
    assert!(
        !layers.mouth(&closed).unwrap().open,
        "`{closed}` follows the holes file"
    );
    assert!(!again.holes.as_ref().unwrap().named_hole(&closed).unwrap().open);
    let map = &again.terrain.as_ref().unwrap().map;
    if let Some(cut) = layers.lattice_hole_cut(map) {
        assert!(
            cut.hole(&closed).is_none(),
            "a closed mouth has no lattice window"
        );
    }
    assert_ne!(again.digest(), load.digest(), "the holes are part of the digest");
    let _ = std::fs::remove_dir_all(&root);
}

/// 64 m chunks over a 2048 m quadtree centred on the 1280 m map.
fn chunk_grid() -> LayerChunkGrid {
    let config = CdlodConfig::default();
    LayerChunkGrid::new(
        2048.0,
        5,
        config.grid_size,
        config.range_factor,
        [WIDTH_M * 0.5, WIDTH_M * 0.5],
        64.0,
    )
}

/// The cells the presentation cook's binning gives each chunk: a canonical triangle (not a
/// blocker, three distinct vertices) goes to the chunk its metre XZ centroid is in, and adds
/// visibility cell `section + 1`, or marks the chunk as holding unsectioned triangles.
fn expected_cells(
    c: &regia_world_geom::cooked::WorldGeomCooked,
    grid: &LayerChunkGrid,
) -> BTreeMap<(u16, u32, u32), (BTreeSet<u16>, bool)> {
    let mut out: BTreeMap<(u16, u32, u32), (BTreeSet<u16>, bool)> = BTreeMap::new();
    for tile in &c.tiles {
        for t in &tile.triangles {
            if t.kind == TriKind::Blocker || t.v[0] == t.v[1] || t.v[1] == t.v[2] || t.v[0] == t.v[2] {
                continue;
            }
            let x = t.v.map(|p| regia_world_geom::mm_to_m(tile.origin_mm[0], p[0]));
            let z = t.v.map(|p| regia_world_geom::mm_to_m(tile.origin_mm[1], p[2]));
            let Some((cx, cz)) = grid.chunk_at([(x[0] + x[1] + x[2]) / 3.0, (z[0] + z[1] + z[2]) / 3.0])
            else {
                continue;
            };
            let e = out.entry((t.layer, cz, cx)).or_default();
            match t.section {
                Some(s) => {
                    e.0.insert(s + 1);
                }
                None => e.1 = true,
            }
        }
    }
    out
}

/// A one-triangle legacy CPU mesh at chunk `(x, z)` of `grid`, cooked into `dir` as `id`.
fn write_chunk_mesh(dir: &Path, id: AssetId, grid: &LayerChunkGrid, x: u32, z: u32) {
    let (mx, mz, size) = grid.chunk_rect(x, z);
    let mesh = CpuMesh {
        positions: vec![[mx, 0.0, mz], [mx + size, 0.0, mz], [mx, 0.0, mz + size]],
        normals: vec![[0.0, 1.0, 0.0]; 3],
        uvs: vec![[0.0, 0.0]; 3],
        tangents: Vec::new(),
        indices: vec![0, 2, 1],
        ..Default::default()
    };
    let payload = mesh.to_postcard().unwrap();
    let header = CookedHeader {
        format_version: regia_asset::COOKED_FORMAT_VERSION,
        type_tag: AssetTypeTag::mesh_legacy_cpu().0,
        asset_id: id,
        importer_version: pack_importer_version(1, 0, 0),
        dependencies: vec![],
        payload_len: payload.len() as u64,
    };
    std::fs::write(
        dir.join(regia_asset::cooked_file_name(id)),
        regia_asset::encode_cooked_file(&header, &payload).unwrap(),
    )
    .unwrap();
}

/// PO-209: a level whose `<map>.meshlayers` has pre-cooked chunks streams them through
/// `load_level_terrain` and `TerrainLayerStream`, and every streamed chunk entity carries its
/// canonical section cells: `LayerChunkCells` equal to the cells of the canonical triangles the
/// cook bins into that chunk, and `VisCell(cell)` exactly when all of them are in one section.
#[test]
fn streamed_chunks_carry_their_section_cells() {
    let mut out = cook_switchbacks();
    let grid = chunk_grid();
    let expected = expected_cells(&out.file.canonical, &grid);
    assert!(
        expected.values().any(|(cells, _)| !cells.is_empty()),
        "the tubes have sectioned triangles"
    );
    let map_root = AssetId::sub_asset(AssetId::default(), "po-209-chunk-cells");
    let layer_count = expected.keys().map(|k| k.0).max().unwrap() + 1;
    let presentation = TerrainMeshLayersCooked {
        version: regia_terrain::mesh_layer::PRESENTATION_VERSION,
        chunk_importer: 0,
        grid,
        layers: (0..layer_count)
            .map(|li| CookedLayer {
                id: format!("layer{li}"),
                map_layer: 0,
                cast_shadows: true,
                collider: false,
                material: String::new(),
                material_id: None,
                chunks: expected
                    .keys()
                    .filter(|k| k.0 == li)
                    .map(|&(_, z, x)| CookedLayerChunk {
                        x,
                        z,
                        bounds: [[0.0; 3], [1.0; 3]],
                        lods: vec![CookedChunkLod {
                            mesh: AssetId::sub_asset(map_root, &format!("{li}/{x}_{z}")),
                            triangles: 1,
                            bytes: 100,
                            error_m: 0.0,
                        }],
                    })
                    .collect(),
            })
            .collect(),
    };
    out.file.chunks = presentation.encode().unwrap();
    let bytes = out.file.encode().unwrap();
    let (root, assets, cooked) = project("cooked_chunk_cells", &bytes);
    for layer in &presentation.layers {
        for ch in &layer.chunks {
            write_chunk_mesh(&cooked, ch.lods[0].mesh, &presentation.grid, ch.x, ch.z);
        }
    }

    let mut load = load_level_terrain(&assets, &cooked, LEVEL, Some(&block())).unwrap();
    let layers = load.mesh_layers.take().expect("the cooked layers load");
    assert!(layers.presentation().is_some(), "the chunk section loads");
    let mut app = App::new();
    app.insert_resource(TerrainLayerStream::new(f32::INFINITY, u64::MAX));
    app.insert_resource(StreamViews(vec![SourceView::at(
        SourceId::Pin(1),
        [f64::from(WIDTH_M) * 0.5, 0.0, f64::from(WIDTH_M) * 0.5],
    )]));
    app.add_systems(Update, regia_terrain::mesh_layer::stream::drive_layer_stream);
    app.world_mut().spawn(layers);
    app.update();
    app.update();

    let mut q = app
        .world_mut()
        .query::<(&TerrainLayerChunk, Option<&VisCell>, Option<&LayerChunkCells>)>();
    let (mut seen, mut tagged, mut multi) = (BTreeSet::new(), 0u32, 0u32);
    for (chunk, vis, cells) in q.iter(app.world()) {
        let key = (chunk.layer, chunk.node.z, chunk.node.x);
        let (want_cells, unsectioned) = expected
            .get(&key)
            .unwrap_or_else(|| panic!("chunk {key:?} was cooked"));
        let want = LayerChunkCells {
            cells: want_cells.iter().copied().collect(),
            unsectioned: *unsectioned,
        };
        assert_eq!(cells, Some(&want), "chunk {key:?} carries its section cells");
        // Written out here rather than read from `LayerChunkCells::vis_cell`, the code under test.
        let one_cell = match (want_cells.len(), *unsectioned) {
            (1, false) => want_cells.first().copied(),
            _ => None,
        };
        assert_eq!(
            vis.map(|v| v.0),
            one_cell,
            "chunk {key:?}: VisCell only for a one-section chunk"
        );
        tagged += u32::from(vis.is_some());
        multi += u32::from(want.cells.len() > 1 || (*unsectioned && !want.cells.is_empty()));
        seen.insert(key);
    }
    let stream = app.world().resource::<TerrainLayerStream>();
    println!(
        "{} chunks streamed, {tagged} with a VisCell, {multi} spanning several cells",
        seen.len()
    );
    assert_eq!(
        seen.len(),
        expected.len(),
        "every cooked chunk streams within an infinite radius"
    );
    assert!(tagged > 0, "some chunks lie in one section");
    assert!(multi > 0, "some chunks span several cells and stay untagged");
    assert_eq!(stream.cell_tagged(), tagged);
    let _ = std::fs::remove_dir_all(&root);
}
