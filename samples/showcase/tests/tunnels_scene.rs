// SPDX-License-Identifier: MIT-0
//! The tunnels showcase scene (ADR-8825): `tunnels_scene/` is its generator's output, it loads with the
//! Switchbacks tunnels armed (cooked mouths, the lattice cut, tube meshes and lights, indoor cells), and a
//! broken `tunnels/` set is refused with its own code. CPU only: no GPU.
//!
//! Write the scene: `REGIA_WRITE_TUNNELS_SCENE=1 cargo test -p showcase --test tunnels_scene`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regia_test_utils::unique_temp_dir;
use regia_world_geom::compat::fixtures::for_map;
use regia_world_geom::passages::PassagesDocument;
use showcase::ErrorCode;
use showcase::features::FeatureOptions;
use showcase::scene::{SceneData, load_scene_with};
use showcase::tunnels::{TUNNELS_FILE, TunnelsFile, load_tunnels};
use showcase::tunnels_example::tunnels_files;

fn scene_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tunnels_scene")
}

fn passages() -> String {
    PassagesDocument::from_layout(for_map("switchbacks").expect("fixture"))
        .to_ron()
        .expect("passages ron")
}

/// The loaded scene, shared by the tests (the load cooks the tunnels once).
fn scene() -> &'static SceneData {
    static SCENE: OnceLock<SceneData> = OnceLock::new();
    SCENE.get_or_init(|| {
        load_scene_with(&scene_dir(), &FeatureOptions::default()).expect("the tunnels scene loads")
    })
}

/// A PNG's header fields and every decoded sample, or `None` when `bytes` is no PNG. The
/// generator's PNGs are compared by these, not by their bytes: the encoder picks its row filters
/// differently on aarch64 macOS, so the M5 wrote a different file with the same 4096 x 4096
/// samples (every one 8192; ADR-10111).
fn png_image(bytes: &[u8]) -> Option<(u32, u32, png::ColorType, png::BitDepth, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::IDENTITY);
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width, reader.info().height);
    let (color, depth) = (reader.info().color_type, reader.info().bit_depth);
    let mut samples = vec![0u8; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut samples).ok()?;
    samples.truncate(frame.buffer_size());
    Some((width, height, color, depth, samples))
}

/// Text files are compared byte for byte. A PNG is compared by its decoded image, as the example
/// scene's are (ADR-7386): the deflate stream is not the content, and `flate2`'s `zlib-rs` backend
/// picks its compressor's code path per CPU, so two hosts can write other bytes for the same samples
/// (ADR-10394).
#[test]
fn the_committed_tunnels_scene_matches_its_generator() {
    let files = tunnels_files(&passages()).expect("generator");
    if std::env::var_os("REGIA_WRITE_TUNNELS_SCENE").is_some() {
        showcase::tunnels_example::write_tunnels_scene(&scene_dir(), &passages()).expect("write");
    }
    let mut stale = Vec::new();
    for (rel, bytes) in &files {
        let committed = std::fs::read(scene_dir().join(rel)).unwrap_or_default();
        let same = if rel.ends_with(".png") {
            let generated = png_image(bytes);
            assert!(generated.is_some(), "the generator's {rel} does not decode");
            png_image(&committed) == generated
        } else {
            &committed == bytes
        };
        if !same {
            stale.push(*rel);
        }
    }
    assert!(
        stale.is_empty(),
        "tunnels_scene differs from its generator in {stale:?}; regenerate with REGIA_WRITE_TUNNELS_SCENE=1"
    );
}

#[test]
fn the_tunnels_scene_loads_armed() {
    let data = scene();
    assert!(
        data.features.names().contains(&"tunnels"),
        "{:?}",
        data.features.names()
    );
    let plan = data.features.tunnels.as_ref().expect("tunnels armed");
    eprintln!(
        "tunnels: {} mouths, {} meshes, {} triangles, {} lights, {} cells, {} portals, sim {} B, cooked {} B",
        plan.mouths.len(),
        plan.meshes.len(),
        plan.triangles,
        plan.lights.len(),
        plan.viscells.cells.len(),
        plan.viscells.portals.len(),
        plan.sim_bytes,
        plan.cooked_bytes
    );
    // Switchbacks has four openings, and the document fills every one.
    let mut ids: Vec<&str> = plan.mouths.iter().map(|m| m.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["east", "mid_east", "mid_west", "west"]);
    for mouth in &plan.mouths {
        assert!(mouth.cut_triangles > 0, "mouth {} cuts the ground", mouth.id);
        assert!(mouth.ring_points >= 3, "mouth {} has a ring", mouth.id);
        let hole = plan.holes.named.iter().find(|h| h.id == mouth.id);
        assert!(
            hole.is_some_and(|h| h.open),
            "mouth {} is an open named hole",
            mouth.id
        );
    }
    // The terrain draws the cooked lattice cut (the heightfield is the cook's lattice).
    let cut = plan
        .lattice
        .as_ref()
        .expect("the lattice cut applies to the 4096² heightfield");
    for mouth in &plan.mouths {
        let [x, _, z] = mouth.centre;
        let inside_cut = (-8..=8).any(|dx| (-8..=8).any(|dz| cut.cuts(x + dx as f32, z + dz as f32)));
        assert!(inside_cut, "the drawn cut opens near mouth {}", mouth.id);
    }
    assert!(
        !plan.meshes.is_empty() && plan.triangles > 1000,
        "the tubes have a render mesh"
    );
    assert!(
        plan.lights.len() >= 10,
        "the tubes are lit: {} lights",
        plan.lights.len()
    );
    for light in &plan.lights {
        assert!(light[1] < -256.0, "a tube light sits under the plain: {light:?}");
    }
    assert!(
        plan.viscells.cells.len() > 1,
        "indoor cells beside the outdoor cell"
    );
    assert!(
        plan.viscells.portals.len() >= plan.mouths.len(),
        "a portal per mouth at least"
    );
}

/// The view pairs of `perf_views.json`: each tube view's eye is in an indoor cell, its outdoor twin's on the
/// plain in the outdoor cell, both looking the same way over the same XZ.
#[test]
fn the_view_pairs_are_inside_and_above_the_same_tube() {
    let data = scene();
    let plan = data.features.tunnels.as_ref().expect("tunnels armed");
    let text = std::fs::read_to_string(scene_dir().join("perf_views.json")).expect("views");
    let views = showcase::perf_table::parse_views(&text).expect("views parse");
    let names: Vec<&str> = views.iter().map(|v| v.name.as_str()).collect();
    for pair in ["west", "east"] {
        let tube = views
            .iter()
            .find(|v| v.name == format!("tube_{pair}"))
            .expect("tube view");
        let out = views
            .iter()
            .find(|v| v.name == format!("outdoor_{pair}"))
            .expect("outdoor view");
        let key = |v: &showcase::perf_table::View, k: usize| -> [f32; 3] {
            let p = &v.params["path"]["keys"][k]["position"];
            [0, 1, 2].map(|i| p[i].as_f64().expect("number") as f32)
        };
        for k in 0..2 {
            let (t, o) = (key(tube, k), key(out, k));
            assert_eq!([t[0], t[2]], [o[0], o[2]], "{pair} key {k}: the same XZ");
            assert!(
                o[1] > t[1] + 15.0,
                "{pair} key {k}: the outdoor eye is over the rock"
            );
            let cell = plan.viscells.locate_index(regia_core::math::Vec3::from_array(t));
            let outdoor = plan.viscells.index_of(regia_render::viscells::OUTDOOR_CELL);
            assert_ne!(
                Some(cell),
                outdoor,
                "{pair} key {k}: the tube eye is in an indoor cell"
            );
        }
    }
    assert!(names.contains(&"mouth_drive"), "{names:?}");
}

#[test]
fn a_broken_tunnels_file_is_refused_with_its_code() {
    let path = Path::new(TUNNELS_FILE);
    let good = std::fs::read_to_string(scene_dir().join(TUNNELS_FILE)).expect("tunnels.ron");
    assert!(TunnelsFile::from_ron(&good, path).is_ok());
    for (from, to) in [
        ("version: 1", "version: 2"),
        (
            "\"switchbacks.meshlayers.ron\"",
            "\"../switchbacks.meshlayers.ron\"",
        ),
        ("spacing_m: 40.0", "spacing_m: 1.0"),
        ("version: 1", "version: 1, extra: 0"),
    ] {
        let broken = good.replacen(from, to, 1);
        let err = TunnelsFile::from_ron(&broken, path).expect_err(to);
        assert_eq!(err.code, ErrorCode::TunnelsMalformed, "{to}: {err}");
        assert_eq!(err.code.as_str(), "tunnels_malformed");
    }
}

/// A small scene directory with `tunnels.ron` naming `document`, and a square flat map of `n` samples.
fn small_tunnels(tag: &str, document: &str, n: u32) -> (PathBuf, regia_terrain::TerrainMap) {
    let dir = unique_temp_dir(tag);
    let good = std::fs::read_to_string(scene_dir().join(TUNNELS_FILE)).expect("tunnels.ron");
    std::fs::create_dir_all(dir.join("tunnels")).expect("dir");
    std::fs::write(dir.join(TUNNELS_FILE), good).expect("write");
    std::fs::write(dir.join("tunnels/switchbacks.meshlayers.ron"), document).expect("write");
    let heights = vec![-256.0; (n * n) as usize];
    let map = regia_terrain::TerrainMap::from_heights(n, n, heights, 1280.0, 1.0, 0.0).expect("map");
    (dir, map)
}

#[test]
fn a_ground_off_the_lattice_or_a_failed_cook_is_refused() {
    let doc = "(version: 1, ground_tile_cells: 16, layers: [(id: \"tubes\", source: Passages(path: \"missing.passages.ron\"))])\n";
    // Not square.
    let (dir, _) = small_tunnels("tunnels-ground", doc, 64);
    let wide = regia_terrain::TerrainMap::from_heights(64, 32, vec![-256.0; 64 * 32], 1280.0, 1.0, 0.0)
        .expect("map");
    let err = load_tunnels(&dir, &wide).expect_err("not square");
    assert_eq!(err.code, ErrorCode::TunnelsGroundMismatch, "{err}");
    // A sample between two counts (half a count up).
    let off =
        regia_terrain::TerrainMap::from_heights(64, 64, vec![-256.0 + 1.0 / 64.0; 64 * 64], 1280.0, 1.0, 0.0)
            .expect("map");
    let err = load_tunnels(&dir, &off).expect_err("off the counts");
    assert_eq!(err.code, ErrorCode::TunnelsGroundMismatch, "{err}");
    assert_eq!(err.code.as_str(), "tunnels_ground_mismatch");
    // The document names a passages file that is not there: the cook refuses it.
    let (dir, map) = small_tunnels("tunnels-cook", doc, 64);
    let err = load_tunnels(&dir, &map).expect_err("missing passages");
    assert_eq!(err.code, ErrorCode::TunnelsCookFailed, "{err}");
    assert!(err.message.contains("input_missing"), "{err}");
    assert_eq!(err.code.as_str(), "tunnels_cook_failed");
    // No tunnels.ron: off, as before.
    let empty = unique_temp_dir("tunnels-off");
    assert!(load_tunnels(&empty, &map).expect("no file").is_none());
}

/// `--grass` on the tunnels scene, which has no grass layer and no `terrain/grass.ron`: refused with
/// `grass_malformed`, and the message says the scene has no grass layer and names the scene
/// directory, not a `terrain/grass.ron` the scene never had.
#[test]
fn grass_on_a_scene_without_a_grass_layer_says_so() {
    let Err(err) = load_scene_with(&scene_dir(), &FeatureOptions { grass: true }) else {
        panic!("--grass on a scene without a grass layer is refused");
    };
    assert_eq!(err.code, ErrorCode::GrassMalformed, "{err}");
    assert_eq!(err.code.as_str(), "grass_malformed");
    assert!(
        err.message.contains("this scene has no grass layer"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("regolith, rock"),
        "the message lists the scene's layers: {}",
        err.message
    );
    assert_eq!(
        err.path,
        scene_dir(),
        "the error names the scene, not a grass file it does not have"
    );
}

/// How near a mouth's centre the variant's grass, stream and impostor trees must be, metres.
const NEAR_MOUTH_M: f32 = 400.0;
/// How near the stream mouth's centre the stream must pass, metres.
const STREAM_NEAR_M: f32 = 80.0;

/// The grass, trees and water variant, generated into a temp directory (or into
/// `REGIA_WRITE_TUNNELS_GRASS_SCENE` when set, for a plate run) and loaded once.
fn grass_scene() -> &'static (PathBuf, SceneData) {
    static SCENE: OnceLock<(PathBuf, SceneData)> = OnceLock::new();
    SCENE.get_or_init(|| {
        let dir = std::env::var_os("REGIA_WRITE_TUNNELS_GRASS_SCENE")
            .map_or_else(|| unique_temp_dir("tunnels-grass-scene"), PathBuf::from);
        showcase::tunnels_example::write_tunnels_grass_scene(&dir, &passages()).expect("write the variant");
        let data = load_scene_with(&dir, &FeatureOptions::default()).expect("the grass variant loads");
        (dir, data)
    })
}

/// The variant is the tunnels scene with grass, trees and water: every file the tunnels scene has
/// except the layer stack, the manifest and the scatter set is the same, and the tunnels arm the same
/// four mouths.
#[test]
fn the_grass_variant_keeps_the_tunnels_scene() {
    let base = tunnels_files(&passages()).expect("generator");
    let variant = showcase::tunnels_example::tunnels_grass_files(&passages()).expect("variant");
    for (rel, bytes) in &base {
        if matches!(
            *rel,
            "scene.ron" | "terrain.layers.ron" | "scatter/rocks.scatter.ron"
        ) {
            continue;
        }
        let same = variant.iter().find(|(r, _)| r == rel).map(|(_, b)| b);
        assert_eq!(same, Some(bytes), "{rel} is the tunnels scene's");
    }
    let (_, data) = grass_scene();
    let names = data.features.names();
    for feature in ["grass", "water", "tunnels"] {
        assert!(names.contains(&feature), "{feature}: {names:?}");
    }
    let plan = data.features.tunnels.as_ref().expect("tunnels armed");
    let mut ids: Vec<&str> = plan.mouths.iter().map(|m| m.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["east", "mid_east", "mid_west", "west"]);
}

/// The D8 tube plate's scene, by counts: the grass file names a layer the stack has and grass grows
/// within [`NEAR_MOUTH_M`] of every mouth; the stream passes within [`STREAM_NEAR_M`] of the stream
/// mouth and never over the cut; and with the far field on, trees past their mesh range near a mouth
/// are impostor instances.
#[test]
fn the_grass_variant_has_grass_trees_and_water_by_a_mouth() {
    use showcase::tunnels_example::{GRASS_LAYER, STREAM_MOUTH, TREE_FADE_START_M, TREES_CLASS, WORLD_WIDTH};
    let (dir, data) = grass_scene();
    let plan = data.features.tunnels.as_ref().expect("tunnels armed");
    let mouth = plan
        .mouths
        .iter()
        .find(|m| m.id == STREAM_MOUTH)
        .expect("the stream mouth");
    let [mx, my, mz] = mouth.centre;

    // Grass: the file's dead_grass layer is in the stack, and the mask holds grass by every mouth.
    let text = std::fs::read_to_string(dir.join(showcase::features::GRASS_FILE)).expect("grass.ron");
    let file = showcase::features::GrassFile::from_ron(&text, Path::new("grass.ron")).expect("grass file");
    assert_eq!(file.dead_grass, GRASS_LAYER);
    assert!(
        data.layers.layers.iter().any(|l| l.name == file.dead_grass),
        "the grass file names a layer of the stack"
    );
    let grass = data.features.grass.as_ref().expect("grass baked");
    for m in &plan.mouths {
        let density = grass
            .mask
            .mean_density(0, m.centre[0], m.centre[2], NEAR_MOUTH_M, WORLD_WIDTH);
        eprintln!("grass by mouth {}: mean density {density:.3}", m.id);
        assert!(density > 0.05, "grass grows by mouth {}: {density}", m.id);
    }

    // Water: one ribbon, on the plain beside the stream mouth, off the cut.
    let stream: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join(showcase::features::STREAM_FILE)).expect("stream.json"),
    )
    .expect("stream json");
    let points = stream["points"].as_array().expect("points");
    assert!(points.len() >= 2);
    let cut = plan.lattice.as_ref().expect("the lattice cut");
    let mut nearest = f32::MAX;
    for p in points {
        let (x, z) = (
            p["x"].as_f64().expect("x") as f32,
            p["z"].as_f64().expect("z") as f32,
        );
        nearest = nearest.min(((x - mx).powi(2) + (z - mz).powi(2)).sqrt());
        assert!(!cut.cuts(x, z), "a stream point ({x}, {z}) lies over the cut");
    }
    eprintln!(
        "stream: {} points, nearest {nearest:.1} m from mouth {STREAM_MOUTH}",
        points.len()
    );
    assert!(
        nearest <= STREAM_NEAR_M,
        "the stream passes {nearest} m from the {STREAM_MOUTH} mouth"
    );
    assert!(data.features.water.is_some(), "the stream is a water body");

    // Trees: only the tree class on, the far field on, streamed around an eye over the mouth.
    let mut field = showcase::app::build_scatter_field(data).expect("scatter field");
    field.set_background_streaming(false);
    for class in ["rocks", "boulders"] {
        assert!(field.set_class_enabled(class, false), "{class}");
    }
    assert!(field.set_class_enabled(TREES_CLASS, true));
    field.set_impostors(Some(regia_terrain::ImpostorSettings::default()));
    let eye = [mx, my.max(-256.0) + 3.0, mz];
    let streamed = field.settle_streaming(eye);
    eprintln!("trees streamed around mouth {STREAM_MOUTH}: {streamed:?}");
    let mut instances = Vec::new();
    field.impostor_instances(&mut instances);
    let far_near_mouth = instances
        .iter()
        .filter(|i| {
            let d_eye = ((i.centre[0] - eye[0]).powi(2) + (i.centre[2] - eye[2]).powi(2)).sqrt();
            let d_mouth = ((i.centre[0] - mx).powi(2) + (i.centre[2] - mz).powi(2)).sqrt();
            d_eye > TREE_FADE_START_M && d_mouth <= NEAR_MOUTH_M
        })
        .count();
    eprintln!(
        "trees: {} impostor instances resident, {far_near_mouth} past {TREE_FADE_START_M} m and within {NEAR_MOUTH_M} m of mouth {STREAM_MOUTH}",
        instances.len()
    );
    assert!(
        far_near_mouth >= 1,
        "an impostor tree by the {STREAM_MOUTH} mouth"
    );
}
