// SPDX-License-Identifier: MPL-2.0
//! Voxel volumes in the mesh-layer cook (spec 122 § 11.2 item 7, ADR-16872): `<map>.voxfield` beside the cooked
//! file, its up-to-date check, the project's cap, and the volume's rectangle as a render hole.

// Test fixtures panic on a broken fixture.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../regia_world_geom/tests/voxel_map/mod.rs"]
#[allow(dead_code)]
mod voxel_map;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_asset::AssetId;
use regia_asset_pipeline::terrain_mesh_layers::{
    MaterialResolveError, MeshLayersCookError, MeshLayersCookOutcome, MeshLayersCookRequest,
    cook_mesh_layers_with_voxel_cap, voxfield_path,
};
use regia_terrain::{CdlodConfig, HoleShape};
use regia_voxel_core::{CsgMode, DEFAULT_FIELD_CAP_BYTES, Op, OpLog, Shape, VoxelField};
use regia_world_geom::CookedMeshLayers;
use regia_world_geom::cut::centroid3;
use regia_world_geom::meshlayers::MeshLayersDocument;
use regia_world_geom::voxel_source::VoxelVolumeSource;
use regia_world_geom::voxel_table::{DomainRect, volume_cuts};

struct Map {
    dir: PathBuf,
    doc: MeshLayersDocument,
    files: BTreeMap<String, Vec<u8>>,
}

impl Map {
    fn new(tag: &str) -> Self {
        Self {
            dir: regia_test_utils::temp::unique_temp_dir(tag),
            doc: voxel_map::document(),
            files: voxel_map::files(10.0),
        }
    }

    /// The map with one volume around the whole tube.
    fn with_volume(tag: &str) -> Self {
        let mut map = Self::new(tag);
        map.doc.voxel_volumes = vec![VoxelVolumeSource::new(
            "mine",
            [-12_000, -18_000, -16_000],
            [12_000, 6_000, 16_000],
        )];
        map
    }

    fn out_file(&self) -> PathBuf {
        self.dir.join("m.meshlayers")
    }

    fn cook(&self, cap_bytes: u64) -> Result<MeshLayersCookOutcome, MeshLayersCookError> {
        let cooked = self.dir.join("cooked");
        std::fs::create_dir_all(&cooked).unwrap();
        voxel_map::cook_with(&self.doc, &self.files, |inputs| {
            cook_mesh_layers_with_voxel_cap(
                &MeshLayersCookRequest {
                    document: inputs.document,
                    ground: inputs.ground,
                    terrain: inputs.terrain,
                    read_file: inputs.read_file,
                    map_id: AssetId::sub_asset(AssetId::default(), "voxel-map"),
                    out_file: &self.out_file(),
                    cooked_dir: &cooked,
                    cdlod: CdlodConfig::default(),
                    origin: [0.0, 0.0],
                    resolve_material: &|_| Err(MaterialResolveError::Missing),
                },
                &[],
                cap_bytes,
            )
        })
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn cooked(path: &Path) -> CookedMeshLayers {
    CookedMeshLayers::decode(&std::fs::read(path).unwrap()).unwrap()
}

/// The field is written beside the cooked file, is the one its table names, and no chunk draws the moved tube.
#[test]
fn the_cook_writes_the_field_beside_the_cooked_file() {
    let map = Map::with_volume("voxels-write");
    let out = map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks");
    let path = voxfield_path(&map.out_file());
    assert_eq!(path, map.dir.join("m.voxfield"));
    assert!(out.cooked && out.written.contains(&path) && out.written.contains(&map.out_file()));
    let field = VoxelField::decode(&std::fs::read(&path).unwrap()).expect("a voxel field");
    let table = cooked(&map.out_file()).canonical.voxels;
    assert_eq!(table.len(), 1);
    assert_eq!(field.volumes(), &[table[0].spec]);
    assert_eq!(field.field_hash(), table[0].field_hash);
    assert!(
        out.presentation.layers.iter().all(|l| l.chunks.is_empty()),
        "the tube's triangles are in the field"
    );
}

/// A second cook writes nothing. A missing field, a field of another map and a lower cap each cook again.
#[test]
fn a_missing_or_foreign_field_cooks_again() {
    let mut map = Map::with_volume("voxels-again");
    let path = voxfield_path(&map.out_file());
    map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks");
    let bytes = std::fs::read(&path).unwrap();
    let second = map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks");
    assert!(!second.cooked && second.written.is_empty(), "nothing changed");

    std::fs::remove_file(&path).unwrap();
    let again = map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks");
    assert!(again.cooked);
    assert_eq!(
        again.written,
        std::slice::from_ref(&path),
        "only the field was missing"
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    std::fs::write(&path, b"VXFD").unwrap();
    assert!(map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks").cooked);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    // The op log is one of the named files: a change in it is a change of the input.
    let dig = |x: i32| {
        let mut log = OpLog::new();
        log.push(Op {
            mode: CsgMode::Carve,
            shape: Shape::Sphere {
                center_mm: [x, -9_000, 0],
                radius_mm: 1_500,
            },
        });
        let mut out = Vec::new();
        log.encode(&mut out);
        out
    };
    map.doc.voxel_volumes[0].ops = Some("dig.oplog".into());
    map.files.insert("dig.oplog".into(), dig(5_000));
    assert!(map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks").cooked);
    let dug = std::fs::read(&path).unwrap();
    assert_ne!(dug, bytes);
    assert!(!map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks").cooked);
    map.files.insert("dig.oplog".into(), dig(6_000));
    assert!(map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks").cooked);
    assert_ne!(std::fs::read(&path).unwrap(), dug);

    let e = map.cook(1).expect_err("over the cap");
    assert_eq!(e.code(), "voxel_over_budget");
}

/// A map without volumes writes no field and leaves a file of that name alone.
#[test]
fn a_map_without_volumes_writes_no_field() {
    let map = Map::new("voxels-none");
    let path = voxfield_path(&map.out_file());
    let out = map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks");
    assert!(out.cooked && !path.exists());
    std::fs::write(&path, b"not ours").unwrap();
    assert!(!map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks").cooked);
    assert_eq!(std::fs::read(&path).unwrap(), b"not ours");
}

/// The rings of a volume's cut as a render hole cover exactly the lattice triangles of the cut. The domain rectangle
/// alone does not: the cut also takes the triangles round a corner vertex where its boundary would touch itself.
#[test]
fn the_rings_of_the_volume_cut_are_its_render_hole() {
    let map = Map::with_volume("voxels-hole");
    map.cook(DEFAULT_FIELD_CAP_BYTES).expect("cooks");
    let canonical = cooked(&map.out_file()).canonical;
    let lattice = canonical.lattice;
    let rect = DomainRect::of(&canonical.voxels[0].spec, &lattice);
    let cuts = volume_cuts(&canonical).expect("cuts");
    assert_eq!(cuts.len(), 1);
    assert!(!cuts[0].cut.is_empty() && cuts[0].rings.len() == 1);
    let vertex = |k: u32| (lattice.vertex_mm(k) as f64 / 1000.0) as f32;
    let rings: Vec<Vec<[f32; 2]>> = cuts[0]
        .rings
        .iter()
        .map(|ring| ring.iter().map(|&(i, j)| [vertex(i), vertex(j)]).collect())
        .collect();
    let hole = HoleShape::lattice_rings(&rings).expect("a ring");
    let footprint = HoleShape::rect_mm(rect.min_mm, rect.max_mm);
    // Centroids are in thirds of a millimetre, so none lies on the rectangle's edge by rounding.
    let metres = |thirds: i64| (thirds as f64 / 3000.0) as f32;
    let mut filled = Vec::new();
    for j in 0..lattice.cells() {
        for i in 0..lattice.cells() {
            for t in [0, 1] {
                let c = centroid3(&lattice, i, j, t).map(metres);
                let cut = cuts[0].cut.contains(&(j, i, t));
                assert_eq!(hole.contains(c[0], c[1]), cut, "cell {i},{j} {t}");
                match (footprint.contains(c[0], c[1]), cut) {
                    (true, false) => panic!("cell {i},{j} {t}: in the rectangle and not cut"),
                    (false, true) => filled.push((i, j, t)),
                    _ => {}
                }
            }
        }
    }
    // The two triangles round vertex (89, 97), the rectangle's high corner.
    assert_eq!(filled, [(89, 96, 1), (88, 97, 1)]);
}
