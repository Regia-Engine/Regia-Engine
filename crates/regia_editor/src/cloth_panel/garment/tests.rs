// SPDX-License-Identifier: MPL-2.0
//! Garments in the cloth panel (spec 55 § 11.12): one-field edits, the model picker, paint on the active
//! layer, the preview on both solvers, the agent methods and headless drawing.

use regia_framework::cloth::garment::GarmentSimSource;
use serde_json::json;

use super::*;
use crate::data_panels::test_ui::draw_frames;

const REL: &str = "cloth/uniform.garment.ron";
const MODEL: &str = "net/uniform.clothnet.bin";

/// A 5 x 5 sheet called `Sheet` in the XY plane, spacing 0.1 (vertex `r * 5 + c` at
/// `(0.1 c, -0.1 r, z)`), as a GLB.
fn sheet_glb(z: f32) -> Vec<u8> {
    let mut bin = Vec::new();
    for r in 0..5u16 {
        for c in 0..5u16 {
            for v in [f32::from(c) * 0.1, f32::from(r) * -0.1, z] {
                bin.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    let vertex_bytes = bin.len();
    for r in 0..4u16 {
        for c in 0..4u16 {
            let i = r * 5 + c;
            for v in [i, i + 5, i + 1, i + 1, i + 5, i + 6] {
                bin.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    let index_bytes = bin.len() - vertex_bytes;
    let mut text = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "name": "Sheet", "mesh": 0 }],
        "meshes": [{ "name": "Sheet", "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1 }] }],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 25, "type": "VEC3",
              "min": [0.0, f32::from(4u16) * -0.1, z], "max": [f32::from(4u16) * 0.1, 0.0, z] },
            { "bufferView": 1, "componentType": 5123, "count": 96, "type": "SCALAR" }
        ],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": vertex_bytes },
            { "buffer": 0, "byteOffset": vertex_bytes, "byteLength": index_bytes }
        ],
        "buffers": [{ "byteLength": bin.len() }]
    })
    .to_string()
    .into_bytes();
    while !text.len().is_multiple_of(4) {
        text.push(b' ');
    }
    let mut out = b"glTF".to_vec();
    let words = |n: usize| u32::try_from(n).expect("small").to_le_bytes();
    out.extend_from_slice(&words(2));
    out.extend_from_slice(&words(12 + 8 + text.len() + 8 + bin.len()));
    out.extend_from_slice(&words(text.len()));
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&text);
    out.extend_from_slice(&words(bin.len()));
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&bin);
    out
}

/// A shirt pinned along its top row and a coat 2 cm in front of it.
fn source() -> GarmentSource {
    GarmentSource::from_ron_str(
        r#"(format_version: 1, name: "uniform", solver: Xpbd,
            layers: [
                (name: "shirt", layer_index: 0, sim_mesh: (source: "shirt.glb", node: "Sheet"),
                 pattern_rest: RestMesh3d, rest_dihedrals: Flat,
                 maps: { "pin": Sparse(default: 0.0, entries: [(0, 1.0), (1, 1.0), (2, 1.0), (3, 1.0), (4, 1.0)]) }),
                (name: "coat", layer_index: 1, sim_mesh: (source: "coat.glb", node: "Sheet"),
                 pattern_rest: RestMesh3d, rest_dihedrals: Flat,
                 maps: { "pin": Sparse(default: 0.0, entries: [(0, 1.0), (4, 1.0)]) }),
            ])"#,
    )
    .expect("parses")
}

/// A project with the garment, its two meshes and a trained model the garment does not name yet, and
/// an entity that wears the garment. Returns the world, the file, its text and the entity.
fn fixture() -> (World, PathBuf, String, Entity) {
    let root = regia_test_utils::unique_temp_dir("garment-panel");
    let text = source().to_ron_string().expect("ron");
    let file = root.join(REL);
    let folder = file.parent().expect("parent").to_path_buf();
    std::fs::create_dir_all(folder.join("net")).expect("mkdir");
    std::fs::write(&file, &text).expect("write");
    std::fs::write(folder.join("shirt.glb"), sheet_glb(0.0)).expect("shirt");
    std::fs::write(folder.join("coat.glb"), sheet_glb(0.02)).expect("coat");
    std::fs::write(folder.join(MODEL), ClothNetWeights::seeded_random(3).to_bytes()).expect("model");
    let mut world = World::new();
    crate::mesh_source::register_level_types(&mut world);
    world.insert_resource(crate::agent_ext::EditorProject { root: Some(root) });
    world.insert_resource(UndoStack::new());
    let mut backend = LearnedClothBackend::default();
    backend.set_device(Some(LearnedDevice::Reference));
    world.insert_resource(backend);
    let entity = world
        .spawn((
            GarmentSimSource {
                asset: REL.into(),
                ..GarmentSimSource::default()
            },
            GlobalTransform::default(),
        ))
        .id();
    (world, file, text, entity)
}

fn call(world: &mut World, name: &str, params: &Value) -> Result<Value, RpcError> {
    let handler = methods()
        .into_iter()
        .find(|(m, _)| m.name == name)
        .map(|(_, handler)| handler)
        .expect("registered");
    handler(world, params)
}

fn edit(world: &mut World, params: &Value) -> Value {
    call(world, "editor.cloth_panel_edit", params).expect("edit")
}

fn refusal(world: &mut World, name: &str, params: &Value) -> String {
    let error = call(world, name, params).expect_err("refused");
    error.data.as_ref().expect("data")["reason"]
        .as_str()
        .expect("reason")
        .to_owned()
}

#[test]
fn a_garment_opens_edits_and_undoes_to_its_bytes() {
    let (mut world, file, original, entity) = fixture();
    let opened = edit(&mut world, &json!({ "path": REL }));
    assert_eq!(opened["source"]["kind"], "garment");
    assert_eq!(opened["source"]["layer"], "shirt");
    assert_eq!(opened["source"]["layers"][1]["vertices"], 25);
    assert_eq!(opened["source"]["models"], json!([MODEL]));
    assert_eq!(opened["sim_mesh"]["vertices"], 25);
    assert_eq!(opened["instance"]["entity"], json!(entity.to_bits()));

    let edited = edit(
        &mut world,
        &json!({ "solver": "learned_gpu", "model": MODEL, "learned_iterations": 14, "dat": false,
                 "params": { "damping": 0.5 } }),
    );
    let source = &edited["source"];
    assert_eq!(source["solver"], "learned_gpu");
    assert_eq!(source["dat"], false);
    assert_eq!(source["params"]["iterations"], json!(14.0));
    assert_eq!(source["params"]["damping"], json!(0.5));
    assert_eq!(source["model"]["precision"], "f32");
    assert_eq!(source["model"]["error"], Value::Null);
    let hash = ClothNetWeights::file_hash_hex(&ClothNetWeights::seeded_random(3).to_bytes());
    assert_eq!(source["model"]["blake3"], json!(hash));

    edit(&mut world, &json!({ "save": true }));
    let saved = GarmentSource::from_ron_str(&std::fs::read_to_string(&file).expect("read")).expect("loads");
    assert_eq!(saved.learned_params.iterations, 14);
    assert!(!saved.learned_params.dat);
    assert_eq!(saved.model.expect("model").path, MODEL);

    while world.resource::<UndoStack>().undo_depth() > 0 {
        edit(&mut world, &json!({ "undo": true }));
    }
    let state = call(&mut world, "editor.cloth_panel_state", &json!({})).expect("state");
    assert_eq!(state["source"]["model"], Value::Null, "undo takes the model away");
    edit(&mut world, &json!({ "save": true }));
    assert_eq!(std::fs::read_to_string(&file).expect("read"), original);
}

#[test]
fn a_model_that_changed_on_disk_is_reported_until_it_is_picked_again() {
    let (mut world, file, _, _) = fixture();
    edit(
        &mut world,
        &json!({ "path": REL, "model": MODEL, "solver": "learned_gpu", "save": true }),
    );
    let other = ClothNetWeights::seeded_random(4).to_bytes();
    std::fs::write(file.with_file_name(MODEL), other).expect("write");
    let opened = edit(&mut world, &json!({ "path": REL }));
    assert_eq!(opened["source"]["model"]["error"], "clothnet_hash_mismatch");
    // The preview goes on without the model and says why.
    let preview = edit(&mut world, &json!({ "simulate": true, "preview_steps": 2 }));
    assert_eq!(preview["telemetry"]["fallback_level"], "xpbd");
    assert_eq!(preview["telemetry"]["fallback_reason"], "clothnet_hash_mismatch");
    let picked = edit(&mut world, &json!({ "model": MODEL }));
    assert_eq!(picked["source"]["model"]["error"], Value::Null);
}

#[test]
fn paint_goes_to_the_active_layer_and_undoes() {
    let (mut world, _, _, _) = fixture();
    edit(&mut world, &json!({ "path": REL, "layer": "coat" }));
    let stroke = call(
        &mut world,
        "editor.cloth_paint_stroke",
        &json!({ "points": [[0.2, -0.2, 0.02]], "map": "friction", "value": 1.5, "radius": 0.05,
                 "strength": 1.0, "values": true }),
    )
    .expect("stroke");
    assert_eq!(stroke["changed"], 1);
    let values = stroke["values"].as_array().expect("values");
    assert_eq!(values.len(), 25);
    assert_eq!(values[12], json!(1.5));
    assert_eq!(values[0], json!(map_default("friction")));
    let maps = |world: &World| -> Vec<bool> {
        let PanelSource::Garment(source) = &world.resource::<ClothPanel>().doc().expect("open").source else {
            panic!("a garment");
        };
        source
            .layers
            .iter()
            .map(|layer| layer.maps.contains_key("friction"))
            .collect()
    };
    assert_eq!(maps(&world), [false, true]);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(maps(&world), [false, false]);
    // `pose_pull` is a map of a cloth, not of a garment.
    let reason = refusal(
        &mut world,
        "editor.cloth_paint_stroke",
        &json!({ "points": [[0.2, -0.2, 0.02]], "map": "pose_pull" }),
    );
    assert_eq!(reason, "cloth_panel_bad_value");
}

#[test]
fn the_preview_runs_the_solver_the_file_asks_for() {
    let (mut world, _, _, _) = fixture();
    let run = |world: &mut World, change: Value| {
        edit(world, &json!({ "simulate": false }));
        edit(world, &change);
        edit(
            world,
            &json!({ "simulate": true, "preview_steps": 4, "gizmos": true }),
        )
    };
    let xpbd = run(&mut world, json!({ "path": REL }));
    assert_eq!(xpbd["preview"]["steps"], 4);
    assert_eq!(xpbd["telemetry"]["from"], "preview");
    assert_eq!(xpbd["telemetry"]["fallback_level"], "xpbd");
    assert_eq!(xpbd["telemetry"]["fallback_reason"], Value::Null);
    let learned = run(&mut world, json!({ "model": MODEL, "solver": "learned_gpu" }));
    assert_eq!(learned["telemetry"]["fallback_level"], "learned_gpu", "{learned}");
    assert_eq!(learned["telemetry"]["fallback_reason"], Value::Null);
    assert_ne!(learned["preview"]["digest"], xpbd["preview"]["digest"]);
    let again = run(&mut world, json!({}));
    assert_eq!(again["preview"]["digest"], learned["preview"]["digest"]);
    let skinned = run(&mut world, json!({ "solver": "skinned" }));
    assert_eq!(skinned["telemetry"]["fallback_level"], "skinned");
    assert!(
        cloth_gizmo_segments(&world).len() >= 32,
        "the preview mesh is drawn"
    );
}

#[test]
fn a_fabric_fills_the_maps_of_the_active_layer() {
    let (mut world, _, _, _) = fixture();
    let opened = edit(&mut world, &json!({ "path": REL, "layer": "coat" }));
    assert_eq!(opened["source"]["fabric"], Value::Null);
    let dressed = edit(&mut world, &json!({ "fabric": "wool_coat" }));
    assert_eq!(dressed["source"]["fabric"], "wool_coat");
    let maps = |world: &World, layer: usize| {
        let doc = world.resource::<ClothPanel>().doc.as_ref().expect("open");
        let PanelSource::Garment(source) = &doc.source else {
            panic!("a garment is open");
        };
        source.layers[layer].maps.clone()
    };
    let coat = maps(&world, 1);
    assert_eq!(
        coat.keys().collect::<Vec<_>>(),
        ["density", "edge_ke", "pin", "tri_ka", "tri_ke"]
    );
    let edge = (2.0 * 0.1 + 0.1 * 2.0f32.sqrt()) / 3.0;
    let fabric = fabric_by_name("wool_coat").expect("a row").fabric;
    for (map, value) in FabricLayer::from(fabric).maps(edge).expect("maps") {
        let MapData::Sparse { default, entries } = &coat[map] else {
            panic!("{map} has one value");
        };
        assert!(entries.is_empty());
        assert!(
            (default - value).abs() <= 1e-5 * value,
            "{map}: {default}, {value}"
        );
    }
    assert_eq!(maps(&world, 0).keys().collect::<Vec<_>>(), ["pin"]);

    // One pick is one undo step, and a painted map is no fabric any more.
    edit(&mut world, &json!({ "undo": true }));
    assert_eq!(maps(&world, 1).keys().collect::<Vec<_>>(), ["pin"]);
    edit(&mut world, &json!({ "fabric": "silk" }));
    let stroke = json!({ "points": [[0.2, -0.2, 0.02]], "map": "density", "value": 0.5, "radius": 0.15 });
    call(&mut world, "editor.cloth_paint_stroke", &stroke).expect("paints");
    let state = call(&mut world, "editor.cloth_panel_state", &json!({})).expect("state");
    assert_eq!(state["source"]["fabric"], Value::Null);
}

#[test]
fn garment_refusals_have_codes() {
    let (mut world, file, _, _) = fixture();
    edit(&mut world, &json!({ "path": REL }));
    for (params, reason) in [
        (json!({ "layer": "hat" }), "cloth_panel_unknown_layer"),
        (
            json!({ "model": "net/none.clothnet.bin" }),
            "cloth_panel_bad_model",
        ),
        (json!({ "learned_iterations": 31 }), "cloth_panel_bad_value"),
        // The format has no garment that asks for the learned solver without a model.
        (json!({ "solver": "learned_gpu" }), "cloth_panel_bad_value"),
        (json!({ "solver": "auto" }), "cloth_panel_bad_value"),
        (json!({ "params": { "reach": 1.0 } }), "cloth_panel_unknown_param"),
        (json!({ "preset": "silk" }), "cloth_panel_unknown_param"),
        (json!({ "fabric": "tweed" }), "cloth_fabric_unknown"),
    ] {
        assert_eq!(
            refusal(&mut world, "editor.cloth_panel_edit", &params),
            reason,
            "{params}"
        );
    }
    assert!(
        call(
            &mut world,
            "editor.cloth_panel_edit",
            &json!({ "solver": "fast" })
        )
        .is_err()
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    // Without its meshes the parameters stay editable and paint says why it cannot work.
    std::fs::remove_file(file.with_file_name("coat.glb")).expect("remove");
    let opened = edit(&mut world, &json!({ "path": REL, "params": { "damping": 0.3 } }));
    assert_eq!(opened["sim_mesh"], Value::Null);
    assert_eq!(opened["source"]["params"]["damping"], json!(0.3f32));
    let stroke = json!({ "points": [[0.2, -0.2, 0.0]], "map": "reach" });
    assert_eq!(
        refusal(&mut world, "editor.cloth_paint_stroke", &stroke),
        "cloth_panel_no_sim_mesh"
    );
    assert_eq!(
        refusal(
            &mut world,
            "editor.cloth_panel_edit",
            &json!({ "fabric": "silk" })
        ),
        "cloth_panel_no_sim_mesh"
    );
}

#[test]
fn the_garment_panel_draws_headless() {
    let (mut world, _, _, _) = fixture();
    edit(
        &mut world,
        &json!({ "path": REL, "model": MODEL, "solver": "learned_gpu", "selected": [6] }),
    );
    let depth = world.resource::<UndoStack>().undo_depth();
    {
        let mut panel = panel_mut(&mut world);
        panel.painting = true;
        panel.gizmos = true;
        panel.simulate = true;
    }
    assert!(!draw_frames(&mut world, 3, cloth_panel).is_empty());
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth,
        "drawing edits nothing"
    );
    let preview = world
        .resource::<ClothPanel>()
        .garment_preview()
        .expect("simulating");
    assert_eq!(preview.steps, 3, "one preview step per drawn frame");
}

/// Garments in play load from the project, with their trained model, and a game's own loader stays.
#[test]
fn a_play_world_loads_garments_from_the_project() {
    let (mut world, file, _, _) = fixture();
    // No cloth in the game: nothing to install a loader into.
    install_loader(&mut world);
    assert!(!world.contains_resource::<GarmentLibrary>());

    edit(&mut world, &json!({ "path": REL, "model": MODEL, "save": true }));
    world.init_resource::<GarmentLibrary>();
    install_loader(&mut world);
    let load = |world: &mut World, path: &str| {
        world.resource_scope(|world, mut library: Mut<GarmentLibrary>| {
            let mut backend = world.resource_mut::<LearnedClothBackend>();
            library.get(path, Some(&mut *backend))
        })
    };
    let asset = load(&mut world, REL).expect("loads");
    assert_eq!(asset.name(), "uniform");
    let saved = GarmentSource::from_ron_str(&std::fs::read_to_string(&file).expect("read")).expect("loads");
    let model = saved.model.expect("the garment names its model");
    assert!(world.resource::<LearnedClothBackend>().model(&model).is_some());
    let missing = load(&mut world, "cloth/none.garment.ron").expect_err("no such file");
    assert!(
        missing.to_string().contains("cloth/none.garment.ron"),
        "{missing}"
    );

    let mut library = GarmentLibrary::default();
    library.set_loader(Arc::new(|_: &str| {
        Err(GarmentError::AssetInvalid {
            reason: "the loader of the game".into(),
        })
    }));
    world.insert_resource(library);
    install_loader(&mut world);
    let error = load(&mut world, REL).expect_err("the game's loader answers");
    assert!(error.to_string().contains("the loader of the game"), "{error}");
}
