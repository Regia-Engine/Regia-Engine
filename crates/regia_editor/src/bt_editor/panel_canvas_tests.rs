// SPDX-License-Identifier: MPL-2.0
//! Panel acceptance tests of the behavior tree canvas (order badges, stacked modifiers, keyboard
//! walk) and of the blackboard key pickers.

use egui::accesskit::Role;

use super::*;
use crate::canvas_keys::test_input::{focused_name, frame, key, labels_of, raw, tab_to};

const SIZE: [f32; 2] = [1200.0, 2400.0];

fn panel(world: &mut World) -> impl FnMut(&mut egui::Ui) + '_ {
    move |ui| bt_editor_panel(ui, world)
}

/// Selector 0 runs leaf 1, then cooldown 2 guarding leaf 3; condition 4 and compare 5 are
/// unconnected.
fn stacked_tree(world: &mut World) {
    world.insert_resource(crate::command::UndoStack::new());
    let mut editor = BtEditor::default();
    editor.new_tree(None);
    world.insert_resource(editor);
    let ops = [
        add_op(DefKind::Selector, None, None),
        add_op(DefKind::Leaf, Some(0), Some("game::A".into())),
        add_op(DefKind::Cooldown, Some(0), None),
        add_op(DefKind::Leaf, Some(2), Some("game::B".into())),
        add_op(DefKind::Condition, None, None),
        add_op(DefKind::Compare, None, None),
    ];
    edit(world, "build", None, &ops).expect("builds");
}

/// The one label of `labels` that starts with `prefix` (a row name may end with its issues).
fn named<'a>(labels: &'a [String], prefix: &str) -> &'a str {
    let found: Vec<_> = labels.iter().filter(|label| label.starts_with(prefix)).collect();
    assert_eq!(found.len(), 1, "one `{prefix}` in {labels:?}");
    found[0]
}

#[test]
fn behavior_tree_canvas_panel_numbers_cards_stacks_modifiers_and_walks_them_by_keyboard() {
    let mut world = World::new();
    stacked_tree(&mut world);
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], panel(&mut world));
    let update = frame(&ctx, SIZE, vec![], panel(&mut world));
    let buttons = labels_of(&update, Role::Button);
    named(&buttons, "Step 1: selector_0");
    named(&buttons, "Step 2: leaf_1");
    let stacked = named(&buttons, "Step 3: cooldown_2, stacked on leaf_3").to_owned();
    let leaf = named(&buttons, "Step 4: leaf_3").to_owned();
    named(&buttons, "Unconnected: condition_4");
    named(&buttons, "Unconnected: compare_5");

    // Tab reaches the stacked row; Down walks to the next step; Enter selects it.
    tab_to(&ctx, SIZE, &stacked, false, 120, panel(&mut world));
    frame(
        &ctx,
        SIZE,
        vec![key(egui::Key::ArrowDown, egui::Modifiers::NONE)],
        panel(&mut world),
    );
    let update = frame(&ctx, SIZE, vec![], panel(&mut world));
    assert_eq!(focused_name(&update).as_deref(), Some(leaf.as_str()));
    frame(
        &ctx,
        SIZE,
        vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        panel(&mut world),
    );
    frame(&ctx, SIZE, vec![], panel(&mut world));
    assert_eq!(world.resource::<BtEditor>().selected, Some(3));
    frame(
        &ctx,
        SIZE,
        vec![key(egui::Key::ArrowUp, egui::Modifiers::NONE)],
        panel(&mut world),
    );
    let update = frame(&ctx, SIZE, vec![], panel(&mut world));
    assert_eq!(focused_name(&update).as_deref(), Some(stacked.as_str()));
}

#[test]
fn behavior_tree_key_pickers_list_declared_keys_and_flag_undeclared_ones() {
    let mut world = World::new();
    stacked_tree(&mut world);
    {
        let mut editor = world.resource_mut::<BtEditor>();
        editor
            .key_catalog
            .replace(vec!["target".into(), "health".into()])
            .expect("declares");
        editor.selected = Some(4);
    }
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], panel(&mut world));
    let update = frame(&ctx, SIZE, vec![], panel(&mut world));
    let combos = labels_of(&update, Role::ComboBox);
    assert!(
        combos.iter().any(|label| label == "blackboard key: (none)"),
        "the condition's key is a drop-down: {combos:?}"
    );
    // A reference from before the catalog existed is shown for repair, not hidden.
    edit(
        &mut world,
        "legacy",
        None,
        &[patch(
            2,
            Patch {
                key: Some("legacy".into()),
                ..Patch::default()
            },
        )],
    )
    .expect("sets");
    world.resource_mut::<BtEditor>().selected = Some(2);
    frame(&ctx, SIZE, vec![], panel(&mut world));
    let update = frame(&ctx, SIZE, vec![], panel(&mut world));
    let combos = labels_of(&update, Role::ComboBox);
    assert!(
        combos
            .iter()
            .any(|label| label == "observed key: legacy (undeclared)"),
        "the modifier's observed key flags the undeclared name: {combos:?}"
    );
}

// Everything below uses items the canvas panel adds, so it does not build on the outline panel.

#[test]
fn behavior_tree_canvas_positions_stack_modifiers_above_their_base_row() {
    let mut world = World::new();
    stacked_tree(&mut world);
    let positions = node_positions(world.resource::<BtEditor>());
    assert_eq!(positions[&2][0], positions[&3][0], "stacked on the leaf's card");
    assert_eq!(positions[&3][1] - positions[&2][1], ROW_HEIGHT);
    assert_eq!(
        positions[&1][1], positions[&3][1],
        "base rows of one level line up"
    );
    assert!(
        positions[&0][1] < positions[&2][1],
        "children sit below their parent"
    );
    assert!(positions[&1][0] < positions[&3][0], "siblings run left to right");
    assert_eq!(order_text(Some(3)), "3");
    assert_eq!(order_text(None), "\u{2013}");
}

#[test]
fn behavior_tree_panel_key_picks_are_one_undo_step_and_unknown_keys_are_refused() {
    let mut world = World::new();
    stacked_tree(&mut world);
    perform(
        &mut world,
        Action::DeclareKeys(parse_keys("target, health\n\n ammo ")),
    );
    assert_eq!(
        world.resource::<BtEditor>().key_catalog.names(),
        ["ammo", "health", "target"]
    );
    let depth = world.resource::<crate::command::UndoStack>().undo_depth();
    let before = world.resource::<BtEditor>().doc.clone();
    perform(
        &mut world,
        Action::SetKey {
            node: 4,
            field: KeyField::Key,
            key: "nope".into(),
        },
    );
    assert!(
        world
            .resource::<BtEditor>()
            .toast
            .contains("unknown_blackboard_key")
    );
    assert_eq!(
        world.resource::<BtEditor>().doc,
        before,
        "a refused key edits nothing"
    );
    assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), depth);

    perform(
        &mut world,
        Action::SetKey {
            node: 4,
            field: KeyField::Key,
            key: "health".into(),
        },
    );
    assert_eq!(world.resource::<BtEditor>().doc.nodes[4].key, "health");
    assert_eq!(
        world.resource::<crate::command::UndoStack>().undo_depth(),
        depth + 1,
        "a pick is one undo step"
    );
    perform(&mut world, Action::Undo);
    assert_eq!(world.resource::<BtEditor>().doc, before);
    assert_eq!(
        world.resource::<BtEditor>().key_catalog.names().len(),
        3,
        "the catalog is view state: undo keeps it"
    );

    // A blank name refuses the whole declaration and keeps the old catalog.
    perform(&mut world, Action::DeclareKeys(vec!["ok".into(), " ".into()]));
    assert!(world.resource::<BtEditor>().toast.contains("bad_blackboard_keys"));
    assert_eq!(world.resource::<BtEditor>().key_catalog.names().len(), 3);
}

fn press_canvas_key(
    ctx: &egui::Context,
    size: [f32; 2],
    k: egui::Key,
    world: &mut World,
) -> (Option<std::time::Duration>, Option<String>) {
    ctx.enable_accesskit();
    let mut out = ctx.run_ui(raw(size, vec![key(k, egui::Modifiers::NONE)]), |ui| {
        bt_editor_panel(ui, world);
    });
    out.textures_delta.clear();
    let repaint = out
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map(|viewport| viewport.repaint_delay);
    let update = frame(ctx, size, vec![], panel(world));
    (repaint, focused_name(&update))
}

#[test]
fn behavior_tree_canvas_walks_multiple_steps_with_arrows_home_and_end_and_requests_repaint() {
    let mut world = World::new();
    stacked_tree(&mut world);
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], panel(&mut world));
    let update = frame(&ctx, SIZE, vec![], panel(&mut world));
    let buttons = labels_of(&update, Role::Button);
    let step1 = named(&buttons, "Step 1: selector_0").to_owned();
    let step2 = named(&buttons, "Step 2: leaf_1").to_owned();
    let step3 = named(&buttons, "Step 3: cooldown_2, stacked on leaf_3").to_owned();
    let step4 = named(&buttons, "Step 4: leaf_3").to_owned();
    let uncon1 = named(&buttons, "Unconnected: condition_4").to_owned();
    let uncon2 = named(&buttons, "Unconnected: compare_5").to_owned();

    tab_to(&ctx, SIZE, &step1, false, 120, panel(&mut world));

    // Consecutive arrow steps cross branches in execution order without needing an idle frame.
    let (repaint, focused) = press_canvas_key(&ctx, SIZE, egui::Key::ArrowDown, &mut world);
    assert_eq!(
        repaint,
        Some(std::time::Duration::ZERO),
        "scheduling the next focus row requests a repaint"
    );
    assert_eq!(focused.as_deref(), Some(step2.as_str()));

    let (repaint, focused) = press_canvas_key(&ctx, SIZE, egui::Key::ArrowDown, &mut world);
    assert_eq!(repaint, Some(std::time::Duration::ZERO));
    assert_eq!(
        focused.as_deref(),
        Some(step3.as_str()),
        "second consecutive ArrowDown crosses to the next branch instead of leaving the canvas"
    );

    let (repaint, focused) = press_canvas_key(&ctx, SIZE, egui::Key::ArrowRight, &mut world);
    assert_eq!(repaint, Some(std::time::Duration::ZERO));
    assert_eq!(focused.as_deref(), Some(step4.as_str()));

    let (repaint, focused) = press_canvas_key(&ctx, SIZE, egui::Key::End, &mut world);
    assert_eq!(repaint, Some(std::time::Duration::ZERO));
    assert_eq!(focused.as_deref(), Some(uncon2.as_str()));

    let (repaint, focused) = press_canvas_key(&ctx, SIZE, egui::Key::ArrowLeft, &mut world);
    assert_eq!(repaint, Some(std::time::Duration::ZERO));
    assert_eq!(focused.as_deref(), Some(uncon1.as_str()));

    let (repaint, focused) = press_canvas_key(&ctx, SIZE, egui::Key::Home, &mut world);
    assert_eq!(repaint, Some(std::time::Duration::ZERO));
    assert_eq!(focused.as_deref(), Some(step1.as_str()));
}

#[test]
fn behavior_tree_canvas_keeps_focused_row_when_outside_viewport() {
    let mut world = World::new();
    stacked_tree(&mut world);
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], panel(&mut world));
    let update = frame(&ctx, SIZE, vec![], panel(&mut world));
    let buttons = labels_of(&update, Role::Button);
    let step1 = named(&buttons, "Step 1: selector_0").to_owned();

    tab_to(&ctx, SIZE, &step1, false, 120, panel(&mut world));

    // A short viewport clips the canvas below the toolbar; the focused row must stay laid out
    // so egui does not drop keyboard focus.
    let clipped = frame(&ctx, [1200.0, 120.0], vec![], panel(&mut world));
    assert_eq!(focused_name(&clipped).as_deref(), Some(step1.as_str()));
}

#[test]
fn behavior_tree_new_tree_and_open_clear_key_draft_and_canvas_focus() {
    let dir = regia_test_utils::unique_temp_dir("bt-panel-reset");
    let path = dir.join("guard.bt.ron");
    let mut world = World::new();
    stacked_tree(&mut world);
    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], panel(&mut world));

    {
        let mut editor = world.resource_mut::<BtEditor>();
        editor.ui.keys_text = "unsaved_draft".into();
        editor.ui.canvas_focus = Some(1);
        editor.save(Some(&path), false).expect("saves");
        editor.new_tree(None);
    }
    frame(&ctx, SIZE, vec![], panel(&mut world));
    {
        let editor = world.resource::<BtEditor>();
        assert!(
            editor.ui.keys_text.is_empty(),
            "new_tree clears unsubmitted key draft: {:?}",
            editor.ui.keys_text
        );
        assert_eq!(
            editor.ui.canvas_focus, None,
            "new_tree clears pending canvas focus"
        );
    }

    {
        let mut editor = world.resource_mut::<BtEditor>();
        editor.ui.keys_text = "stale_draft".into();
        editor.ui.canvas_focus = Some(0);
        editor.open(&path).expect("reopens");
    }
    frame(&ctx, SIZE, vec![], panel(&mut world));
    {
        let editor = world.resource::<BtEditor>();
        assert!(
            editor.ui.keys_text.is_empty(),
            "open clears unsubmitted key draft: {:?}",
            editor.ui.keys_text
        );
        assert_eq!(editor.ui.canvas_focus, None, "open clears pending canvas focus");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn behavior_tree_compare_other_key_picker_sets_and_clears_via_catalog() {
    let mut world = World::new();
    stacked_tree(&mut world);
    {
        let mut editor = world.resource_mut::<BtEditor>();
        editor
            .key_catalog
            .replace(vec!["target".into(), "health".into()])
            .expect("declares");
        editor.selected = Some(5);
    }
    edit(
        &mut world,
        "set literal",
        None,
        &[patch(
            5,
            Patch {
                literal: Some(BtLiteral::Bool(true)),
                ..Patch::default()
            },
        )],
    )
    .expect("sets literal");

    let ctx = egui::Context::default();
    frame(&ctx, SIZE, vec![], panel(&mut world));
    let update = frame(&ctx, SIZE, vec![], panel(&mut world));
    let combos = labels_of(&update, Role::ComboBox);
    assert!(
        combos.iter().any(|label| label == "blackboard key: (none)"),
        "compare primary key picker present: {combos:?}"
    );
    assert!(
        combos.iter().any(|label| label == "other key: (none)"),
        "compare rhs_key picker present: {combos:?}"
    );

    let depth = world.resource::<crate::command::UndoStack>().undo_depth();
    perform(
        &mut world,
        Action::SetKey {
            node: 5,
            field: KeyField::RhsKey,
            key: "target".into(),
        },
    );
    {
        let node = &world.resource::<BtEditor>().doc.nodes[5];
        assert_eq!(node.rhs_key, "target");
        assert!(node.literal.is_none(), "picking rhs_key clears the literal");
    }
    assert_eq!(
        world.resource::<crate::command::UndoStack>().undo_depth(),
        depth + 1
    );

    perform(
        &mut world,
        Action::SetKey {
            node: 5,
            field: KeyField::RhsKey,
            key: String::new(),
        },
    );
    assert!(world.resource::<BtEditor>().doc.nodes[5].rhs_key.is_empty());
}
