// SPDX-License-Identifier: MPL-2.0
//! Layer focus of the 2D tab: the painted tile layer stands out (the other tile layers are drawn
//! dimmed), and the layer keys, the dimming switch and the grid switch are rebindable palette
//! commands. Everything here is view state: none of it reaches the undo stack.

use std::collections::BTreeMap;

use regia_2d::tilemap::TileLayer;

use super::tests::{PANE, framed, map};
use super::tiles::view_quads;
use super::*;
use crate::command_palette::{self, CommandKeymap, KeyChord};
use crate::editor_keymap::{ShortcutScope, builtin_scope, dispatch_order};

/// The test map with a second tile layer `top` (index 2, half opacity) and one tile on each tile
/// layer; the painted layer is `ground` (index 1).
fn two_layer_world() -> (World, ViewCamera) {
    let mut map = map();
    map.layers.push(MapLayer::Tiles(TileLayer {
        name: "top".into(),
        visible: true,
        opacity: 0.5,
        offset: [0.0, 0.0],
        data: vec![0; 24],
        properties: BTreeMap::new(),
    }));
    assert!(map.set_tile(1, 2, 2, 1), "ground cell in the map");
    assert!(map.set_tile(2, 3, 2, 1), "top cell in the map");
    let (mut mode, view) = framed(map);
    mode.layer = 1;
    let mut world = World::new();
    world.insert_resource(mode);
    (world, view)
}

/// The drawn opacity of each layer's quads, by layer index.
fn opacities(world: &World, view: &ViewCamera) -> BTreeMap<usize, f32> {
    view_quads(world.resource::<Mode2d>(), view, PANE)
        .quads
        .iter()
        .map(|q| (q.layer, q.opacity))
        .collect()
}

fn undo_depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-5
}

/// One editor frame of the viewport's key hook with `key` pressed and no widget focused.
fn press(ctx: &egui::Context, world: &mut World, key: egui::Key) {
    let mut layout = ViewportLayout::default();
    let front = layout
        .panes
        .iter()
        .position(|p| p.kind == ViewKind::Front)
        .unwrap_or(0);
    let mut camera = EditorCamera::default();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(PANE.x, PANE.y),
        )),
        events: vec![crate::canvas_keys::test_input::key(key, egui::Modifiers::NONE)],
        ..egui::RawInput::default()
    };
    let mut out = ctx.run_ui(input, |ui| {
        viewport_frame(ui, world, &mut layout, front, &mut camera, true, false);
    });
    out.textures_delta.clear();
}

#[test]
fn the_painted_tile_layer_stands_out_and_dimming_is_view_state() {
    let (mut world, view) = two_layer_world();
    let drawn = opacities(&world, &view);
    assert_eq!(drawn[&1], 1.0, "the painted layer keeps its own opacity");
    assert!(
        close(drawn[&2], 0.5 * 0.35),
        "the other tile layer is drawn dimmed: {}",
        drawn[&2]
    );

    // Painting the top layer moves the focus.
    world.resource_mut::<Mode2d>().layer = 2;
    let drawn = opacities(&world, &view);
    assert!(close(drawn[&1], 0.35), "ground is dimmed now: {}", drawn[&1]);
    assert_eq!(drawn[&2], 0.5, "top keeps its own opacity");

    // An object layer as the target dims no tile layer.
    world.resource_mut::<Mode2d>().object_layer = Some(0);
    let drawn = opacities(&world, &view);
    assert_eq!((drawn[&1], drawn[&2]), (1.0, 0.5));
    world.resource_mut::<Mode2d>().object_layer = None;

    // The switch is on by default and is view state on the agent surface.
    let got = mode2d_get(&mut world, &serde_json::json!({})).expect("mode2d_get");
    assert_eq!(got["dim_others"], true, "dimming is on by default");
    mode2d_set(&mut world, &serde_json::json!({ "dim_others": false })).expect("mode2d_set");
    let drawn = opacities(&world, &view);
    assert_eq!(
        (drawn[&1], drawn[&2]),
        (1.0, 0.5),
        "off: every layer at its own opacity"
    );
    let got = mode2d_get(&mut world, &serde_json::json!({})).expect("mode2d_get");
    assert_eq!(got["dim_others"], false);
    assert_eq!(undo_depth(&world), 0, "view state stays off the undo stack");
}

#[test]
fn layer_keys_are_rebindable_palette_commands() {
    for (id, keys) in [
        ("mode2d.layer_next", "Period"),
        ("mode2d.layer_prev", "Comma"),
        ("mode2d.toggle_dim_layers", ""),
        ("mode2d.toggle_grid", ""),
    ] {
        let def = command_palette::find(id).unwrap_or_else(|| panic!("{id} is a palette command"));
        assert_eq!(def.shortcut, keys, "{id} built-in key");
        assert_eq!(
            builtin_scope(id),
            ShortcutScope::Viewport,
            "{id} acts in the viewport"
        );
    }

    let (mut world, _) = two_layer_world();
    let layer = |world: &World| world.resource::<Mode2d>().layer;
    command_palette::run(&mut world, "mode2d.layer_next");
    assert_eq!(layer(&world), 2, "next tile layer");
    command_palette::run(&mut world, "mode2d.layer_next");
    assert_eq!(
        layer(&world),
        1,
        "wraps past the last tile layer, skipping the object layer"
    );
    command_palette::run(&mut world, "mode2d.layer_prev");
    assert_eq!(layer(&world), 2, "previous wraps back");

    // The built-in keys step the layer while the user has not bound the commands.
    let ctx = egui::Context::default();
    press(&ctx, &mut world, egui::Key::Comma);
    assert_eq!(layer(&world), 1, "`,` is the previous tile layer");
    press(&ctx, &mut world, egui::Key::Period);
    assert_eq!(layer(&world), 2, "`.` is the next tile layer");

    // A user binding replaces the built-in key and joins the viewport's dispatch.
    let alt_l = KeyChord::parse("Alt+L").expect("chord");
    let mut keymap = CommandKeymap::default();
    keymap.bind("mode2d.layer_next", alt_l).expect("binds");
    assert!(
        dispatch_order(&keymap, ShortcutScope::Viewport).contains(&("mode2d.layer_next", alt_l)),
        "the user chord runs the command in the viewport"
    );
    world.insert_resource(keymap);
    press(&ctx, &mut world, egui::Key::Period);
    assert_eq!(
        layer(&world),
        2,
        "`.` no longer steps once the command is rebound"
    );
    press(&ctx, &mut world, egui::Key::Comma);
    assert_eq!(layer(&world), 1, "`,` is still built in");

    // The switches flip view state and leave the undo stack alone.
    let grid = world.resource::<Mode2d>().grid;
    command_palette::run(&mut world, "mode2d.toggle_grid");
    assert_eq!(world.resource::<Mode2d>().grid, !grid, "grid toggled");
    command_palette::run(&mut world, "mode2d.toggle_dim_layers");
    let got = mode2d_get(&mut world, &serde_json::json!({})).expect("mode2d_get");
    assert_eq!(got["dim_others"], false, "dimming toggled off");
    assert_eq!(undo_depth(&world), 0, "no undo entries");
}
