// SPDX-License-Identifier: MPL-2.0
//! Real mouse use of the procedural graph panel's widgets (KI-ED-081, ADR-10208): the pointer
//! events a mouse sends (move, press, release over a widget found by its accessible name) drive
//! the palette's fuzzy search, the side tab switch and a node header on the canvas, and the
//! panel's own edit applies. Headless egui with AccessKit on, fixed frames, no wall clock.

use std::collections::{BTreeMap, BTreeSet};

use egui::accesskit::TreeUpdate;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::procgen::doc::{self, ProcGraphDoc};
use regia_editor::procgen::panel;
use regia_procgen::ProcGraph;
use regia_procgen::world::{ProcGenPlugin, ProcGenSettings, ProcGraphSource};

const SIZE: egui::Vec2 = egui::vec2(1500.0, 900.0);

fn graph() -> ProcGraph {
    let text = r#"ProcGraph(
    format_version: 1,
    params: [
        (name: "spacing", ty: Float, default: 4.0, min: Some(0.5), max: Some(16.0), doc: "Cell size"),
        (name: "count", ty: Int, default: 3, min: None, max: None, doc: ""),
    ],
    nodes: {
        1: (ty: "in.self", settings: {}, at: (0.0, 0.0)),
        2: (ty: "sample.region", settings: {spacing_m: Bind("spacing")}, at: (200.0, 0.0)),
        3: (ty: "density.curve", settings: {}, at: (400.0, 0.0)),
        4: (ty: "out.points", settings: {}, at: (600.0, 0.0)),
    },
    edges: [
        (from: (1, "out"), to: (2, "region")),
        (from: (2, "out"), to: (3, "in")),
        (from: (3, "out"), to: (4, "in")),
    ],
)"#;
    ProcGraph::from_ron(text).expect("parses")
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(ProcGenSettings {
        inline: true,
        source: ProcGraphSource::Memory(BTreeMap::from([("g.pgraph.ron".to_string(), graph().to_ron())])),
        ..ProcGenSettings::default()
    });
    app.add_plugins(ProcGenPlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<regia_editor::selection::Selection>();
    regia_editor::procgen::install(app.world_mut());
    app.finish_plugins();
    app.update();
    doc::open(app.world_mut(), "g.pgraph.ron").expect("open");
    app
}

/// One headless frame of the panel with `events`.
fn run(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) -> TreeUpdate {
    ctx.enable_accesskit();
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SIZE)),
            events,
            ..egui::RawInput::default()
        },
        |ui| panel::procgen_graph_panel(ui, app.world_mut()),
    );
    out.textures_delta.clear();
    out.platform_output.accesskit_update.expect("accesskit is on")
}

/// The center of the first widget whose accessible name satisfies `matches`.
fn center_of(update: &TreeUpdate, matches: impl Fn(&str) -> bool) -> Option<egui::Pos2> {
    update.nodes.iter().find_map(|(_, node)| {
        let label = node.label()?;
        if !matches(label) {
            return None;
        }
        let b = node.bounds()?;
        Some(egui::pos2(
            ((b.x0 + b.x1) / 2.0) as f32,
            ((b.y0 + b.y1) / 2.0) as f32,
        ))
    })
}

fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

/// A mouse click on the widget named by `matches`: move onto it, press, release.
fn click(ctx: &egui::Context, app: &mut App, matches: impl Fn(&str) -> bool + Copy, what: &str) {
    let update = run(ctx, app, vec![]);
    let pos = center_of(&update, matches).unwrap_or_else(|| panic!("no widget for {what}"));
    run(ctx, app, vec![egui::Event::PointerMoved(pos)]);
    run(ctx, app, vec![button(pos, true)]);
    run(ctx, app, vec![button(pos, false)]);
    run(ctx, app, vec![]);
}

fn nodes_of(app: &App, ty: &str) -> usize {
    app.world()
        .resource::<ProcGraphDoc>()
        .graph
        .nodes
        .values()
        .filter(|n| n.ty == ty)
        .count()
}

/// Click the palette's filter, type a subsequence of a node id (not a substring) and click the
/// best hit: the node is added (one panel edit, as for any click on a palette entry).
#[test]
fn a_mouse_click_on_a_fuzzy_palette_hit_adds_the_node() {
    let mut app = app();
    let ctx = egui::Context::default();
    run(&ctx, &mut app, vec![]);
    click(&ctx, &mut app, |l| l == "Palette filter", "the palette filter");
    run(&ctx, &mut app, vec![egui::Event::Text("pjtr".into())]);
    let before = nodes_of(&app, "points.jitter");
    click(
        &ctx,
        &mut app,
        |l| l.starts_with("points.jitter"),
        "the points.jitter hit of the query pjtr",
    );
    assert_eq!(
        nodes_of(&app, "points.jitter"),
        before + 1,
        "the clicked hit was added"
    );
}

/// The side panel's **Parameters** tab opens with a click and lists one row per parameter.
#[test]
fn a_mouse_click_on_the_parameters_tab_shows_the_parameter_rows() {
    let mut app = app();
    let ctx = egui::Context::default();
    run(&ctx, &mut app, vec![]);
    assert_eq!(panel::param_rows_drawn(app.world()), 0, "the Node tab is showing");
    click(&ctx, &mut app, |l| l == "Parameters", "the Parameters tab");
    assert_eq!(panel::param_rows_drawn(app.world()), 2, "one row per parameter");
}

/// A click on a node's header on the canvas selects it. The canvas is a transformed layer, so the
/// click goes to the header's screen rectangle the panel reports (`panel::node_header_rect`).
#[test]
fn a_mouse_click_on_a_node_header_selects_it() {
    let mut app = app();
    let ctx = egui::Context::default();
    run(&ctx, &mut app, vec![]);
    run(&ctx, &mut app, vec![]);
    assert!(app.world().resource::<ProcGraphDoc>().selection.is_empty());
    let rect = panel::node_header_rect(app.world(), 2).expect("node 2's header was drawn");
    let pos = rect.center();
    run(&ctx, &mut app, vec![egui::Event::PointerMoved(pos)]);
    run(&ctx, &mut app, vec![button(pos, true)]);
    run(&ctx, &mut app, vec![button(pos, false)]);
    run(&ctx, &mut app, vec![]);
    assert_eq!(
        app.world().resource::<ProcGraphDoc>().selection,
        BTreeSet::from([2]),
        "node 2 is selected (header at {rect:?})"
    );
}
