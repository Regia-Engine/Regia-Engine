// SPDX-License-Identifier: MPL-2.0
//! From an exported plant file to the far-field impostor of the scatter layer: every capture is
//! reachable, the header survives the trip, and the drawn card matches the plant at the switch
//! distance.

mod plant_atlas_support;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use plant_atlas_support::{SAMPLE_PLANTS, as_version_1, job, small_job, small_plant, with_json};
use regia_asset_pipeline::plant_export::write_job_to;
use regia_asset_pipeline::plant_import::{ImportedPlant, load_plant};
use regia_terrain::scatter::impostor_check::{
    CaptureShift, SWITCH_FLIP_MEAN_BOUND, bake_plant, blend_weights, imported_plant, worst_switch_of,
};
use regia_terrain::scatter::impostor_import::ImportedImpostor;
use regia_terrain::{ScatterField, ScatterLibrary, ScatterSet, ScatterSource, TerrainMap};

fn saved(bytes: &[u8]) -> PathBuf {
    let path = regia_test_utils::unique_temp_dir("plant_draw").join("plant.glb");
    std::fs::write(&path, bytes).expect("writes");
    path
}

fn loaded(bytes: &[u8]) -> ImportedPlant {
    load_plant(&saved(bytes)).expect("loads")
}

/// The far-field atlas a scatter field builds for the plant.
fn field_atlas(plant: &ImportedPlant) -> regia_terrain::ImpostorAtlas {
    let set = ScatterSet::from_ron(
        r#"ScatterSet(version: 2, seed: 1, classes: [ScatterClass(
            name: "plants",
            meshes: [ScatterMeshRef(mesh: "plant", weight: 1.0, min_scale: 1.0, max_scale: 1.0)],
            cell_size: 16.0, density: 0.5, slope_max: 1.0, fade_start: 80.0, fade_end: 100.0,
        )])"#,
        None,
    )
    .expect("scatter set");
    let mut library = ScatterLibrary::new();
    library.insert("plant".into(), plant.mesh.clone());
    let source = ScatterSource {
        map: Arc::new(TerrainMap::from_heights(2, 2, vec![0.0; 4], 64.0, 1.0, 0.0).expect("map")),
        holes: None,
        layers: None,
        density_maps: regia_terrain::DensityMaps::new(),
    };
    let mut field = ScatterField::new(&set, source, &library, 1).expect("field");
    let atlas = plant.impostor.clone().expect("an atlas");
    let settings = atlas.extras.settings();
    field.set_imported_impostors(HashMap::from([("plant".to_string(), Arc::new(atlas))]));
    field.bake_impostors(Some(settings))
}

#[test]
fn exported_plant_uses_all_captures() {
    let plant = loaded(small_plant());
    let atlas = field_atlas(&plant);
    let file = plant.impostor.as_ref().expect("an atlas");
    assert_eq!(atlas.cards.len(), 1);
    assert_eq!(
        atlas.cards[0].albedo, file.card.albedo,
        "the layer draws the captures of the file"
    );
    let mut used = BTreeSet::new();
    for height in [0.15f32, 0.6, 1.2] {
        for k in 0..16 {
            let a = k as f32 * std::f32::consts::TAU / 16.0;
            let v = [a.cos(), height, a.sin()];
            let len = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            let (weights, cells) = blend_weights(v.map(|x| x / len), file.extras.grid, CaptureShift::None);
            used.extend(
                weights
                    .iter()
                    .zip(cells)
                    .filter(|(w, _)| **w > 0.0)
                    .map(|(_, c)| c),
            );
        }
    }
    assert!(used.len() >= 24, "{} captures", used.len());
}

#[test]
fn extras_round_trip() {
    let path = regia_test_utils::unique_temp_dir("plant_draw").join("plant.glb");
    let written = write_job_to(&small_job(), &path)
        .expect("writes")
        .impostor
        .expect("a billboard");
    let plant = load_plant(&path).expect("loads");
    let atlas = plant.impostor.expect("an atlas");
    let e = &atlas.extras;
    assert_eq!((e.version, e.grid, e.cell), (2, written.grid, written.cell));
    assert_eq!(e.atlas_side(), written.atlas_side);
    assert_eq!(e.switch_distance, Some(written.switch_distance_m));
    let sphere = regia_terrain::scatter::impostor_check::plant_sphere(&plant.slots);
    assert_eq!(sphere, Some((e.centre_y, e.radius)), "bounds of LOD 0");
    assert_eq!((atlas.card.centre_y, atlas.card.radius), (e.centre_y, e.radius));
    // The captures sit where the same bake puts them, so the layout matches as well.
    let again = regia_terrain::scatter::impostor_check::bake_plant(&plant.slots, e.grid, e.cell, [1.0, 2.0])
        .expect("bakes");
    assert_eq!(again.card.normal_depth[0], atlas.card.normal_depth[0]);
}

#[test]
fn impostor_matches_the_mesh() {
    let worst: Vec<(&str, u32, f32)> = std::thread::scope(|scope| {
        let runs = SAMPLE_PLANTS.map(|name| {
            scope.spawn(move || {
                let path = regia_test_utils::unique_temp_dir("plant_draw").join("plant.glb");
                write_job_to(&job(name, None), &path).expect("writes");
                let plant = load_plant(&path).expect("loads");
                let atlas = plant.impostor.expect("an atlas");
                let d = atlas.extras.switch_distance.expect("version 2");
                let drawn = imported_plant(&plant.slots, &atlas, [0.8 * d, d]);
                (name, drawn.grid, worst_switch_of(&drawn, CaptureShift::None))
            })
        });
        runs.map(|run| run.join().expect("a run")).to_vec()
    });
    assert!(
        worst.iter().all(|(.., flip)| *flip <= SWITCH_FLIP_MEAN_BOUND),
        "bound {SWITCH_FLIP_MEAN_BOUND}: {worst:?}"
    );
    // The small grid stays where it is enough; the low, wide bush needs the finer one.
    let grid = |name: &str| worst.iter().find(|row| row.0 == name).map(|row| row.1);
    assert_eq!((grid("conifer"), grid("bush")), (Some(8), Some(12)), "{worst:?}");
}

/// The table behind `SWITCH_DISTANCE_RADII`: the worst color difference of each sample plant by
/// distance (in bounding radii), for capture grids 8 and 12. A measurement, not a check.
#[test]
#[ignore = "prints a table; run it when the bake or the switch check changes"]
fn switch_distance_table() {
    const RADII: [f32; 8] = [6.0, 8.0, 10.0, 12.0, 15.0, 20.0, 25.0, 30.0];
    std::thread::scope(|scope| {
        for name in SAMPLE_PLANTS {
            scope.spawn(move || {
                let path = regia_test_utils::unique_temp_dir("plant_draw").join("plant.glb");
                write_job_to(&job(name, None), &path).expect("writes");
                let plant = load_plant(&path).expect("loads");
                let slots = &plant.slots;
                std::thread::scope(|scope| {
                    for grid in [8, 12] {
                        scope.spawn(move || {
                            let mut tree = bake_plant(slots, grid, 64, [1.0, 2.0]).expect("bakes");
                            for radii in RADII {
                                tree.fade_end_m = radii * tree.radius;
                                let flip = worst_switch_of(&tree, CaptureShift::None);
                                println!(
                                    "TABLE {name} grid {grid} radius {:.2} radii {radii} flip {flip:.4}",
                                    tree.radius
                                );
                            }
                        });
                    }
                });
            });
        }
    });
}

#[test]
fn edges_do_not_darken() {
    let atlas = ImportedImpostor::from_glb(small_plant())
        .expect("reads")
        .expect("an atlas");
    let linear = |v: u8| (f32::from(v) / 255.0).powf(2.2);
    let mean = |level: &[u8]| {
        let (sum, count) =
            level
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|t| t[3] > 127)
                .fold((0.0f32, 0u32), |(s, n), t| {
                    let luma = 0.2126 * linear(t[0]) + 0.7152 * linear(t[1]) + 0.0722 * linear(t[2]);
                    (s + luma, n + 1)
                });
        assert!(count > 0, "covered texels");
        sum / count as f32
    };
    let (near, far) = (mean(&atlas.card.albedo[0]), mean(&atlas.card.albedo[4]));
    assert!(
        (far / near - 1.0).abs() <= 0.05,
        "mean brightness {near} at mip 0 and {far} at mip 4"
    );
}

#[test]
fn old_exports_still_load() {
    let new = loaded(small_plant());
    let old = loaded(&as_version_1(small_plant()));
    let atlas = old.impostor.as_ref().expect("an atlas");
    assert_eq!((atlas.extras.version, atlas.extras.switch_distance), (1, None));
    assert_eq!(
        field_atlas(&old).cards[0].albedo,
        new.impostor.expect("an atlas").card.albedo
    );
}

#[test]
fn a_broken_header_never_reaches_the_layer() {
    let bytes = with_json(small_plant(), |root| {
        plant_atlas_support::extras_of(root)["radius"] = serde_json::Value::Null;
    });
    let err = load_plant(&saved(&bytes)).expect_err("a null radius");
    assert_eq!(err.code(), "impostor_extras_invalid");
    assert!(err.to_string().contains("radius"), "{err}");
}

#[test]
fn the_reader_keeps_the_levels_and_drops_the_crossed_quads() {
    let plant = loaded(small_plant());
    assert_eq!(plant.slots.len(), 2, "bark and leaves");
    assert_eq!(plant.mesh.lods.len(), 4);
    assert_eq!(plant.mesh.parts.len(), 1);
    assert_eq!(plant.mesh.lods[3].screen_size, 0.0);
    let triangles = |k: usize| plant.mesh.lods[k].indices.len() + plant.mesh.parts[0].lods[k].indices.len();
    assert!((1..4).all(|k| triangles(k) < triangles(k - 1)));
}
