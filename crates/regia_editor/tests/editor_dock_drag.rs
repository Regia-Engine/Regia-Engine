// SPDX-License-Identifier: MPL-2.0
//! A tab dragged through a real `DockArea` lights only the areas that accept it, and a drop on a
//! refusing area leaves the layout unchanged (ADR-13290).

use regia_app::prelude::*;
use regia_editor::dock_targets::{DockDrag, DropGuard, note_tab_drag};
use regia_editor::editor_layout::dock_fingerprint;
use regia_editor::shell::Panel;

struct Viewer<'w> {
    world: &'w mut World,
}

impl egui_dock::TabViewer for Viewer<'_> {
    type Tab = Panel;
    fn id(&mut self, tab: &mut Panel) -> egui::Id {
        egui::Id::new(tab.id())
    }
    fn title(&mut self, tab: &mut Panel) -> egui::WidgetText {
        tab.title().into()
    }
    fn ui(&mut self, _ui: &mut egui::Ui, _tab: &mut Panel) {}
    fn on_tab_button(&mut self, tab: &mut Panel, response: &egui::Response) {
        note_tab_drag(self.world, *tab, response);
    }
}

fn frame(
    ctx: &egui::Context,
    events: Vec<egui::Event>,
    dock: &mut egui_dock::DockState<Panel>,
    world: &mut World,
) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1000.0, 700.0),
        )),
        events,
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let mut style = egui_dock::Style::from_egui(ui.style());
            let guard = DropGuard::begin(ui.ctx(), world, dock, &mut style);
            egui_dock::DockArea::new(dock)
                .style(style)
                .show_inside(ui, &mut Viewer { world: &mut *world });
            if let Some(guard) = guard {
                guard.end(dock);
            }
        });
    });
    out.textures_delta.clear();
}

fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

/// `(surface, node)` of the tab group holding `panel`.
fn area_of(dock: &egui_dock::DockState<Panel>, panel: Panel) -> (usize, usize) {
    let path = dock.find_tab(&panel).expect("open tab").node_path();
    (path.surface.0, path.node.0)
}

fn leaf_rects(dock: &egui_dock::DockState<Panel>, panel: Panel) -> (egui::Rect, egui::Rect) {
    let path = dock.find_tab(&panel).expect("open tab").node_path();
    let leaf = dock.leaf(path).expect("a leaf");
    (leaf.rect, leaf.viewport)
}

/// Presses on `panel`'s tab, drags to the body center of `onto`'s area, and returns the drag state
/// seen while hovering there (before the release).
fn drag_tab(
    ctx: &egui::Context,
    dock: &mut egui_dock::DockState<Panel>,
    world: &mut World,
    panel: Panel,
    onto: Panel,
) -> DockDrag {
    let (rect, body) = leaf_rects(dock, panel);
    // The first tab of the group sits at the left of the bar above the body.
    let from = egui::pos2(rect.left() + 24.0, (rect.top() + body.top()) * 0.5);
    let to = leaf_rects(dock, onto).1.center();
    frame(ctx, vec![egui::Event::PointerMoved(from)], dock, world);
    frame(ctx, vec![button(from, true)], dock, world);
    for step in 1..=12 {
        let pos = from.lerp(to, step as f32 / 12.0);
        frame(ctx, vec![egui::Event::PointerMoved(pos)], dock, world);
    }
    for _ in 0..3 {
        frame(ctx, vec![egui::Event::PointerMoved(to)], dock, world);
    }
    let seen = world.resource::<DockDrag>().clone();
    frame(ctx, vec![button(to, false)], dock, world);
    for _ in 0..2 {
        frame(ctx, Vec::new(), dock, world);
    }
    seen
}

#[test]
fn invalid_drop_targets_stay_unlit_during_a_drag() {
    let ctx = egui::Context::default();
    let mut world = World::new();
    // Outliner column | Viewport center | Inspector column. A split's fraction sizes its left child.
    let mut dock = egui_dock::DockState::new(vec![Panel::Viewport]);
    let [viewport, _] =
        dock.main_surface_mut()
            .split_left(egui_dock::NodeIndex::root(), 0.2, vec![Panel::Outliner]);
    dock.main_surface_mut()
        .split_right(viewport, 0.75, vec![Panel::Inspector]);
    frame(&ctx, Vec::new(), &mut dock, &mut world);
    let before = dock_fingerprint(&dock);
    let (outliner_area, viewport_area, inspector_area) = (
        area_of(&dock, Panel::Outliner),
        area_of(&dock, Panel::Viewport),
        area_of(&dock, Panel::Inspector),
    );

    // Over the viewport's center area: the Outliner docks only in columns or windows, so the
    // viewport's area stays unlit, the drop preview is muted, and the release changes nothing.
    let seen = drag_tab(&ctx, &mut dock, &mut world, Panel::Outliner, Panel::Viewport);
    assert_eq!(
        seen.tab.map(|(panel, _)| panel),
        Some(Panel::Outliner),
        "{seen:?}"
    );
    assert!(seen.over_refusing, "{seen:?}");
    assert!(seen.lit.contains(&inspector_area), "{seen:?}");
    assert!(!seen.lit.contains(&viewport_area), "{seen:?}");
    // Its own area stays a target: dropping it back is no move.
    assert!(seen.lit.contains(&outliner_area), "{seen:?}");
    assert_eq!(dock_fingerprint(&dock), before, "a refused drop moved the tab");
    assert_eq!(area_of(&dock, Panel::Outliner), outliner_area);
    let idle = world.resource::<DockDrag>();
    assert!(idle.lit.is_empty() && !idle.over_refusing, "{idle:?}");

    // Over the Inspector's column: lit and accepted, and the drop joins that group.
    let seen = drag_tab(&ctx, &mut dock, &mut world, Panel::Outliner, Panel::Inspector);
    assert!(!seen.over_refusing, "{seen:?}");
    assert!(seen.lit.contains(&inspector_area), "{seen:?}");
    assert!(!seen.lit.contains(&viewport_area), "{seen:?}");
    assert_ne!(dock_fingerprint(&dock), before, "an accepted drop moves the tab");
    assert_eq!(
        dock.find_tab(&Panel::Outliner).map(|p| p.node_path()),
        dock.find_tab(&Panel::Inspector).map(|p| p.node_path()),
    );
}
