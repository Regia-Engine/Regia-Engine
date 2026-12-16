// SPDX-License-Identifier: MPL-2.0
//! The Inspector header's history (Back, Forward, the docked list) and the asset card, driven from
//! the keyboard and read back from the AccessKit tree.

use regia_scene::prelude::{Name, Transform};

use super::*;
use crate::canvas_keys::test_input::{focused_name, key, tab_to};
use crate::selection::{InspectedAsset, SelectionHistory};

const SIZE: [f32; 2] = [900.0, 1200.0];
const ROCK: &str = "assets/props/rock.material.ron";

fn app() -> regia_app::App {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>();
    app
}

/// Every node's spoken text of `update`, whatever its role. A button's accessible name is its
/// label; a plain label (like the asset card's path) stores its text as the node's value, so both
/// are read (`a11y_audit::label_names` reads the same way).
fn all_labels(update: &egui::accesskit::TreeUpdate) -> Vec<String> {
    update
        .nodes
        .iter()
        .filter_map(|(_, node)| node.label().or_else(|| node.value()).map(str::to_string))
        .collect()
}

fn frame(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>) -> egui::accesskit::TreeUpdate {
    crate::canvas_keys::test_input::frame(ctx, SIZE, events, |ui| inspector_panel(ui, world))
}

/// A world whose history is [the Lamp entity, the rock material], showing the material.
fn lamp_then_asset() -> (regia_app::App, Entity) {
    let mut app = app();
    let world = app.world_mut();
    let lamp = world.spawn((Name::new("Lamp"), Transform::default())).id();
    world
        .get_resource_or_insert_with(Selection::default)
        .select(lamp, crate::selection::SelectMode::Replace);
    crate::selection::track(world);
    world.resource_mut::<Selection>().clear();
    world.insert_resource(InspectedAsset(Some(ROCK.to_owned())));
    assert!(crate::selection::track(world), "the asset is a history entry");
    (app, lamp)
}

/// INS-07: with an asset shown (nothing selected), the header's Back and Forward are reached with
/// Tab and pressed with Space: Back selects the entity, Forward shows the asset again; neither is
/// an undo entry.
#[test]
fn header_back_and_forward_move_through_entities_and_assets() {
    let (mut app, lamp) = lamp_then_asset();
    let world = app.world_mut();
    let ctx = egui::Context::default();
    let update = frame(&ctx, world, vec![]);
    let labels = all_labels(&update);
    assert!(
        labels.iter().any(|l| l == ROCK),
        "the asset card shows the path: {labels:?}"
    );
    tab_to(&ctx, SIZE, "Back (Alt+Left)", false, 12, |ui| {
        inspector_panel(ui, world)
    });
    frame(&ctx, world, vec![key(egui::Key::Space, egui::Modifiers::NONE)]);
    frame(&ctx, world, vec![]);
    assert_eq!(
        world.resource::<Selection>().entities(),
        [lamp],
        "Back selects the entity"
    );
    assert_eq!(crate::selection::inspected_asset(world), None);
    tab_to(&ctx, SIZE, "Forward (Alt+Right)", false, 12, |ui| {
        inspector_panel(ui, world)
    });
    frame(&ctx, world, vec![key(egui::Key::Space, egui::Modifiers::NONE)]);
    frame(&ctx, world, vec![]);
    assert!(world.resource::<Selection>().is_empty());
    assert_eq!(
        crate::selection::inspected_asset(world),
        Some(ROCK),
        "Forward shows the asset"
    );
    let undo = world.resource::<UndoStack>();
    assert_eq!(undo.undo_depth(), 0, "history moves are not edits");
    assert!(!undo.is_dirty());
}

/// INS-07: the History toggle docks the list in the Inspector (no window); a row is reached with
/// Tab and Space goes to it.
#[test]
fn history_list_docks_in_the_header_and_goes_to_a_row() {
    let (mut app, lamp) = lamp_then_asset();
    let world = app.world_mut();
    let ctx = egui::Context::default();
    frame(&ctx, world, vec![]);
    let toggle = "Show the list of what the Inspector showed";
    tab_to(&ctx, SIZE, toggle, false, 12, |ui| inspector_panel(ui, world));
    frame(&ctx, world, vec![key(egui::Key::Space, egui::Modifiers::NONE)]);
    let update = frame(&ctx, world, vec![]);
    assert!(
        world
            .resource::<crate::command_palette::PaletteFavorites>()
            .history_open
    );
    let rows = all_labels(&update);
    assert!(rows.iter().any(|l| l == "Lamp"), "{rows:?}");
    tab_to(&ctx, SIZE, "Lamp", false, 12, |ui| inspector_panel(ui, world));
    frame(&ctx, world, vec![key(egui::Key::Space, egui::Modifiers::NONE)]);
    let update = frame(&ctx, world, vec![]);
    assert_eq!(world.resource::<Selection>().entities(), [lamp]);
    assert_eq!(world.resource::<SelectionHistory>().cursor(), 0);
    assert!(
        focused_name(&update).is_some(),
        "the focus stays in the Inspector"
    );
}
