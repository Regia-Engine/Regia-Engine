// SPDX-License-Identifier: MPL-2.0
//! ADR-10408: `ShellSettings.draw_meshes` and `enabled` hide render-only shell chunks without a
//! load. Canonical chunks stay visible. Residency and the chunk entity count do not move.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use regia_app::prelude::*;
use regia_asset::{
    AssetId, AssetTypeTag, COOKED_FORMAT_VERSION, CookedHeader, CpuMesh, cooked_file_name,
    encode_cooked_file, pack_importer_version,
};
use regia_scene::components::Visibility;
use regia_scene::stream_plan::{SourceId, SourceView};
use regia_scene::streaming::StreamViews;
use regia_terrain::{
    CdlodConfig, CookedChunkLod, CookedLayer, CookedLayerChunk, LayerChunkGrid, ShellCover, ShellLayer,
    ShellSettings, TerrainLayerChunk, TerrainLayerStream, TerrainMeshLayers, TerrainMeshLayersCooked,
};

fn write_mesh(dir: &Path, id: AssetId, at: [f32; 2]) {
    let mesh = CpuMesh {
        positions: vec![
            [at[0], 0.0, at[1]],
            [at[0] + 64.0, 0.0, at[1]],
            [at[0], 0.0, at[1] + 64.0],
        ],
        normals: vec![[0.0, 1.0, 0.0]; 3],
        uvs: vec![[0.0, 0.0]; 3],
        tangents: Vec::new(),
        indices: vec![0, 2, 1],
        ..Default::default()
    };
    let payload = mesh.to_postcard().expect("postcard");
    let header = CookedHeader {
        format_version: COOKED_FORMAT_VERSION,
        type_tag: AssetTypeTag::mesh_legacy_cpu().0,
        asset_id: id,
        importer_version: pack_importer_version(1, 0, 0),
        dependencies: vec![],
        payload_len: payload.len() as u64,
    };
    std::fs::write(
        dir.join(cooked_file_name(id)),
        encode_cooked_file(&header, &payload).expect("encode"),
    )
    .expect("write chunk mesh");
}

fn one_chunk(dir: &Path, id: &str, root: AssetId) -> Vec<CookedLayerChunk> {
    let mesh = AssetId::sub_asset(root, id);
    write_mesh(dir, mesh, [0.0, 0.0]);
    vec![CookedLayerChunk {
        x: 0,
        z: 0,
        bounds: [[0.0, 0.0, 0.0], [64.0, 1.0, 64.0]],
        lods: vec![CookedChunkLod {
            mesh,
            triangles: 1,
            bytes: 100,
            error_m: 0.0,
        }],
    }]
}

fn cooked(dir: &Path) -> TerrainMeshLayersCooked {
    let config = CdlodConfig::default();
    let grid = LayerChunkGrid::new(64.0, 0, config.grid_size, config.range_factor, [0.0, 0.0], 64.0);
    assert_eq!(grid.chunks_per_side(), 1);
    let root = AssetId::sub_asset(AssetId::default(), "adr-10408-shell-switch");
    let layer = |id: &str| CookedLayer {
        id: id.into(),
        map_layer: 0,
        cast_shadows: true,
        collider: false,
        material: String::new(),
        material_id: None,
        chunks: one_chunk(dir, id, root),
    };
    TerrainMeshLayersCooked {
        version: regia_terrain::mesh_layer::PRESENTATION_VERSION,
        chunk_importer: 0,
        grid,
        layers: vec![layer("rock"), layer("cliff")],
    }
}

fn app_with(settings: ShellSettings) -> App {
    let dir = regia_test_utils::unique_temp_dir("shell-draw-switch");
    let cooked = cooked(&dir);
    let mut stream = TerrainLayerStream::new(f32::INFINITY, u64::MAX);
    stream.fade_frames = 1;
    let mut layers = TerrainMeshLayers::new().with_presentation(cooked, Some(dir));
    let cover = ShellCover::new([2, 2], 4.0, [0.0, 0.0], vec![255, 255, 255, 255], 0.5).expect("cover");
    layers.push_shell(ShellLayer::new("cliff", cover).expect("shell"));
    let mut app = App::new();
    app.insert_resource(stream);
    app.insert_resource(settings);
    app.insert_resource(StreamViews(vec![SourceView::at(
        SourceId::Pin(1),
        [32.0, 0.0, 32.0],
    )]));
    app.add_systems(Update, regia_terrain::mesh_layer::stream::drive_layer_stream);
    app.world_mut().spawn(layers);
    app
}

fn chunk_count(app: &mut App) -> usize {
    let mut q = app.world_mut().query::<&TerrainLayerChunk>();
    q.iter(app.world()).len()
}

fn loads(app: &App) -> u64 {
    app.world().resource::<TerrainLayerStream>().stats().loads
}

/// `(layer index, hidden)`.
fn visibility(app: &mut App) -> Vec<(u16, bool)> {
    let mut q = app
        .world_mut()
        .query::<(&TerrainLayerChunk, Option<&Visibility>)>();
    let mut rows: Vec<(u16, bool)> = q
        .iter(app.world())
        .map(|(chunk, vis)| (chunk.layer, matches!(vis, Some(Visibility::Hidden))))
        .collect();
    rows.sort_by_key(|row| row.0);
    rows
}

fn assert_shell_hidden(rows: &[(u16, bool)], hidden: bool) {
    assert_eq!(rows.len(), 2, "one chunk per layer: {rows:?}");
    let rock = rows.iter().find(|row| row.0 == 0).expect("rock");
    let cliff = rows.iter().find(|row| row.0 == 1).expect("cliff");
    assert!(!rock.1, "the canonical chunk stays visible: {rows:?}");
    assert_eq!(cliff.1, hidden, "shell hidden={hidden}: {rows:?}");
}

/// Turning `draw_meshes` off and on hides only the shell chunk. The entity count and the load
/// counter stay put.
#[test]
fn draw_meshes_false_hides_shell_chunks_and_keeps_them_resident() {
    let mut app = app_with(ShellSettings::default());
    app.update();
    let entities = chunk_count(&mut app);
    let loaded = loads(&app);
    assert_eq!(entities, 2);
    assert!(loaded >= 1, "the coarsest LOD loaded once");
    assert_shell_hidden(&visibility(&mut app), false);

    app.insert_resource(ShellSettings {
        draw_meshes: false,
        ..ShellSettings::default()
    });
    app.update();
    assert_eq!(chunk_count(&mut app), entities);
    assert_eq!(loads(&app), loaded);
    assert_shell_hidden(&visibility(&mut app), true);

    app.insert_resource(ShellSettings::default());
    app.update();
    assert_eq!(chunk_count(&mut app), entities);
    assert_eq!(loads(&app), loaded);
    assert_shell_hidden(&visibility(&mut app), false);
}

/// `enabled: false` hides the shell meshes too. ADR-8597 hid only the cover.
#[test]
fn enabled_false_hides_the_shell_meshes_too() {
    let mut app = app_with(ShellSettings::default());
    app.update();
    let entities = chunk_count(&mut app);
    let loaded = loads(&app);
    assert_shell_hidden(&visibility(&mut app), false);

    app.insert_resource(ShellSettings {
        enabled: false,
        ..ShellSettings::default()
    });
    app.update();
    assert_eq!(chunk_count(&mut app), entities);
    assert_eq!(loads(&app), loaded);
    assert_shell_hidden(&visibility(&mut app), true);
}
