// SPDX-License-Identifier: MPL-2.0
//! The procedural panel draws notes as frames and folded reroute chains as wire points, not as
//! canvas nodes (ADR-13583), and drawing them leaves the document and the undo stack untouched.
//! Headless: egui runs on the CPU, no GPU.

use std::collections::BTreeMap;

use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::procgen::doc::{self, ProcGraphDoc};
use regia_editor::procgen::{self, panel};
use regia_procgen::world::{ProcGenPlugin, ProcGenSettings, ProcGraphSource};
use regia_procgen::{Edge, NodeEntry, ProcGraph};

fn node(ty: &str, at: (f64, f64)) -> NodeEntry {
    let mut n = NodeEntry::new(ty);
    n.at = at;
    n
}

/// `in.self → sample.region → points.jitter → r10 → r11 → out.points`, an unconnected reroute
/// `r13` and a note `20`, all on screen.
fn graph() -> ProcGraph {
    let mut g = ProcGraph::default();
    g.nodes.insert(1, node("in.self", (0.0, 0.0)));
    g.nodes.insert(2, node("sample.region", (200.0, 0.0)));
    g.nodes.insert(3, node("points.jitter", (400.0, 0.0)));
    g.nodes.insert(10, node("reroute", (550.0, 120.0)));
    g.nodes.insert(11, node("reroute", (650.0, 120.0)));
    g.nodes.insert(4, node("out.points", (800.0, 0.0)));
    g.nodes.insert(13, node("reroute", (300.0, 300.0)));
    doc::add_note(&mut g, "scatter rocks", (0.0, 250.0));
    g.edges = vec![
        Edge::new(1, "out", 2, "region"),
        Edge::new(2, "out", 3, "in"),
        Edge::new(3, "out", 10, "in"),
        Edge::new(10, "out", 11, "in"),
        Edge::new(11, "out", 4, "in"),
    ];
    g
}

fn frame(ctx: &egui::Context, world: &mut World, n: usize) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1600.0, 900.0),
        )),
        time: Some(n as f64 / 60.0),
        predicted_dt: 1.0 / 60.0,
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| panel::procgen_graph_panel(ui, world));
    });
    out.textures_delta.clear();
}

#[test]
fn log_05_procgen_notes_and_folded_reroutes_draw_as_layout_not_nodes() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    let source = graph();
    app.insert_resource(ProcGenSettings {
        inline: true,
        source: ProcGraphSource::Memory(BTreeMap::from([("aids.pgraph.ron".to_string(), source.to_ron())])),
        ..ProcGenSettings::default()
    });
    app.add_plugins(ProcGenPlugin);
    app.init_resource::<UndoStack>();
    procgen::install(app.world_mut());
    app.finish_plugins();
    app.update();
    doc::open(app.world_mut(), "aids.pgraph.ron").expect("open");
    panel::set_culling(app.world_mut(), false);
    let before = app.world().resource::<ProcGraphDoc>().graph.to_ron();

    let ctx = egui::Context::default();
    for n in 0..12 {
        frame(&ctx, app.world_mut(), n);
        app.update();
    }

    // Nodes 1-4 and the unconnected reroute 13 are canvas nodes; the note and reroutes 10 and 11
    // draw as a frame and a guided wire.
    assert_eq!(panel::nodes_drawn(app.world()), 5);
    assert_eq!(panel::nodes_culled(app.world()), 0);
    assert_eq!(
        app.world().resource::<ProcGraphDoc>().graph.to_ron(),
        before,
        "drawing the layout does not move or rewrite any node"
    );
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), 0);
}
