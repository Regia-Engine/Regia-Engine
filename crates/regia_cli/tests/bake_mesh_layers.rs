// SPDX-License-Identifier: MPL-2.0
//! Mesh layers in the GI bake (ADR-10060, plan W-09 joins item 3): a terrain's
//! `TerrainMeshLayers` reaches the `.bake.ron` export and the bake job, so tunnel interiors bake
//! their own light. CPU only: the export, the description parse and the job build (no trace).

use std::path::{Path, PathBuf};

use regia_agent::bake_export::{self, ExportOptions, NoMeshInfo};
use regia_app::prelude::World;
use regia_asset::AssetId;
use regia_pt::bake_desc::GiBakeDescription;
use regia_scene::level::LevelSettings;
use regia_terrain::mesh_layer::{BandMesh, BandVertex};
use regia_terrain::{
    CookedChunkLod, CookedLayer, CookedLayerChunk, LayerChunkGrid, LayerMouth, LayerReferencePiece,
    TerrainMeshLayers, TerrainMeshLayersCooked, chunk_lod_asset_id,
};

type Tri = [[f32; 3]; 3];

/// A square at height `y`, `s` metres from `(x0, z0)`, facing up or down.
fn quad(y: f32, x0: f32, z0: f32, s: f32, up: bool) -> Vec<Tri> {
    let (a, b, c, d) = ([x0, y, z0], [x0 + s, y, z0], [x0 + s, y, z0 + s], [x0, y, z0 + s]);
    if up {
        vec![[a, d, c], [a, c, b]]
    } else {
        vec![[a, b, c], [a, c, d]]
    }
}

fn write_mesh(dir: &Path, id: AssetId, triangles: Vec<Tri>) -> PathBuf {
    let piece = LayerReferencePiece {
        key: 0,
        hole: "fixture".into(),
        collar: false,
        triangles,
    };
    let bytes = regia_terrain::reference_piece_cooked_file(&piece, id).expect("fixture mesh");
    let path = dir.join(regia_asset::cooked_file_name(id));
    regia_test_utils::write_atomic(&path, &bytes).expect("write fixture mesh");
    path
}

fn mouth(hole: &str, open: bool, band: Vec<Tri>, collar: Vec<Tri>) -> LayerMouth {
    let mut vertices = Vec::new();
    let mut triangles = Vec::new();
    for t in &band {
        let base = vertices.len() as u32;
        for p in t {
            vertices.push(BandVertex {
                // The drawn position sits off LOD 0: the bake must take LOD 0.
                position: [p[0], p[1] + 0.25, p[2]],
                lod0: *p,
                ring: true,
            });
        }
        triangles.push([base, base + 1, base + 2]);
    }
    LayerMouth {
        hole: hole.into(),
        rings: Vec::new(),
        band: BandMesh { vertices, triangles },
        collar,
        throat: Vec::new(),
        body: Vec::new(),
        open,
    }
}

struct Fixture {
    project: PathBuf,
    desc: PathBuf,
    world: World,
}

/// A project with one terrain whose layer `tunnels` has two cooked chunks (a floor and a ceiling,
/// 2 triangles each), an open mouth `west` (band 2 triangles, collar 1) and a closed mouth `east`.
fn fixture(tag: &str) -> Fixture {
    let project = regia_test_utils::unique_temp_dir(tag);
    let cooked = project.join(".regia/cooked");
    std::fs::create_dir_all(&cooked).expect("cooked dir");
    let map = AssetId::sub_asset(AssetId::NIL, "maps/yard");
    let mut chunks = Vec::new();
    for (x, y, up) in [(0u32, -10.0f32, true), (1, -6.0, false)] {
        let id = chunk_lod_asset_id(map, "tunnels", x, 0, 0);
        let x0 = x as f32 * 16.0 - 32.0;
        write_mesh(&cooked, id, quad(y, x0, -32.0, 16.0, up));
        chunks.push(CookedLayerChunk {
            x,
            z: 0,
            bounds: [[x0, y, -32.0], [x0 + 16.0, y, -16.0]],
            lods: vec![CookedChunkLod {
                mesh: id,
                triangles: 2,
                bytes: 0,
                error_m: 0.0,
            }],
        });
    }
    let presentation = TerrainMeshLayersCooked {
        version: regia_terrain::mesh_layer::stream::PRESENTATION_VERSION,
        grid: LayerChunkGrid::new(64.0, 2, 32, 2.0, [-32.0, -32.0], 16.0),
        layers: vec![CookedLayer {
            id: "tunnels".into(),
            map_layer: 1,
            cast_shadows: true,
            collider: false,
            material: String::new(),
            material_id: None,
            chunks,
        }],
        chunk_importer: 0,
    };
    let mut layers = TerrainMeshLayers::new().with_presentation(presentation, Some(cooked));
    layers.push_mouth(mouth(
        "west",
        true,
        quad(0.0, -34.0, -30.0, 2.0, true),
        vec![[[-36.0, 0.0, -30.0], [-36.0, 0.0, -28.0], [-34.0, 0.0, -30.0]]],
    ));
    layers.push_mouth(mouth(
        "east",
        false,
        quad(0.0, 0.0, -30.0, 2.0, true),
        vec![[[0.0, 0.0, -30.0], [0.0, 0.0, -28.0], [2.0, 0.0, -30.0]]],
    ));
    let mut world = World::new();
    world.spawn(layers);
    let desc = project.join("bake/yard.bake.ron");
    Fixture { project, desc, world }
}

/// The terrain's layers export as static meshes: both chunks at LOD 0 (the cooked sub-assets)
/// and the open mouth's band and collar (cooked files written beside the description), and the
/// bake job places all of them. The closed mouth adds nothing. A second export writes nothing.
#[test]
fn mesh_layers_reach_the_bake_job() {
    let mut f = fixture("bake-mesh-layers");
    let statics = bake_export::collect_statics(&mut f.world).expect("collect");
    let options = ExportOptions::default();
    let export = bake_export::export(
        &statics,
        &LevelSettings::default(),
        &f.project,
        &f.desc,
        &options,
        &mut NoMeshInfo,
    )
    .expect("a level whose only statics are mesh layers exports");
    assert!(
        bake_export::write_export(&export, &f.desc, &options).expect("write"),
        "first write"
    );

    let text = std::fs::read_to_string(&f.desc).expect("description");
    let (desc, version) = GiBakeDescription::parse_versioned(&text).expect("parse");
    assert_eq!(version, 1, "no description shape change: .bake.ron stays v1");
    let ids: Vec<&str> = desc.meshes.iter().filter_map(|m| m.id.as_deref()).collect();
    assert_eq!(
        ids,
        [
            "terrain/meshlayers/tunnels/0_0/lod0",
            "terrain/meshlayers/tunnels/1_0/lod0",
            "terrain/west/band",
            "terrain/west/collar",
        ],
        "{text}"
    );
    for m in &desc.meshes {
        assert_eq!(m.layer.as_deref(), Some("setpiece"), "{text}");
        assert_eq!(
            m.material.as_ref().and_then(|o| o.albedo),
            Some(regia_terrain::layer_rock_albedo()),
            "a layer without a material bakes with the default rock: {text}"
        );
    }

    let base = f.desc.parent().expect("desc dir");
    let job = desc
        .build_with(base, &mut regia_pt::bake_meshes::CookedMeshLoader)
        .expect("the bake job builds from the export");
    let meshes = &job.plan.meshes;
    assert_eq!(
        (
            meshes.entries,
            meshes.sources,
            meshes.placements,
            meshes.triangles
        ),
        (4, 4, 4, 7),
        "2 chunks x 2 triangles, band 2, collar 1: {meshes:?}"
    );
    assert!(
        !job.plan.bricks.is_empty(),
        "the volume covers the layers: {:?}",
        job.plan
    );

    // Unchanged layers: the same text, the same pieces, nothing rewritten.
    let statics = bake_export::collect_statics(&mut f.world).expect("collect again");
    let again = bake_export::export(
        &statics,
        &LevelSettings::default(),
        &f.project,
        &f.desc,
        &options,
        &mut NoMeshInfo,
    )
    .expect("export again");
    assert_eq!(again.text, export.text);
    assert_eq!(again.input_hash, export.input_hash);
    assert!(!bake_export::write_export(&again, &f.desc, &options).expect("write again"));

    // Closing the open mouth drops its pieces and changes the inputs.
    let mut closed_any = false;
    for mut layers in f.world.query::<&mut TerrainMeshLayers>().iter_mut(&mut f.world) {
        closed_any |= layers.set_open("west", false);
    }
    assert!(closed_any, "the fixture's mouth closes");
    let statics = bake_export::collect_statics(&mut f.world).expect("collect closed");
    let closed = bake_export::export(
        &statics,
        &LevelSettings::default(),
        &f.project,
        &f.desc,
        &options,
        &mut NoMeshInfo,
    )
    .expect("export closed");
    assert_ne!(closed.input_hash, export.input_hash);
    let (desc, _) = GiBakeDescription::parse_versioned(&closed.text).expect("parse closed");
    assert_eq!(desc.meshes.len(), 2, "{}", closed.text);

    let _ = std::fs::remove_dir_all(&f.project);
}

/// A chunk file the cook did not write is an error naming the chunk, not a silently thinner bake.
#[test]
fn a_missing_chunk_file_is_named() {
    let mut f = fixture("bake-mesh-layers-missing");
    let gone = f
        .project
        .join(".regia/cooked")
        .join(regia_asset::cooked_file_name(chunk_lod_asset_id(
            AssetId::sub_asset(AssetId::NIL, "maps/yard"),
            "tunnels",
            1,
            0,
            0,
        )));
    std::fs::remove_file(&gone).expect("remove a chunk");
    let statics = bake_export::collect_statics(&mut f.world).expect("collect");
    let err = bake_export::export(
        &statics,
        &LevelSettings::default(),
        &f.project,
        &f.desc,
        &ExportOptions::default(),
        &mut NoMeshInfo,
    )
    .expect_err("a missing chunk file");
    assert_eq!(err.code, "export_mesh_layer_missing", "{err}");
    assert!(
        err.entity
            .as_deref()
            .is_some_and(|e| e.contains("meshlayers/tunnels/1_0/lod0")),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&f.project);
}
