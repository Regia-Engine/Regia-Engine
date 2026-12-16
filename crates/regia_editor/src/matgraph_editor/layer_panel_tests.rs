// SPDX-License-Identifier: MPL-2.0
//! Tests of the layer stack section (MAT-10, spec 80 § 14 item 8): the list top to bottom, keyboard
//! reorder, visibility and removal, the base entry's protection, Add at the cap and above the
//! selection, the solo and mask preview modes, the new-shader badge, per-entry overrides on a
//! graph and on an instance with their resets, accessible names, and one undo step per edit.

use std::path::{Path, PathBuf};

use egui::accesskit::TreeUpdate;
use egui::{Key, Modifiers};
use regia_ecs::prelude::*;
use regia_matgraph::{
    LayerPreviewMode, MaterialGraph, MaterialInstance, MaterialLayer, MaterialLayerSlot, Node, ParamDecl,
    ParamValue,
};

use super::layer_panel::{add_index, drop_move};
use super::*;
use crate::canvas_keys::test_input::{frame, key, tab_to};
use crate::command::UndoStack;

const SIZE: [f32; 2] = [900.0, 1600.0];

fn flat_layer(name: &str, rgb: [f32; 3]) -> MaterialLayer {
    let mut layer = MaterialLayer::new(name);
    layer.params.push(ParamDecl::new("tint", ParamValue::Color(rgb)));
    layer.params.push(ParamDecl::new("rough", ParamValue::Float(0.6)));
    layer.nodes.insert("tint".into(), Node::Param("tint".into()));
    layer.nodes.insert("r".into(), Node::Param("rough".into()));
    layer.output.base_color = Some("tint".into());
    layer.output.roughness = Some("r".into());
    layer
}

fn write(path: &Path, text: &str) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).expect("dir");
    }
    std::fs::write(path, text).expect("write");
}

/// A project with red, blue and green layer assets and `layered.matgraph.ron` stacking
/// `entries` of them (bottom to top) by name, plus an instance of it.
fn project(label: &str, entries: &[&str]) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(label);
    for (name, rgb) in [
        ("red", [0.9, 0.05, 0.05]),
        ("blue", [0.05, 0.1, 0.9]),
        ("green", [0.05, 0.85, 0.1]),
    ] {
        write(
            &root.join(format!("assets/materials/{name}.matlayer.ron")),
            &flat_layer(name, rgb).to_ron().expect("layer ron"),
        );
    }
    let mut graph = MaterialGraph::new("layered");
    graph.shading.unlit = true;
    let mut used = std::collections::BTreeMap::<&str, usize>::new();
    for asset in entries {
        let n = used.entry(asset).or_default();
        *n += 1;
        let slot_name = if *n == 1 {
            (*asset).to_string()
        } else {
            format!("{asset}_{n}")
        };
        graph.layers.push(MaterialLayerSlot::new(
            slot_name,
            format!("assets/materials/{asset}.matlayer.ron"),
        ));
    }
    write(
        &root.join("assets/materials/layered.matgraph.ron"),
        &graph.to_ron().expect("graph ron"),
    );
    write(
        &root.join("assets/materials/layered_inst.matinst.ron"),
        &MaterialInstance::new("layered.matgraph.ron")
            .to_ron()
            .expect("instance ron"),
    );
    root
}

fn world_with(root: &Path, file: &str) -> World {
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    let mut editor = MatGraphEditor {
        root: Some(root.to_path_buf()),
        ..MatGraphEditor::default()
    };
    let path = root.join("assets/materials").join(file);
    // `open` parses a graph. An instance file's `parent` field is not a graph field, so an
    // instance tab goes through `open_instance` (the parent graph stays read-only).
    if file.ends_with(".matinst.ron") {
        let text = std::fs::read_to_string(&path).expect("instance text");
        let instance = MaterialInstance::from_ron(&text).expect("instance ron");
        let parent = instance_parent_path(Some(&path), Some(root), &instance.parent).expect("parent path");
        editor.open_instance(&path, &parent).expect("open instance");
    } else {
        editor.open(&path).expect("open");
    }
    world.insert_resource(editor);
    world
}

/// Labels whose text starts with `prefix`, in AccessKit child order.
///
/// The update's node list is unordered. egui records paint order by pushing each new node onto
/// its parent's children, which is the order a screen reader walks.
fn labels_in_tree_order(update: &TreeUpdate, prefix: &str) -> Vec<String> {
    let Some(root) = update.tree.as_ref().map(|tree| tree.root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut stack = vec![root];
    let mut seen = Vec::new();
    while let Some(id) = stack.pop() {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        let Some((_, node)) = update.nodes.iter().find(|(node_id, _)| *node_id == id) else {
            continue;
        };
        if let Some(label) = node.label().filter(|label| label.starts_with(prefix)) {
            out.push(label.to_string());
        }
        let children: Vec<_> = node.children().to_vec();
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    out
}

/// The layer stack section alone, its edits applied after each frame as the panel does.
fn section(world: &mut World) -> impl FnMut(&mut egui::Ui) + '_ {
    move |ui| {
        let mut pending = Vec::new();
        {
            let mut editor = world.resource_mut::<MatGraphEditor>();
            let diag = editor.diagnostics().clone();
            super::layer_panel::layer_stack_ui(ui, &mut editor, None, &diag, &mut pending);
        }
        apply_pending(world, pending);
    }
}

fn names(world: &World) -> Vec<String> {
    world
        .resource::<MatGraphEditor>()
        .doc
        .graph
        .layers
        .iter()
        .map(|s| s.name.clone())
        .collect()
}

fn press(ctx: &egui::Context, world: &mut World, name: &str) -> TreeUpdate {
    tab_to(ctx, SIZE, name, false, 200, section(world));
    frame(ctx, SIZE, vec![key(Key::Enter, Modifiers::NONE)], section(world))
}

fn node_disabled(update: &TreeUpdate, label: &str) -> Option<bool> {
    update
        .nodes
        .iter()
        .find(|(_, n)| n.label() == Some(label))
        .map(|(_, n)| n.is_disabled())
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

/// Drops onto or below the base entry, and drags of the base entry, are refused; Add goes above
/// the selected entry, else on top; an empty stack takes its base at 0.
#[test]
fn layer_panel_drop_and_add_rules() {
    assert_eq!(drop_move(2, 1, 3), Some((2, 1)));
    assert_eq!(drop_move(1, 2, 3), Some((1, 2)));
    assert_eq!(drop_move(2, 0, 3), None, "nothing lands on the base");
    assert_eq!(drop_move(0, 2, 3), None, "the base never moves");
    assert_eq!(drop_move(1, 1, 3), None);
    assert_eq!(drop_move(1, 3, 3), None);
    assert_eq!(add_index(None, 0), None);
    assert_eq!(add_index(None, 3), Some(3));
    assert_eq!(add_index(Some(0), 3), Some(1));
    assert_eq!(add_index(Some(2), 3), Some(3));
}

/// The rows list top to bottom; Move down and Move up reorder from the keyboard, each one undo
/// step; the base row's controls are disabled; hiding an entry keeps its settings.
#[test]
fn layer_panel_lists_top_to_bottom_and_reorders_from_the_keyboard() {
    let root = project("layer-panel-order", &["red", "blue", "green"]);
    let mut world = world_with(&root, "layered.matgraph.ron");
    let ctx = egui::Context::default();
    let first = frame(&ctx, SIZE, vec![], section(&mut world));
    let rows = labels_in_tree_order(&first, "Select layer ");
    assert_eq!(
        rows,
        ["Select layer green", "Select layer blue", "Select layer red"],
        "top entry first"
    );
    assert_eq!(node_disabled(&first, "Move layer red up"), Some(true));
    assert_eq!(node_disabled(&first, "Remove layer red"), Some(true));
    assert_eq!(node_disabled(&first, "Show layer red"), Some(true));
    assert_eq!(
        node_disabled(&first, "Move layer blue down"),
        Some(true),
        "blue sits on the base"
    );

    let before = depth(&world);
    press(&ctx, &mut world, "Move layer green down");
    assert_eq!(names(&world), ["red", "green", "blue"]);
    assert_eq!(depth(&world), before + 1, "one undo step");
    crate::command::undo_world(&mut world);
    assert_eq!(names(&world), ["red", "blue", "green"]);
    press(&ctx, &mut world, "Move layer blue up");
    assert_eq!(names(&world), ["red", "green", "blue"]);

    // Hide blue: the entry stays with its settings.
    press(&ctx, &mut world, "Show layer blue");
    {
        let layers = &world.resource::<MatGraphEditor>().doc.graph.layers;
        assert!(!layers[2].enabled, "blue hidden");
        assert_eq!(layers[2].layer, "assets/materials/blue.matlayer.ron");
    }
    press(&ctx, &mut world, "Show layer blue");
    assert!(world.resource::<MatGraphEditor>().doc.graph.layers[2].enabled);
    let _ = std::fs::remove_dir_all(&root);
}

/// Add is disabled at eight entries; below the cap it inserts above the selected entry; Remove
/// of an upper entry is one undo step.
#[test]
fn layer_panel_add_caps_at_eight_and_inserts_above_the_selection() {
    let full = ["red", "blue", "green", "red", "blue", "green", "red", "blue"];
    let root = project("layer-panel-cap", &full);
    let mut world = world_with(&root, "layered.matgraph.ron");
    let ctx = egui::Context::default();
    world.resource_mut::<MatGraphEditor>().ui.layers.add_layer = "assets/materials/green.matlayer.ron".into();
    let update = frame(&ctx, SIZE, vec![], section(&mut world));
    assert_eq!(node_disabled(&update, "Add layer"), Some(true), "the cap");

    press(&ctx, &mut world, "Remove layer blue_3");
    assert_eq!(names(&world).len(), 7);
    press(&ctx, &mut world, "Select layer blue");
    assert_eq!(world.resource::<MatGraphEditor>().ui.layers.selected, Some(1));
    world.resource_mut::<MatGraphEditor>().ui.layers.add_layer = "assets/materials/green.matlayer.ron".into();
    let before = depth(&world);
    let update = frame(&ctx, SIZE, vec![], section(&mut world));
    assert_eq!(node_disabled(&update, "Add layer"), Some(false));
    press(&ctx, &mut world, "Add layer");
    assert_eq!(depth(&world), before + 1);
    let layers = names(&world);
    assert_eq!(layers.len(), 8);
    assert_eq!(layers[2], "green_3", "inserted above the selected entry");
    let update = frame(&ctx, SIZE, vec![], section(&mut world));
    assert_eq!(node_disabled(&update, "Add layer"), Some(true));
    let _ = std::fs::remove_dir_all(&root);
}

/// An empty material starts its stack from the Add row: the first entry is the base.
#[test]
fn layer_panel_empty_material_adds_its_base_entry() {
    let root = project("layer-panel-empty", &[]);
    let mut world = world_with(&root, "layered.matgraph.ron");
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], section(&mut world));
    tab_to(
        &ctx,
        SIZE,
        "New layer asset path",
        false,
        200,
        section(&mut world),
    );
    frame(
        &ctx,
        SIZE,
        vec![crate::canvas_keys::test_input::text(
            "assets/materials/red.matlayer.ron",
        )],
        section(&mut world),
    );
    press(&ctx, &mut world, "Add layer");
    assert_eq!(names(&world), ["red"]);
    let update = frame(&ctx, SIZE, vec![], section(&mut world));
    assert!(
        update
            .nodes
            .iter()
            .any(|(_, n)| n.label() == Some("Select layer red")),
        "the new base row"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Solo and Show mask set the preview mode of the selected entry, the preview source composes
/// that mode, and the mode falls back to the full stack when its entry goes away.
#[test]
fn layer_panel_solo_and_mask_drive_the_preview_source() {
    let root = project("layer-panel-preview", &["red", "blue"]);
    let mut world = world_with(&root, "layered.matgraph.ron");
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], section(&mut world));
    press(&ctx, &mut world, "Select layer blue");
    press(&ctx, &mut world, "Preview layer blue alone");
    assert_eq!(
        world.resource::<MatGraphEditor>().ui.layers.preview,
        LayerPreviewMode::Solo(1)
    );
    {
        let editor = world.resource::<MatGraphEditor>();
        let solo = editor
            .preview_source_for_layer(LayerPreviewMode::Solo(1))
            .expect("solo source");
        let full = editor.preview_source().expect("full source");
        assert_ne!(solo.graph, full.graph, "solo draws a different graph");
    }
    press(&ctx, &mut world, "Preview the mask of layer blue");
    assert_eq!(
        world.resource::<MatGraphEditor>().ui.layers.preview,
        LayerPreviewMode::Mask(1)
    );
    press(&ctx, &mut world, "Preview the full stack");
    assert_eq!(
        world.resource::<MatGraphEditor>().ui.layers.preview,
        LayerPreviewMode::Full
    );
    // The preview mode is view state: no undo step.
    assert_eq!(depth(&world), 0);
    press(&ctx, &mut world, "Preview layer blue alone");
    press(&ctx, &mut world, "Remove layer blue");
    frame(&ctx, SIZE, vec![], section(&mut world));
    assert_eq!(
        world.resource::<MatGraphEditor>().ui.layers.preview,
        LayerPreviewMode::Full
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A structural edit that changes the compiled shader raises the badge; an instance override of
/// a layer parameter does not.
#[test]
fn layer_panel_new_shader_badge_follows_the_shader_key() {
    let root = project("layer-panel-badge", &["red", "blue"]);
    let mut world = world_with(&root, "layered.matgraph.ron");
    let ctx = egui::Context::default();
    let first = frame(&ctx, SIZE, vec![], section(&mut world));
    assert_eq!(node_disabled(&first, "New shader"), None, "no badge on open");
    world.resource_mut::<MatGraphEditor>().ui.layers.add_layer = "assets/materials/green.matlayer.ron".into();
    press(&ctx, &mut world, "Add layer");
    frame(&ctx, SIZE, vec![], section(&mut world));
    assert!(
        world.resource::<MatGraphEditor>().ui.layers.new_shader,
        "a new entry is a new shader"
    );

    let mut inst = world_with(&root, "layered_inst.matinst.ron");
    frame(&ctx, SIZE, vec![], section(&mut inst));
    press(&ctx, &mut inst, "Select layer blue");
    press(&ctx, &mut inst, "Override rough on layer blue");
    frame(&ctx, SIZE, vec![], section(&mut inst));
    let editor = inst.resource::<MatGraphEditor>();
    assert!(
        editor
            .doc
            .instance_meta()
            .is_some_and(|i| i.params.contains_key("layer_blue__rough")),
        "the override is set"
    );
    assert!(!editor.ui.layers.new_shader, "an override keeps the shader");
    let _ = std::fs::remove_dir_all(&root);
}

/// A graph entry's parameter override is stored on that entry only; another entry using the
/// same layer asset keeps its value.
#[test]
fn layer_panel_graph_override_stays_on_its_entry() {
    let root = project("layer-panel-override", &["red", "blue", "blue"]);
    let mut world = world_with(&root, "layered.matgraph.ron");
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], section(&mut world));
    press(&ctx, &mut world, "Select layer blue_2");
    let before = depth(&world);
    press(&ctx, &mut world, "Override rough on layer blue_2");
    assert_eq!(depth(&world), before + 1);
    let editor = world.resource::<MatGraphEditor>();
    let layers = &editor.doc.graph.layers;
    assert_eq!(
        layers[2].param_overrides.get("rough"),
        Some(&ParamValue::Float(0.6))
    );
    assert!(
        layers[1].param_overrides.is_empty(),
        "the other blue entry is unchanged"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// On an instance tab the section offers no structural controls; an entry's overrides reset to
/// the parent per entry and for the whole stack, each one undo step.
#[test]
fn layer_panel_instance_overrides_reset_per_entry_and_stack() {
    let root = project("layer-panel-instance", &["red", "blue"]);
    let mut world = world_with(&root, "layered_inst.matinst.ron");
    let ctx = egui::Context::default();
    let first = frame(&ctx, SIZE, vec![], section(&mut world));
    assert_eq!(
        node_disabled(&first, "Add layer"),
        None,
        "no Add row on an instance"
    );
    assert_eq!(node_disabled(&first, "Remove layer blue"), None);
    press(&ctx, &mut world, "Select layer blue");
    press(&ctx, &mut world, "Override rough on layer blue");
    press(&ctx, &mut world, "Override tint on layer blue");
    press(&ctx, &mut world, "Select layer red");
    press(&ctx, &mut world, "Override rough on layer red");
    let overrides = |world: &World| -> Vec<String> {
        world
            .resource::<MatGraphEditor>()
            .doc
            .instance_meta()
            .map(|i| i.params.keys().cloned().collect())
            .unwrap_or_default()
    };
    assert_eq!(
        overrides(&world),
        ["layer_blue__rough", "layer_blue__tint", "layer_red__rough"]
    );
    press(&ctx, &mut world, "Select layer blue");
    let before = depth(&world);
    press(&ctx, &mut world, "Reset layer blue to the parent");
    assert_eq!(depth(&world), before + 1, "one undo step");
    assert_eq!(overrides(&world), ["layer_red__rough"]);
    press(&ctx, &mut world, "Reset every layer override to the parent");
    assert!(overrides(&world).is_empty());
    crate::command::undo_world(&mut world);
    assert_eq!(overrides(&world), ["layer_red__rough"]);
    let _ = std::fs::remove_dir_all(&root);
}

/// Every interactive widget of the section has an accessible name, on a graph and an instance.
#[test]
fn layer_panel_controls_are_named() {
    let root = project("layer-panel-a11y", &["red", "blue"]);
    for file in ["layered.matgraph.ron", "layered_inst.matinst.ron"] {
        let mut world = world_with(&root, file);
        world.resource_mut::<MatGraphEditor>().ui.layers.selected = Some(1);
        let ctx = egui::Context::default();
        frame(&ctx, SIZE, vec![], section(&mut world));
        let update = frame(&ctx, SIZE, vec![], section(&mut world));
        assert_eq!(
            crate::a11y_audit::unnamed_widgets(&update),
            Vec::<String>::new(),
            "{file}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// The details column draws the section on a graph tab (no GPU).
#[test]
fn layer_panel_is_in_the_details_column() {
    let root = project("layer-panel-column", &["red", "blue"]);
    let mut world = world_with(&root, "layered.matgraph.ron");
    let ctx = egui::Context::default();
    let update = frame(&ctx, [1400.0, 2400.0], vec![], |ui| {
        super::panel::matgraph_editor_panel(ui, &mut world, None);
    });
    assert!(
        update
            .nodes
            .iter()
            .any(|(_, n)| n.label() == Some("Select layer blue")),
        "the stack rows are in the details column"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// New ▸ Material layer writes a `.matlayer.ron` named after the file that loads, and that a
/// material stacks and composes as its base entry; the kind is in the New menu and a path with
/// another extension is refused.
#[test]
fn new_material_layer_asset_stacks_and_composes() {
    use crate::content::{NewAssetKind, create_asset};
    let root = project("layer-panel-new-asset", &[]);
    assert!(
        NewAssetKind::ALL.contains(&NewAssetKind::MaterialLayer),
        "in the New menu"
    );
    assert_eq!(
        NewAssetKind::parse("material_layer"),
        Ok(NewAssetKind::MaterialLayer)
    );
    assert!(
        create_asset(
            &root,
            NewAssetKind::MaterialLayer,
            "assets/materials/coat.matgraph.ron"
        )
        .is_err()
    );
    let made = create_asset(
        &root,
        NewAssetKind::MaterialLayer,
        "assets/materials/coat.matlayer.ron",
    )
    .expect("create");
    assert_eq!(made, "assets/materials/coat.matlayer.ron");
    let text = std::fs::read_to_string(root.join(&made)).expect("layer file");
    let layer = MaterialLayer::from_ron(&text).expect("the new layer loads");
    assert_eq!(layer.name, "coat");
    let mut world = world_with(&root, "layered.matgraph.ron");
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], section(&mut world));
    world.resource_mut::<MatGraphEditor>().ui.layers.add_layer = made.clone();
    press(&ctx, &mut world, "Add layer");
    assert_eq!(names(&world), ["coat"]);
    frame(&ctx, SIZE, vec![], section(&mut world));
    let editor = world.resource::<MatGraphEditor>();
    let view = editor.ui.layers.view().expect("view");
    assert!(view.errors.is_empty(), "{:?}", view.errors);
    let params: Vec<&str> = view.entries[0].params.iter().map(|r| r.param.as_str()).collect();
    assert_eq!(params, ["roughness", "tint"]);
    let _ = std::fs::remove_dir_all(&root);
}
