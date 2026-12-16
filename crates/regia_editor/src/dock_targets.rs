// SPDX-License-Identifier: MIT
// Portions ported from Godot Engine 4.7.2-stable
// (https://github.com/godotengine/godot,
// editor/docks/dock_tab_container.cpp and editor/docks/editor_dock_manager.cpp),
// Copyright (c) 2014-present Godot Engine contributors,
// Copyright (c) 2007-2014 Juan Linietsky, Ariel Manzur,
// licensed MIT:
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Dock drop targets and the keyboard move map (ADR-13290, spec 19 § "Dock drop targets").
//!
//! Every panel accepts a set of [`DockZone`]s ([`accepted_zones`]); every tab group of the dock
//! has one zone ([`area_zone`]): on the main surface the largest area is the center, a wider-than-
//! tall area is a row and a taller one is a column; a floating window is a window. While a tab is
//! dragged, only the areas whose zone the panel accepts (and the panel's own area) are outlined;
//! a drop on another area is undone ([`DropGuard`]) and egui_dock's own drop preview is muted
//! over it, so a refused target never lights. The tab's context menu and the `+` popup carry
//! Move to: a small map of the main surface's areas plus New window, where refused areas are
//! disabled and the panel's own area is selected. Keyboard users reach it with Tab and press it
//! with Enter or Space.
//!
//! Upstream keeps the accepted slots as a bit mask on each dock and paints the dock-position
//! map as a grid of fixed slots. Regia Engine docks into a split tree of any shape, so the zones
//! are derived from each area's place in the tree and the map draws the tree's real geometry.
//!
//! Agent surface: `editor.panel_move` and `editor.dock_targets` (`book/agents/editor-layouts.md`).
//! Layout edits stay off the undo stack.

use egui_dock::{DockState, NodePath};
use regia_ecs::prelude::*;

use crate::shell::Panel;
use crate::workspaces::{ViewRequest, WorkspaceError};

/// A kind of place a panel can dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DockZone {
    /// A side area taller than it is wide (the outliner's and the inspector's columns).
    Column,
    /// An area wider than it is tall (the bottom group).
    Row,
    /// The largest area of the main surface (the viewport's).
    Center,
    /// A floating window.
    Window,
}

impl DockZone {
    /// Every zone, in [`DockZone::id`] order.
    pub const ALL: [Self; 4] = [Self::Column, Self::Row, Self::Center, Self::Window];

    /// The agent id: `column`, `row`, `center` or `window`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Column => "column",
            Self::Row => "row",
            Self::Center => "center",
            Self::Window => "window",
        }
    }

    /// The zone of an agent id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|zone| zone.id() == id)
    }

    /// The zone's name in the editor's language.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Column => tr!("ed-dock-targets-zone-column", "Column"),
            Self::Row => tr!("ed-dock-targets-zone-row", "Row"),
            Self::Center => tr!("ed-dock-targets-zone-center", "Center"),
            Self::Window => tr!("ed-dock-targets-zone-window", "Window"),
        }
    }

    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// A set of [`DockZone`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DockZones(u8);

impl DockZones {
    /// Every zone.
    pub const ALL: Self = Self::of(&DockZone::ALL);

    /// The set of `zones`.
    #[must_use]
    pub const fn of(zones: &[DockZone]) -> Self {
        let mut bits = 0;
        let mut i = 0;
        while i < zones.len() {
            bits |= zones[i].bit();
            i += 1;
        }
        Self(bits)
    }

    /// Whether `zone` is in the set.
    #[must_use]
    pub const fn contains(self, zone: DockZone) -> bool {
        self.0 & zone.bit() != 0
    }

    /// The zones in the set, in [`DockZone::ALL`] order.
    pub fn iter(self) -> impl Iterator<Item = DockZone> {
        DockZone::ALL.into_iter().filter(move |zone| self.contains(*zone))
    }

    /// The zones' agent ids.
    #[must_use]
    pub fn ids(self) -> Vec<&'static str> {
        self.iter().map(DockZone::id).collect()
    }
}

/// The zones `panel` may dock in. Instances (`outliner#1`) share their panel's set.
#[must_use]
pub fn accepted_zones(panel: Panel) -> DockZones {
    use DockZone::{Center, Column, Row, Window};
    match panel.base() {
        // The scene view needs room: the center or its own window.
        Panel::Viewport => DockZones::of(&[Center, Window]),
        // Tall lists.
        Panel::Outliner | Panel::Inspector | Panel::Layers => DockZones::of(&[Column, Window]),
        // Wide or tall lists.
        Panel::OutputLog | Panel::Content => DockZones::of(&[Row, Column, Window]),
        // Timelines read left to right.
        Panel::Shots | Panel::SeqCurves | Panel::Montage | Panel::AnimClip | Panel::UiAnim => {
            DockZones::of(&[Row, Center, Window])
        }
        _ => DockZones::ALL,
    }
}

/// Every tab group's zone, in `dock.iter_leaves()` order.
#[must_use]
pub fn area_zones(dock: &DockState<Panel>) -> Vec<(NodePath, DockZone)> {
    let leaves: Vec<(NodePath, Option<[f64; 4]>)> = dock
        .iter_leaves()
        .map(|(path, _)| {
            let rect = path
                .surface
                .is_main()
                .then(|| crate::workspaces::area_rect(dock, path))
                .flatten();
            (path, rect)
        })
        .collect();
    let area =
        |rect: &Option<[f64; 4]>| rect.map_or(0.0, |r| (r[2] - r[0]).max(0.0) * (r[3] - r[1]).max(0.0));
    // The first largest main-surface area is the center (ties keep tree order).
    let mut center: Option<(NodePath, f64)> = None;
    for (path, rect) in &leaves {
        if !path.surface.is_main() {
            continue;
        }
        let a = area(rect);
        if center.is_none_or(|(_, best)| a > best) {
            center = Some((*path, a));
        }
    }
    leaves
        .iter()
        .map(|(path, rect)| {
            let zone = if !path.surface.is_main() {
                DockZone::Window
            } else if center.is_some_and(|(c, _)| c == *path) {
                DockZone::Center
            } else {
                match rect {
                    Some(r) if r[2] - r[0] >= r[3] - r[1] => DockZone::Row,
                    Some(_) => DockZone::Column,
                    None => DockZone::Center,
                }
            };
            (*path, zone)
        })
        .collect()
}

/// The zone of the tab group at `path`.
#[must_use]
pub fn area_zone(dock: &DockState<Panel>, path: NodePath) -> Option<DockZone> {
    area_zones(dock)
        .into_iter()
        .find(|(p, _)| *p == path)
        .map(|(_, zone)| zone)
}

/// Where [`move_panel`] puts a tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveTarget {
    /// The tab group holding this panel.
    Area(Panel),
    /// A new floating window.
    Window,
}

fn rejected(panel: Panel, zone: DockZone) -> WorkspaceError {
    WorkspaceError::new(
        "drop_target_rejected",
        format!(
            "the {} panel does not dock in a {} area (it accepts {})",
            panel.id(),
            zone.id(),
            accepted_zones(panel).ids().join(", ")
        ),
    )
}

fn same_place() -> WorkspaceError {
    WorkspaceError::new(
        "bad_pane_request",
        "the panel is already there; choose another area or a new window",
    )
}

/// Checks that `panel` may move to `to` in `dock`. Returns the destination's zone.
///
/// # Errors
///
/// `panel_not_open` (either tab missing), `bad_pane_request` (already there, or the last tab of
/// the main surface to a window) or `drop_target_rejected`.
pub fn check_move(dock: &DockState<Panel>, panel: Panel, to: MoveTarget) -> Result<DockZone, WorkspaceError> {
    let source = dock
        .find_tab(&panel)
        .ok_or_else(|| crate::workspaces::panel_not_open(panel))?
        .node_path();
    let zone = match to {
        MoveTarget::Area(anchor) => {
            let target = dock
                .find_tab(&anchor)
                .ok_or_else(|| crate::workspaces::panel_not_open(anchor))?
                .node_path();
            if target == source {
                return Err(same_place());
            }
            area_zone(dock, target).ok_or_else(same_place)?
        }
        MoveTarget::Window => {
            let alone = dock.leaf(source).is_ok_and(|leaf| leaf.tabs.len() == 1);
            if !source.surface.is_main() && alone {
                return Err(same_place());
            }
            if source.surface.is_main() && dock.main_surface().num_tabs() == 1 {
                return Err(WorkspaceError::new(
                    "bad_pane_request",
                    "the main dock area keeps at least one tab",
                ));
            }
            DockZone::Window
        }
    };
    if !accepted_zones(panel).contains(zone) {
        return Err(rejected(panel, zone));
    }
    Ok(zone)
}

/// Moves the tab `panel` to `to` and brings it forward there. One layout edit (off the undo
/// stack); a refused move leaves `dock` unchanged.
///
/// # Errors
///
/// [`check_move`]'s errors.
pub fn move_panel(
    dock: &mut DockState<Panel>,
    panel: Panel,
    to: MoveTarget,
) -> Result<DockZone, WorkspaceError> {
    let _span = tracing::debug_span!("editor.panel_move").entered();
    let zone = check_move(dock, panel, to)?;
    let mut next = dock.clone();
    let source = next
        .find_tab(&panel)
        .ok_or_else(|| crate::workspaces::panel_not_open(panel))?;
    next.remove_tab(source);
    match to {
        MoveTarget::Area(anchor) => {
            // Removing the tab can collapse its group and renumber the tree: find the anchor again.
            let target = next
                .find_tab(&anchor)
                .ok_or_else(|| crate::workspaces::panel_not_open(anchor))?
                .node_path();
            let leaf = next.leaf_mut(target).map_err(|_| same_place())?;
            leaf.tabs.push(panel);
            leaf.active = egui_dock::TabIndex(leaf.tabs.len() - 1);
            next.set_focused_node_and_surface(target);
        }
        MoveTarget::Window => {
            next.add_window(vec![panel]);
        }
    }
    *dock = next;
    Ok(zone)
}

// ---------------------------------------------------------------------------------------------
// Drag feedback

/// The tab being dragged in the dock, noted by its tab button each frame, and what the drag
/// shows (`editor.dock_targets` reports it as `drag`).
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct DockDrag {
    /// The dragged tab and the egui frame (`cumulative_frame_nr`) it was last seen dragged in.
    pub tab: Option<(Panel, u64)>,
    /// The pointer's last position on a frame without a release (egui_dock's own drop position).
    pub pointer: Option<egui::Pos2>,
    /// The tab groups outlined in the last frame of a live drag, as `(surface, node)`.
    pub lit: Vec<(usize, usize)>,
    /// Whether the pointer was over a refusing group then (egui_dock's preview muted).
    pub over_refusing: bool,
}

impl DockDrag {
    /// The live drag's panel as of egui frame `frame` (`None` once its button stopped dragging).
    #[must_use]
    pub fn live(&self, frame: u64) -> Option<Panel> {
        self.tab
            .filter(|(_, seen)| seen + 1 >= frame)
            .map(|(panel, _)| panel)
    }
}

/// A tab button's hook: notes the tab while egui_dock drags it.
pub fn note_tab_drag(world: &mut World, tab: Panel, response: &egui::Response) {
    let ctx = &response.ctx;
    // egui_dock gives the dragged tab's button the id `<tab id>.with("dragged")`.
    let dragged = ctx
        .dragged_id()
        .is_some_and(|id| response.id == id || response.id == id.with("dragged"));
    if dragged && ctx.input(|i| i.pointer.is_decidedly_dragging()) {
        world.get_resource_or_insert_with(DockDrag::default).tab = Some((tab, ctx.cumulative_frame_nr()));
    }
}

/// One tab group as a drop target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DropTarget {
    /// The group.
    pub path: NodePath,
    /// Its rectangle as last drawn.
    pub rect: egui::Rect,
    /// Its zone.
    pub zone: DockZone,
    /// Whether the dragged panel may drop there (its zone is accepted, or it is the panel's own
    /// group).
    pub accepts: bool,
}

/// What a drag of one panel shows and allows this frame.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DropPlan {
    /// Every drawn tab group.
    pub targets: Vec<DropTarget>,
    /// The index in `targets` of the group under the pointer (a floating window over the main
    /// surface wins).
    pub hovered: Option<usize>,
}

impl DropPlan {
    /// Whether the pointer is over a group that refuses the panel (a drop there is undone).
    #[must_use]
    pub fn rejects(&self) -> bool {
        self.hovered.is_some_and(|i| !self.targets[i].accepts)
    }

    /// The rectangles to outline: the accepting groups only.
    pub fn lit(&self) -> impl Iterator<Item = egui::Rect> + '_ {
        self.targets.iter().filter(|t| t.accepts).map(|t| t.rect)
    }
}

/// The drop plan for dragging `panel` with the pointer at `pointer`, from the groups' rectangles
/// as last drawn.
#[must_use]
pub fn drop_plan(dock: &DockState<Panel>, panel: Panel, pointer: Option<egui::Pos2>) -> DropPlan {
    let accepted = accepted_zones(panel);
    let own = dock.find_tab(&panel).map(|p| p.node_path());
    let zones = area_zones(dock);
    let mut plan = DropPlan::default();
    for (path, leaf) in dock.iter_leaves() {
        if !leaf.rect.is_finite() || leaf.rect.is_negative() || leaf.rect.area() <= 0.0 {
            continue;
        }
        let zone = zones
            .iter()
            .find(|(p, _)| *p == path)
            .map_or(DockZone::Window, |(_, z)| *z);
        plan.targets.push(DropTarget {
            path,
            rect: leaf.rect,
            zone,
            accepts: Some(path) == own || accepted.contains(zone),
        });
    }
    if let Some(pos) = pointer {
        for (i, target) in plan.targets.iter().enumerate() {
            if target.rect.contains(pos) {
                if !target.path.surface.is_main() {
                    plan.hovered = Some(i);
                    break;
                }
                plan.hovered = plan.hovered.or(Some(i));
            }
        }
    }
    plan
}

/// Mutes egui_dock's drop preview (the hovered group and the split buttons stay unlit).
pub fn mute_overlay(style: &mut egui_dock::Style) {
    let overlay = &mut style.overlay;
    overlay.selection_color = egui::Color32::TRANSPARENT;
    overlay.button_color = egui::Color32::TRANSPARENT;
    overlay.button_border_stroke = egui::Stroke::NONE;
    overlay.hovered_leaf_highlight.color = egui::Color32::TRANSPARENT;
    overlay.hovered_leaf_highlight.stroke = egui::Stroke::NONE;
}

/// One frame's drop filtering around `DockArea::show_inside`: [`DropGuard::begin`] before (it
/// mutes the preview over a refusing group and outlines the accepting ones), [`DropGuard::end`]
/// after (it undoes a drop egui_dock made on a refusing group).
#[derive(Debug)]
pub struct DropGuard {
    saved: Option<DockState<Panel>>,
}

impl DropGuard {
    /// Starts the frame. `None` when no tab is dragged (nothing to do).
    pub fn begin(
        ctx: &egui::Context,
        world: &mut World,
        dock: &DockState<Panel>,
        style: &mut egui_dock::Style,
    ) -> Option<Self> {
        let frame = ctx.cumulative_frame_nr();
        let (released, primary_released, latest) = ctx.input(|i| {
            (
                i.pointer.any_released(),
                i.pointer.primary_released(),
                i.pointer.latest_pos(),
            )
        });
        let mut drag = world.get_resource_or_insert_with(DockDrag::default);
        // The tab button notes the drag during the dock's draw, so the previous frame's note is
        // the live one here.
        let Some(panel) = drag.live(frame) else {
            if drag.pointer.is_some() || !drag.lit.is_empty() || drag.over_refusing {
                drag.pointer = None;
                drag.lit.clear();
                drag.over_refusing = false;
            }
            return None;
        };
        if !released {
            drag.pointer = latest;
        }
        let pointer = drag.pointer;
        let _span = tracing::debug_span!("editor.dock_drop_targets").entered();
        let plan = drop_plan(dock, panel, pointer);
        let rejects = plan.rejects();
        drag.lit = plan
            .targets
            .iter()
            .filter(|t| t.accepts)
            .map(|t| (t.path.surface.0, t.path.node.0))
            .collect();
        drag.over_refusing = rejects;
        if rejects {
            mute_overlay(style);
        }
        paint_targets(ctx, &plan);
        // egui_dock moves the tab at the start of its draw on the release frame.
        Some(Self {
            saved: (rejects && primary_released).then(|| dock.clone()),
        })
    }

    /// Ends the frame: puts back the dock a refused drop changed.
    pub fn end(self, dock: &mut DockState<Panel>) {
        if let Some(saved) = self.saved {
            *dock = saved;
        }
    }
}

fn paint_targets(ctx: &egui::Context, plan: &DropPlan) {
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new("dock_drop_targets"),
    ));
    let style = ctx.global_style();
    let (color, fill) = (
        style.visuals.selection.stroke.color,
        style.visuals.selection.bg_fill,
    );
    let width = crate::theme::FOCUS_RING_WIDTH;
    for (i, target) in plan.targets.iter().enumerate() {
        if !target.accepts {
            continue;
        }
        let rect = target.rect.shrink(width);
        if plan.hovered == Some(i) {
            painter.rect_filled(rect, crate::theme::CONTROL_RADIUS, fill.gamma_multiply(0.25));
        }
        painter.rect_stroke(
            rect,
            crate::theme::CONTROL_RADIUS,
            egui::Stroke::new(width, color),
            egui::StrokeKind::Inside,
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The Move to map

/// Move to ▸: the dock map of `tab` (the tab's context menu and the `+` popup).
pub fn move_menu(ui: &mut egui::Ui, world: &mut World, tab: Panel) {
    crate::agent_parity::menu(ui, "Move to", |ui| dock_map(ui, world, tab));
}

/// The dock-position map: one button per main-surface area at its place, then New window.
/// Refused areas are disabled, the tab's own area is selected; each pick queues
/// [`ViewRequest::Move`], the request `editor.panel_move` queues.
pub fn dock_map(ui: &mut egui::Ui, world: &mut World, tab: Panel) {
    let Some(dock) = crate::workspaces::area_snapshot(world).cloned() else {
        ui.weak(tr!(
            "ed-dock-targets-no-layout",
            "The layout has not been drawn yet"
        ));
        return;
    };
    let accepted = accepted_zones(tab);
    let own = dock.find_tab(&tab).map(|p| p.node_path());
    let unit = ui.spacing().interact_size.y;
    let (map, _) = ui.allocate_exact_size(egui::vec2(unit * 9.0, unit * 5.0), egui::Sense::hover());
    ui.painter()
        .rect_filled(map, crate::theme::CONTAINER_RADIUS, ui.visuals().extreme_bg_color);
    let mut picked = None;
    for (path, zone) in area_zones(&dock) {
        if !path.surface.is_main() {
            continue;
        }
        let (Some(r), Ok(leaf)) = (crate::workspaces::area_rect(&dock, path), dock.leaf(path)) else {
            continue;
        };
        let Some(anchor) = leaf.tabs.get(leaf.active.0).or(leaf.tabs.first()).copied() else {
            continue;
        };
        let rect = egui::Rect::from_min_max(
            map.lerp_inside(egui::vec2(r[0] as f32, r[1] as f32)),
            map.lerp_inside(egui::vec2(r[2] as f32, r[3] as f32)),
        )
        .shrink(1.0);
        let mine = Some(path) == own;
        let allowed = accepted.contains(zone);
        let text = anchor.display_title();
        let response = crate::agent_parity::action_button_at(
            ui,
            rect,
            allowed && !mine,
            &crate::agent_parity::WORKSPACE_MOVE,
            &text,
            mine,
        );
        let tip = if mine {
            tr!("ed-dock-targets-this-panel-is-here", "This panel is here")
        } else if allowed {
            tr!(
                "ed-dock-targets-move-to-area",
                "Move to the { $zone } area of { $panel }",
                zone = zone.label(),
                panel = text.clone()
            )
        } else {
            tr!(
                "ed-dock-targets-zone-refused",
                "This panel does not dock in a { $zone } area",
                zone = zone.label()
            )
        };
        if response.on_hover_text(tip).clicked() {
            picked = Some(MoveTarget::Area(anchor));
        }
    }
    let window_ok = check_move(&dock, tab, MoveTarget::Window).is_ok();
    if crate::agent_parity::action_enabled(
        ui,
        window_ok,
        &crate::agent_parity::WORKSPACE_MOVE,
        Some(tr!("ed-dock-targets-new-window", "New window")),
    )
    .clicked()
    {
        picked = Some(MoveTarget::Window);
    }
    ui.weak(tr!(
        "ed-dock-targets-dimmed-areas-refuse",
        "Dimmed areas do not take this panel"
    ));
    if let Some(to) = picked {
        crate::workspaces::queue_ui(ui, world, ViewRequest::Move { panel: tab, to });
        ui.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects(dock: &mut DockState<Panel>) {
        // Paint-free stand-ins for the drawn rectangles: the normalized geometry on a 1000x600 dock.
        let paths: Vec<NodePath> = dock.iter_leaves().map(|(p, _)| p).collect();
        for path in paths {
            let r = crate::workspaces::area_rect(dock, path).unwrap_or([0.0, 0.0, 0.0, 0.0]);
            let rect = egui::Rect::from_min_max(
                egui::pos2(r[0] as f32 * 1000.0, r[1] as f32 * 600.0),
                egui::pos2(r[2] as f32 * 1000.0, r[3] as f32 * 600.0),
            );
            if let Ok(leaf) = dock.leaf_mut(path) {
                leaf.rect = rect;
            }
        }
    }

    fn zone_of(dock: &DockState<Panel>, panel: Panel) -> DockZone {
        let path = dock.find_tab(&panel).map(|p| p.node_path());
        area_zones(dock)
            .into_iter()
            .find(|(p, _)| Some(*p) == path)
            .map(|(_, z)| z)
            .unwrap_or(DockZone::Window)
    }

    #[test]
    fn default_dock_zones() {
        let dock = crate::editor_layout::default_dock();
        assert_eq!(zone_of(&dock, Panel::Viewport), DockZone::Center);
        assert_eq!(zone_of(&dock, Panel::Outliner), DockZone::Column);
        assert_eq!(zone_of(&dock, Panel::Inspector), DockZone::Column);
        assert_eq!(zone_of(&dock, Panel::Content), DockZone::Row);
        assert_eq!(DockState::new(vec![Panel::Inspector]).iter_leaves().count(), 1);
        assert_eq!(
            zone_of(&DockState::new(vec![Panel::Inspector]), Panel::Inspector),
            DockZone::Center
        );
        for zone in DockZone::ALL {
            assert_eq!(DockZone::from_id(zone.id()), Some(zone));
        }
        assert_eq!(DockZones::ALL.ids(), vec!["column", "row", "center", "window"]);
    }

    #[test]
    fn drop_targets_light_only_accepting_areas() {
        let mut dock = crate::editor_layout::default_dock();
        rects(&mut dock);
        let center = |dock: &DockState<Panel>, panel: Panel| {
            let path = dock.find_tab(&panel).map(|p| p.node_path());
            dock.iter_leaves()
                .find(|(p, _)| Some(*p) == path)
                .map(|(_, leaf)| leaf.rect.center())
        };
        // The outliner may go to the inspector's column; the viewport's center and the bottom row
        // stay unlit.
        let over_viewport = center(&dock, Panel::Viewport);
        let plan = drop_plan(&dock, Panel::Outliner, over_viewport);
        let lit: Vec<DockZone> = plan
            .targets
            .iter()
            .filter(|t| t.accepts)
            .map(|t| t.zone)
            .collect();
        assert_eq!(lit, vec![DockZone::Column, DockZone::Column], "{plan:?}");
        assert_eq!(plan.lit().count(), 2);
        assert!(plan.rejects(), "a drop on the viewport's area is refused");
        let over_inspector = center(&dock, Panel::Inspector);
        assert!(!drop_plan(&dock, Panel::Outliner, over_inspector).rejects());
        // The viewport accepts only the center: its own area lights, nothing else.
        let plan = drop_plan(&dock, Panel::Viewport, over_inspector);
        assert_eq!(plan.lit().count(), 1);
        assert!(plan.rejects());
        // A panel with no restriction lights every area.
        let plan = drop_plan(&dock, Panel::Material, over_inspector);
        assert_eq!(plan.lit().count(), plan.targets.len());
        assert!(!plan.rejects());
        // A refused drop is undone after the dock drew.
        let before = dock.clone();
        let guard = DropGuard {
            saved: Some(before.clone()),
        };
        dock.remove_tab(dock.find_tab(&Panel::Outliner).expect("outliner tab"));
        guard.end(&mut dock);
        assert!(dock.find_tab(&Panel::Outliner).is_some());
        let mut style = egui_dock::Style::from_egui(&egui::Style::default());
        mute_overlay(&mut style);
        assert_eq!(style.overlay.selection_color, egui::Color32::TRANSPARENT);
        assert_eq!(
            style.overlay.hovered_leaf_highlight.color,
            egui::Color32::TRANSPARENT
        );
    }

    #[test]
    fn move_panel_checks_zones() {
        let mut dock = crate::editor_layout::default_dock();
        let err =
            move_panel(&mut dock, Panel::Outliner, MoveTarget::Area(Panel::Viewport)).expect_err("refused");
        assert_eq!(err.code, "drop_target_rejected");
        assert_eq!(
            move_panel(&mut dock, Panel::Outliner, MoveTarget::Area(Panel::Outliner))
                .expect_err("same")
                .code,
            "bad_pane_request"
        );
        let before = dock.clone();
        assert_eq!(
            move_panel(&mut dock, Panel::Outliner, MoveTarget::Area(Panel::Inspector)),
            Ok(DockZone::Column)
        );
        assert_ne!(
            crate::editor_layout::dock_fingerprint(&dock),
            crate::editor_layout::dock_fingerprint(&before)
        );
        let path = dock.find_tab(&Panel::Outliner).expect("moved");
        assert_eq!(
            dock.find_tab(&Panel::Inspector).map(|p| p.node_path()),
            Some(path.node_path())
        );
        let leaf = dock.leaf(path.node_path()).expect("leaf");
        assert_eq!(leaf.tabs.get(leaf.active.0), Some(&Panel::Outliner));
        assert_eq!(
            move_panel(&mut dock, Panel::Outliner, MoveTarget::Window),
            Ok(DockZone::Window)
        );
        assert!(!dock.find_tab(&Panel::Outliner).expect("window").surface.is_main());
        assert_eq!(
            move_panel(&mut dock, Panel::Outliner, MoveTarget::Window)
                .expect_err("alone")
                .code,
            "bad_pane_request"
        );
        let mut alone = DockState::new(vec![Panel::Material]);
        assert_eq!(
            move_panel(&mut alone, Panel::Material, MoveTarget::Window)
                .expect_err("last")
                .code,
            "bad_pane_request"
        );
    }
}
