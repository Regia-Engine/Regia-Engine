// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests of graph cleanup, ignored surface outputs and texture-slot defaults
//! (spec 80 § 13, ADR-13418): each through its world command, the agent method and the panel.

use std::path::PathBuf;

use regia_ecs::prelude::*;
use regia_matgraph::{ColorSpace, GraphAlphaMode, Node, Shading};
use serde_json::{Value, json};

use super::tidy::{self, IgnoredBy, SlotChannel};
use super::*;
use crate::canvas_keys::test_input::{frame, key, tab_to};
use crate::command::UndoStack;

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = agent::methods()
        .into_iter()
        .find(|(s, _)| s.name == method)
        .unwrap_or_else(|| panic!("no method {method}"));
    handler(world, &params)
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params).unwrap_or_else(|e| panic!("{method}: {} ({:?})", e.message, e.data))
}

fn code(world: &mut World, method: &str, params: Value) -> String {
    let error = call(world, method, params)
        .err()
        .unwrap_or_else(|| panic!("{method} must fail"));
    error
        .data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Live: `tint` → `lit` → base color, `r` → roughness. Dead: `junk`, and the chain
/// `scrap` → `scrap2` (which also reads the live `tint`).
const GRAPH: &str = r#"(
    format_version: 6,
    name: "wall",
    nodes: {
        "tint": Vec3((0.8, 0.2, 0.1)),
        "k": Float(2.0),
        "lit": Mul("tint", "k"),
        "r": Float(0.5),
        "junk": Float(9.0),
        "scrap": Mul("tint", "junk"),
        "scrap2": Saturate("scrap"),
    },
    output: (base_color: Some("lit"), roughness: Some("r")),
)"#;

/// Packed occlusion-roughness-metallic and normal maps, and an albedo map that base color
/// samples.
const TEXTURED: &str = r#"(
    format_version: 6,
    name: "textured",
    textures: [
        (name: "orm", path: "orm.png", color_space: Srgb),
        (name: "nrm", path: "nrm.png", color_space: Srgb),
        (name: "albedo", path: "albedo.png", color_space: Srgb),
    ],
    nodes: {
        "uv": TexCoord,
        "s_orm": Sample(texture: "orm", uv: "uv"),
        "s_nrm": Sample(texture: "nrm", uv: "uv"),
        "s_alb": Sample(texture: "albedo", uv: "uv"),
        "alb": Swizzle(input: "s_alb", channels: "rgb"),
    },
    output: (base_color: Some("alb")),
)"#;

const FUNCTION: &str = r#"(
    format_version: 5,
    name: "wear",
    inputs: [(name: "x", ty: Vec3), (name: "unused", ty: Float)],
    nodes: {
        "x": Input("x"),
        "unused": Input("unused"),
        "k": Float(0.5),
        "out": Mul("x", "k"),
        "dead": Float(3.0),
    },
    outputs: { "out": "out" },
)"#;

fn project(label: &str) -> (PathBuf, World) {
    let dir = regia_test_utils::unique_temp_dir(label);
    let folder = dir.join("assets");
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::write(folder.join("wall.matgraph.ron"), GRAPH).expect("graph");
    std::fs::write(folder.join("textured.matgraph.ron"), TEXTURED).expect("graph");
    std::fs::write(folder.join("wear.matfunc.ron"), FUNCTION).expect("function");
    std::fs::write(
        folder.join("wall_red.matinst.ron"),
        r#"(format_version: 2, parent: "wall.matgraph.ron")"#,
    )
    .expect("instance");
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });
    (dir, world)
}

fn panel(world: &mut World) -> impl FnMut(&mut egui::Ui) + '_ {
    move |ui| super::panel::matgraph_editor_panel(ui, world, None)
}

const SIZE: [f32; 2] = [1400.0, 3000.0];

fn doc(world: &World) -> &MatGraphDoc {
    &world.resource::<MatGraphEditor>().doc
}

fn undo_label(world: &World) -> Option<String> {
    world.resource::<UndoStack>().next_undo()
}

/// MAT-09: cleanup removes exactly the nodes no output reads (a dead chain that reads a live
/// node goes too), as one undo step that brings them all back; a clean graph pushes no entry.
/// A function keeps its `Input` nodes; an instance and an output-less graph are refused.
#[test]
fn cleanup_removes_unreachable_nodes_in_one_undo_step() {
    let (_dir, mut world) = project("matgraph-tidy-cleanup");
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/wall.matgraph.ron" }),
    );
    assert_eq!(
        tidy::unreachable_nodes(doc(&world)),
        vec!["junk", "scrap", "scrap2"]
    );
    {
        let mut editor = world.resource_mut::<MatGraphEditor>();
        editor.doc.layout.insert("junk".into(), [30.0, 40.0]);
        editor.doc.notes.reroutes.push(Reroute {
            to: "scrap".into(),
            slot: "b".into(),
            points: vec![[60.0, 70.0]],
        });
    }
    let before = doc(&world).clone();
    let gone = tidy::cleanup(&mut world).expect("cleanup");
    assert_eq!(gone, vec!["junk", "scrap", "scrap2"]);
    let names: Vec<&String> = doc(&world).graph.nodes.keys().collect();
    assert_eq!(names, vec!["k", "lit", "r", "tint"]);
    assert!(!doc(&world).layout.contains_key("junk"));
    assert!(doc(&world).notes.reroutes.is_empty());
    assert_eq!(
        undo_label(&world).as_deref(),
        Some("Material graph: clean up graph")
    );
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(
        doc(&world),
        &before,
        "one undo restores nodes and canvas annotations"
    );
    assert!(crate::command::redo_world(&mut world));
    let depth = world.resource::<UndoStack>().undo_depth();
    assert_eq!(tidy::cleanup(&mut world).expect("clean"), Vec::<String>::new());
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth,
        "nothing to remove: no undo entry"
    );

    // Every output unwired: refused, nothing goes.
    tidy::set_output(&mut world, "base_color", None).expect("unwire");
    tidy::set_output(&mut world, "roughness", None).expect("unwire");
    let err = tidy::cleanup(&mut world).expect_err("would empty the graph");
    assert!(err.contains("nothing drives an output"), "{err}");
    assert_eq!(doc(&world).graph.nodes.len(), 4);

    // A function keeps its signature's Input nodes.
    ok(
        &mut world,
        "editor.matgraph_function_open",
        json!({ "path": "assets/wear.matfunc.ron" }),
    );
    assert_eq!(tidy::cleanup(&mut world).expect("function"), vec!["dead"]);
    assert!(doc(&world).graph.nodes.contains_key("unused"));

    // An instance is read-only.
    ok(
        &mut world,
        "editor.matgraph_instance_open",
        json!({ "path": "assets/wall_red.matinst.ron" }),
    );
    assert_eq!(
        code(&mut world, "editor.matgraph_cleanup", json!({})),
        "matgraph_read_only"
    );
}

/// MAT-09 surfaces: the agent method's dry run lists without removing, the real run answers
/// the count, and the toolbar's Clean up (reached with Tab, pressed with Enter) removes the
/// nodes and reports the count in the status line.
#[test]
fn cleanup_from_agent_and_toolbar_reports_the_count() {
    let (_dir, mut world) = project("matgraph-tidy-cleanup-ui");
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/wall.matgraph.ron" }),
    );
    let dry = ok(&mut world, "editor.matgraph_cleanup", json!({ "dry_run": true }));
    assert_eq!(dry["count"], 3, "{dry}");
    assert_eq!(dry["dry_run"], true);
    assert_eq!(doc(&world).graph.nodes.len(), 7, "a dry run removes nothing");
    let done = ok(&mut world, "editor.matgraph_cleanup", json!({}));
    assert_eq!(done["removed"], json!(["junk", "scrap", "scrap2"]), "{done}");
    assert_eq!(done["count"], 3);
    assert_eq!(done["ok"], true);
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(doc(&world).graph.nodes.len(), 7);

    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], panel(&mut world));
    tab_to(&ctx, SIZE, "Clean up", false, 400, panel(&mut world));
    frame(
        &ctx,
        SIZE,
        vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        panel(&mut world),
    );
    frame(&ctx, SIZE, vec![], panel(&mut world));
    assert_eq!(
        doc(&world).graph.nodes.len(),
        4,
        "the toolbar removed the dead nodes"
    );
    assert_eq!(world.resource::<MatGraphEditor>().toast, "Removed 3 unused nodes");
    assert_eq!(
        undo_label(&world).as_deref(),
        Some("Material graph: clean up graph")
    );
}

/// MAT-13: the shading decides which surface outputs are dimmed, and why: lit and opaque
/// ignores alpha only; unlit ignores the lighting inputs; a mask or blend mode reads alpha.
/// The agent method answers the same list with the reason text and whether each is wired.
#[test]
fn ignored_outputs_follow_shading_and_blend_mode() {
    let lit = Shading::default();
    assert_eq!(tidy::ignored_outputs(&lit), vec![("alpha", IgnoredBy::Opaque)]);
    let unlit = Shading {
        unlit: true,
        ..Shading::default()
    };
    assert_eq!(
        tidy::ignored_outputs(&unlit),
        vec![
            ("alpha", IgnoredBy::Opaque),
            ("metallic", IgnoredBy::Unlit),
            ("roughness", IgnoredBy::Unlit),
            ("normal", IgnoredBy::Unlit),
            ("occlusion", IgnoredBy::Unlit),
            ("emissive", IgnoredBy::Unlit),
        ]
    );
    for mode in [
        GraphAlphaMode::Mask(0.5),
        GraphAlphaMode::Blend,
        GraphAlphaMode::Premultiplied,
        GraphAlphaMode::Additive,
    ] {
        let shading = Shading {
            alpha_mode: mode,
            ..Shading::default()
        };
        assert!(tidy::ignored_outputs(&shading).is_empty(), "{mode:?} reads alpha");
        let unlit_mode = Shading {
            alpha_mode: mode,
            unlit: true,
            ..Shading::default()
        };
        assert!(
            !tidy::ignored_outputs(&unlit_mode)
                .iter()
                .any(|(s, _)| *s == "alpha"),
            "unlit {mode:?} still reads alpha"
        );
        assert_eq!(tidy::ignored_outputs(&unlit_mode).len(), 5);
    }
    for (slot, _) in tidy::ignored_outputs(&unlit) {
        assert!(
            !["base_color", "world_position_offset"].contains(&slot),
            "unlit reads {slot}"
        );
    }

    let (_dir, mut world) = project("matgraph-tidy-ignored");
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/wall.matgraph.ron" }),
    );
    let answer = ok(&mut world, "editor.matgraph_ignored_outputs", json!({}));
    assert_eq!(answer["ignored"][0]["slot"], "alpha", "{answer}");
    assert_eq!(answer["ignored"][0]["why"], "opaque");
    assert_eq!(answer["ignored"][0]["wired"], false);
    assert!(
        answer["ignored"][0]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("opaque")),
        "{answer}"
    );
    ok(
        &mut world,
        "editor.matgraph_edit",
        json!({ "op": "shading", "shading": "(unlit: true, alpha_mode: Blend)" }),
    );
    let answer = ok(&mut world, "editor.matgraph_ignored_outputs", json!({}));
    let slots: Vec<&str> = answer["ignored"]
        .as_array()
        .expect("list")
        .iter()
        .filter_map(|r| r["slot"].as_str())
        .collect();
    assert_eq!(
        slots,
        vec!["metallic", "roughness", "normal", "occlusion", "emissive"]
    );
    assert_eq!(
        answer["ignored"][1]["wired"], true,
        "roughness is wired: {answer}"
    );
    // The canvas draws with the dimmed sink (no panic, bounded work per pin).
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], panel(&mut world));

    ok(
        &mut world,
        "editor.matgraph_function_open",
        json!({ "path": "assets/wear.matfunc.ron" }),
    );
    let answer = ok(&mut world, "editor.matgraph_ignored_outputs", json!({}));
    assert_eq!(answer["ignored"], json!([]), "a function has no surface outputs");
}

fn texture(world: &World, name: &str) -> ColorSpace {
    doc(world)
        .graph
        .textures
        .iter()
        .find(|t| t.name == name)
        .map(|t| t.color_space)
        .expect("declared")
}

/// MAT-15: a texture sample wired into a data output gets linear sampling and the output's
/// channel (roughness g of the packed map, normal decoded), as its own undo step after the
/// wire; a texture base color also samples stays sRGB; color outputs and already set-up slots
/// are left alone.
#[test]
fn texture_defaults_for_data_slots_undo_separately() {
    let (_dir, mut world) = project("matgraph-tidy-texture");
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/textured.matgraph.ron" }),
    );
    let done = tidy::set_output(&mut world, "roughness", Some("s_orm"))
        .expect("wire")
        .expect("defaults applied");
    assert_eq!(done.channel, SlotChannel::Channel('g'));
    assert!(done.linear);
    assert_eq!(done.kept_srgb_for, None);
    let adapter = done.adapter.clone().expect("a swizzle between");
    assert_eq!(
        doc(&world).graph.nodes.get(&adapter),
        Some(&Node::Swizzle {
            input: "s_orm".into(),
            channels: "g".into(),
        })
    );
    assert_eq!(doc(&world).sink_get("roughness"), Some(adapter.as_str()));
    assert_eq!(texture(&world, "orm"), ColorSpace::Linear);
    assert_eq!(
        undo_label(&world).as_deref(),
        Some("Material graph: texture defaults")
    );
    let toast = tidy::defaults_toast(&done);
    assert!(toast.contains("roughness reads g of orm"), "{toast}");

    // One undo keeps the raw wire and drops the defaults; a second drops the wire.
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(doc(&world).sink_get("roughness"), Some("s_orm"));
    assert_eq!(texture(&world, "orm"), ColorSpace::Srgb);
    assert!(!doc(&world).graph.nodes.contains_key(&adapter));
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(doc(&world).sink_get("roughness"), None);

    // Metallic from the same packed map: channel b.
    let metal = tidy::set_output(&mut world, "metallic", Some("s_orm"))
        .expect("wire")
        .expect("defaults");
    assert_eq!(metal.channel, SlotChannel::Channel('b'));

    // Normal: decoded, linear.
    let normal = tidy::set_output(&mut world, "normal", Some("s_nrm"))
        .expect("wire")
        .expect("defaults");
    assert_eq!(normal.channel, SlotChannel::Normal);
    let unpack = normal.adapter.expect("unpack");
    assert_eq!(
        doc(&world).graph.nodes.get(&unpack),
        Some(&Node::UnpackNormal("s_nrm".into()))
    );
    assert_eq!(texture(&world, "nrm"), ColorSpace::Linear);

    // Occlusion from the albedo map, which base color samples: channel r, color space kept.
    let occ = tidy::set_output(&mut world, "occlusion", Some("s_alb"))
        .expect("wire")
        .expect("defaults");
    assert_eq!(occ.channel, SlotChannel::Channel('r'));
    assert!(!occ.linear);
    assert_eq!(occ.kept_srgb_for.as_deref(), Some("base_color"));
    assert_eq!(texture(&world, "albedo"), ColorSpace::Srgb);

    // A color output and an already set-up slot: nothing to do, no undo entry.
    let depth = world.resource::<UndoStack>().undo_depth();
    assert_eq!(
        tidy::texture_defaults(&mut world, "base_color").expect("color"),
        None
    );
    assert_eq!(
        tidy::texture_defaults(&mut world, "roughness").expect("unwired"),
        None
    );
    assert_eq!(
        tidy::texture_defaults(&mut world, "normal").expect("set up"),
        None
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);

    // The agent twin: a raw wire through matgraph_edit, then the defaults.
    ok(
        &mut world,
        "editor.matgraph_edit",
        json!({ "op": "output", "slot": "roughness", "from": "s_orm" }),
    );
    let answer = ok(
        &mut world,
        "editor.matgraph_texture_defaults",
        json!({ "slot": "roughness" }),
    );
    assert_eq!(answer["applied"], true, "{answer}");
    assert_eq!(answer["channel"], "g");
    assert_eq!(answer["texture"], "orm");
    assert_eq!(answer["ok"], true, "the graph compiles: {answer}");
    let again = ok(
        &mut world,
        "editor.matgraph_texture_defaults",
        json!({ "slot": "roughness" }),
    );
    assert_eq!(again["applied"], false);
    assert_eq!(
        code(
            &mut world,
            "editor.matgraph_texture_defaults",
            json!({ "slot": "sheen" })
        ),
        "matgraph_edit_refused"
    );
}

/// A malformed dry-run flag cannot turn a preview request into a destructive cleanup.
#[test]
fn cleanup_rejects_non_boolean_dry_run_without_editing() {
    let (_dir, mut world) = project("matgraph-tidy-dry-run-type");
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/wall.matgraph.ron" }),
    );
    let before = doc(&world).clone();
    let depth = world.resource::<UndoStack>().undo_depth();
    for value in [json!("true"), json!(1), json!(null), json!([]), json!({})] {
        let error = call(&mut world, "editor.matgraph_cleanup", json!({ "dry_run": value }))
            .expect_err("dry_run must be boolean");
        assert_eq!(error.code, regia_agent::protocol::INVALID_PARAMS);
        assert_eq!(
            error.data.as_ref().and_then(|d| d.get("code")),
            Some(&json!("invalid_params"))
        );
        assert_eq!(doc(&world).graph, before.graph);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    }
}

/// Cycles and dangling inputs remain editable while cleanup removes only unreachable nodes.
#[test]
fn cleanup_terminates_on_cycles_and_preserves_reachable_errors() {
    let mut doc = MatGraphDoc::default();
    doc.graph
        .nodes
        .insert("live_a".into(), Node::Saturate("live_b".into()));
    doc.graph
        .nodes
        .insert("live_b".into(), Node::Saturate("live_a".into()));
    doc.graph
        .nodes
        .insert("dead_a".into(), Node::Saturate("dead_b".into()));
    doc.graph
        .nodes
        .insert("dead_b".into(), Node::Saturate("dead_a".into()));
    doc.graph
        .nodes
        .insert("dangling".into(), Node::Saturate("missing".into()));
    doc.set_output("base_color", Some("live_a"))
        .expect("cycle output");
    doc.set_output("roughness", Some("dangling"))
        .expect("dangling output");
    assert_eq!(
        tidy::cleanup_doc(&mut doc).expect("cleanup"),
        vec!["dead_a", "dead_b"]
    );
    assert_eq!(doc.graph.nodes.len(), 3);
    assert_eq!(doc.graph.nodes["live_a"], Node::Saturate("live_b".into()));
    assert_eq!(doc.graph.nodes["live_b"], Node::Saturate("live_a".into()));
    assert_eq!(doc.graph.nodes["dangling"], Node::Saturate("missing".into()));
}

/// A pre-existing channel stays selected, and the response reports what the slot actually reads.
#[test]
fn texture_defaults_preserve_and_report_a_manual_channel() {
    let (_dir, mut world) = project("matgraph-tidy-manual-channel");
    ok(
        &mut world,
        "editor.matgraph_open",
        json!({ "path": "assets/textured.matgraph.ron" }),
    );
    {
        let mut editor = world.resource_mut::<MatGraphEditor>();
        editor
            .doc
            .add_node(
                Some("manual"),
                Node::Swizzle {
                    input: "s_orm".into(),
                    channels: "r".into(),
                },
                None,
            )
            .expect("manual channel");
        editor.doc.set_output("roughness", Some("manual")).expect("wire");
    }
    let answer = ok(
        &mut world,
        "editor.matgraph_texture_defaults",
        json!({ "slot": "roughness" }),
    );
    assert_eq!(answer["channel"], "r", "report the preserved channel: {answer}");
    assert!(answer["adapter"].is_null(), "no new adapter: {answer}");
    assert_eq!(texture(&world, "orm"), ColorSpace::Linear);
    assert_eq!(doc(&world).sink_get("roughness"), Some("manual"));
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(texture(&world, "orm"), ColorSpace::Srgb);
    assert_eq!(
        doc(&world).graph.nodes["manual"],
        Node::Swizzle {
            input: "s_orm".into(),
            channels: "r".into()
        }
    );
}

/// A shared linear texture gets a data adapter without claiming to retain sRGB sampling.
#[test]
fn texture_defaults_report_shared_linear_sampling_accurately() {
    for color_slot in ["base_color", "emissive"] {
        let (_dir, mut world) = project("matgraph-tidy-shared-linear");
        ok(
            &mut world,
            "editor.matgraph_open",
            json!({ "path": "assets/textured.matgraph.ron" }),
        );
        {
            let mut editor = world.resource_mut::<MatGraphEditor>();
            let albedo = editor
                .doc
                .graph
                .textures
                .iter_mut()
                .find(|t| t.name == "albedo")
                .expect("albedo declaration");
            albedo.color_space = ColorSpace::Linear;
            editor.doc.set_output("base_color", None).expect("clear color");
            editor
                .doc
                .set_output(color_slot, Some("alb"))
                .expect("color wire");
            editor
                .doc
                .set_output("occlusion", Some("s_alb"))
                .expect("data wire");
        }
        let mut preview = doc(&world).clone();
        let done = tidy::apply_texture_defaults(&mut preview, "occlusion")
            .expect("defaults")
            .expect("adapter inserted");
        assert_eq!(done.kept_srgb_for, None, "{color_slot} shares a linear texture");
        assert!(!done.linear, "sampling was already linear");
        let toast = tidy::defaults_toast(&done);
        assert!(!toast.contains("sRGB"), "{toast}");
        let answer = ok(
            &mut world,
            "editor.matgraph_texture_defaults",
            json!({ "slot": "occlusion" }),
        );
        assert_eq!(answer["applied"], true, "{answer}");
        assert_eq!(answer["channel"], "r", "{answer}");
        assert_eq!(answer["linear"], false, "{answer}");
        assert!(answer["kept_srgb_for"].is_null(), "{answer}");
        assert!(answer["adapter"].is_string(), "{answer}");
        assert_eq!(texture(&world, "albedo"), ColorSpace::Linear);
        let again = ok(
            &mut world,
            "editor.matgraph_texture_defaults",
            json!({ "slot": "occlusion" }),
        );
        assert_eq!(again["applied"], false, "{again}");
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(doc(&world).sink_get("occlusion"), Some("s_alb"));
        assert_eq!(texture(&world, "albedo"), ColorSpace::Linear);
        assert_eq!(doc(&world).sink_get(color_slot), Some("alb"));
    }
}

/// Cleanup follows a named reroute from its usage to its declaration and what feeds it.
#[test]
fn cleanup_keeps_what_a_named_reroute_reads() {
    let mut doc = MatGraphDoc::default();
    let nodes = [
        ("tint", Node::Vec3([1.0, 0.0, 0.0])),
        (
            "decl",
            Node::NamedRerouteDecl {
                name: "t".into(),
                input: "tint".into(),
            },
        ),
        ("read", Node::NamedRerouteUse("t".into())),
        ("dead", Node::Float(1.0)),
    ];
    for (name, node) in nodes {
        doc.add_node(Some(name), node, None).expect("add");
    }
    doc.set_output("base_color", Some("read")).expect("output");
    assert_eq!(tidy::cleanup_doc(&mut doc).expect("cleanup"), ["dead"]);
    assert!(model::diagnose(&doc.graph, None, None).ok);
}

/// Cleanup keeps the nodes a layer's mask reads, with or without a wired surface output.
#[test]
fn cleanup_keeps_what_a_layer_mask_reads() {
    for wired in [false, true] {
        let mut doc = MatGraphDoc::default();
        doc.add_node(Some("k"), Node::Float(0.5), None).expect("add");
        doc.add_node(Some("mask"), Node::Saturate("k".into()), None)
            .expect("add");
        doc.add_node(Some("dead"), Node::Float(1.0), None).expect("add");
        if wired {
            doc.add_node(Some("rough"), Node::Float(0.2), None).expect("add");
            doc.set_output("roughness", Some("rough")).expect("output");
        }
        let mut slot = regia_matgraph::MaterialLayerSlot::new("top", "assets/top.matlayer.ron");
        slot.mask_node = Some("mask".into());
        doc.graph.layers.push(slot);
        assert_eq!(
            tidy::cleanup_doc(&mut doc).expect("cleanup"),
            ["dead"],
            "wired: {wired}"
        );
    }
}
