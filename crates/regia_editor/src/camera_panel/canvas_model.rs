// SPDX-License-Identifier: MPL-2.0
//! Session-only projection and atomic ordered-tree moves for camera cards.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use egui_snarl::{InPinId, NodeId, OutPinId, Snarl};
use regia_framework::camera::asset::{CameraAsset, Node};
use serde_json::{Value, json};

use super::{camera_graph, edit};

pub(super) type Path = Vec<usize>;
pub(super) type TransitionKey = (Option<String>, usize);
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// Canvas x units per unit of the legacy layout's row offset. A row there is 54 units deep, so a
/// nested list starts 540 units right of its parent, clear of the parent card (about 470 wide at
/// natural size), and never draws over it.
const DEPTH_SPREAD: f32 = 10.0;
/// Canvas y units per unit of the legacy layout's x. Siblings there step 144 units, so cards in a
/// list stand about 98 apart: one card (75 to 87 tall at natural size) plus a gap, and a
/// four-card rig fits a short canvas at a readable zoom.
const SIBLING_SPREAD: f32 = 0.68;

#[derive(Clone, Debug)]
pub(super) struct Card {
    pub path: Path,
    pub index: usize,
    pub kind: String,
    pub summary: String,
    pub container: bool,
    pub disabled: bool,
    pub issues: Vec<regia_framework::camera::asset::CameraIssue>,
}

pub(super) struct Projection {
    pub snarl: Snarl<Card>,
    pub ids: BTreeMap<Path, NodeId>,
    pub links: Vec<Value>,
    pub overview: std::sync::Arc<camera_graph::RigGraph>,
}

pub(super) struct Session {
    pub token: String,
    pub revision: u64,
    pub last: CameraAsset,
    pub active_revision: u32,
    pub rig: String,
    pub rig_views: BTreeMap<String, ViewState>,
    pub positions: BTreeMap<Path, egui::Pos2>,
    pub collapsed: BTreeSet<Path>,
    pub projection: Option<Projection>,
    pub rebuilds: u64,
    pub edits: u64,
    pub generation: u64,
    pub widget_epoch: u64,
    pub canvas_view: Option<CanvasView>,
    pub extents: BTreeMap<Path, egui::Rect>,
    pub keys: crate::canvas_keys::GraphKeys,
    pub rects: BTreeMap<Path, egui::Rect>,
    pub rect: Option<egui::Rect>,
    pub window: Option<u64>,
    pub pixels_per_point: f32,
    pub ready: bool,
    pub drawn_frame: Option<u64>,
    pub visible_since_pump: bool,
    pub was_visible: bool,
    pub drag_positions: Option<BTreeMap<Path, egui::Pos2>>,
    pub preview: super::canvas_preview::Preview,
    pub parent_text: String,
    pub slot: usize,
    pub query: String,
    pub palette: bool,
    pub transition: Option<TransitionKey>,
}

impl Session {
    pub fn new(asset: CameraAsset, active_revision: u32) -> Self {
        Self {
            token: format!("camera-{}", NEXT_SESSION.fetch_add(1, Ordering::Relaxed)),
            revision: 1,
            rig: asset
                .rigs
                .first()
                .map_or_else(String::new, |rig| rig.name.clone()),
            last: asset,
            active_revision,
            rig_views: BTreeMap::new(),
            positions: BTreeMap::new(),
            collapsed: BTreeSet::new(),
            projection: None,
            rebuilds: 0,
            edits: 0,
            generation: 0,
            widget_epoch: 0,
            canvas_view: None,
            extents: BTreeMap::new(),
            keys: Default::default(),
            rects: BTreeMap::new(),
            rect: None,
            window: None,
            pixels_per_point: 1.0,
            ready: false,
            drawn_frame: None,
            visible_since_pump: false,
            was_visible: false,
            drag_positions: None,
            preview: Default::default(),
            parent_text: String::new(),
            slot: 0,
            query: String::new(),
            palette: false,
            transition: None,
        }
    }

    pub fn invalidate(&mut self) {
        self.projection = None;
        self.generation = self.generation.saturating_add(1);
        self.widget_epoch = self.widget_epoch.saturating_add(1);
        self.ready = false;
        self.rects.clear();
        self.rect = None;
    }

    pub fn sync(&mut self, asset: &CameraAsset, active_revision: u32) {
        if self.last == *asset && self.active_revision == active_revision {
            return;
        }
        if let Some(next) = self.revision.checked_add(1) {
            self.revision = next;
        } else {
            self.token = format!("camera-{}", NEXT_SESSION.fetch_add(1, Ordering::Relaxed));
            self.revision = 1;
        }
        self.last.clone_from(asset);
        self.active_revision = active_revision;
        if asset.rig(&self.rig).is_none() {
            self.rig = asset
                .rigs
                .first()
                .map_or_else(String::new, |rig| rig.name.clone());
        }
        self.preview.stale = true;
        self.preview.running = false;
        self.invalidate();
    }

    pub fn project(&mut self) {
        if self.projection.is_some() {
            return;
        }
        let _span = tracing::debug_span!("camera_canvas_project").entered();
        let graph = camera_graph::rig_graph(&self.last);
        let layout = camera_graph::layout_graph(&graph);
        let mut findings: BTreeMap<(String, String), Vec<regia_framework::camera::asset::CameraIssue>> =
            BTreeMap::new();
        for issue in self.last.validate(&|_| true) {
            if let (Some(rig), Some(path)) = (&issue.rig, &issue.node) {
                findings
                    .entry((rig.clone(), path.clone()))
                    .or_default()
                    .push(issue);
            }
        }
        let mut snarl = Snarl::new();
        let mut ids = BTreeMap::new();
        let mut links = Vec::new();
        if let Some((r, rig)) = graph
            .rigs
            .iter()
            .enumerate()
            .find(|(_, rig)| rig.name == self.rig)
        {
            let automatic: Vec<egui::Pos2> = layout
                .nodes
                .iter()
                .filter(|placed| placed.rig == r)
                .map(|placed| {
                    let rect = placed.rect;
                    egui::pos2(
                        (rect[1] - layout.rig_labels[r][1]) * DEPTH_SPREAD,
                        rect[0] * SIBLING_SPREAD,
                    )
                })
                .collect();
            for node in &rig.nodes {
                let position = self
                    .positions
                    .get(&node.path)
                    .copied()
                    .unwrap_or_else(|| automatic.get(node.index).copied().unwrap_or(egui::Pos2::ZERO));
                self.positions.insert(node.path.clone(), position);
                if (1..node.path.len()).any(|n| self.collapsed.contains(&node.path[..n])) {
                    continue;
                }
                let Some(typed) = self
                    .last
                    .rigs
                    .get(r)
                    .and_then(|rig| camera_graph::node_at(rig, &node.path))
                else {
                    continue;
                };
                let kind = edit::node_form(typed).map_or_else(|_| node.kind.to_owned(), |form| form.kind);
                let id = snarl.insert_node(
                    position,
                    Card {
                        path: node.path.clone(),
                        index: node.index,
                        kind,
                        summary: node.summary.clone(),
                        container: matches!(typed, Node::Group { .. } | Node::When { .. }),
                        disabled: node.switched_off,
                        issues: findings
                            .remove(&(
                                rig.name.clone(),
                                node.path
                                    .iter()
                                    .map(usize::to_string)
                                    .collect::<Vec<_>>()
                                    .join("/"),
                            ))
                            .unwrap_or_default(),
                    },
                );
                ids.insert(node.path.clone(), id);
            }
            for (path, &to) in &ids {
                let (index, parent) = path.split_last().unwrap_or((&0, &[]));
                let (source, output, relation) = if *index > 0 {
                    let mut previous = path.clone();
                    if let Some(last) = previous.last_mut() {
                        *last -= 1;
                    }
                    (ids.get(&previous).copied(), 0, "sequential")
                } else {
                    (ids.get(parent).copied(), 1, "children")
                };
                if let Some(from) = source {
                    snarl.connect(OutPinId { node: from, output }, InPinId { node: to, input: 0 });
                }
                links.push(json!({ "kind": relation, "parent": parent, "index": index, "to": path }));
            }
        }
        self.projection = Some(Projection {
            snarl,
            ids,
            links,
            overview: std::sync::Arc::new(graph),
        });
        self.rebuilds += 1;
    }
}

fn refusal(code: &'static str, message: impl Into<String>) -> edit::EditError {
    edit::EditError {
        code,
        message: message.into(),
    }
}

/// Moves one subtree using insertion slots in the pre-edit tree. A candidate is swapped only
/// after both paths and the complete resulting asset have been validated.
pub(super) fn move_subtree(
    asset: &mut CameraAsset,
    rig: &str,
    path: &[usize],
    parent: &[usize],
    slot: usize,
) -> Result<Path, edit::EditError> {
    let _span = tracing::debug_span!("camera_canvas_edit").entered();
    let mut candidate = asset.clone();
    let def = candidate
        .rigs
        .iter_mut()
        .find(|r| r.name == rig)
        .ok_or_else(|| refusal("camera_unknown_rig", rig))?;
    if path.is_empty() || camera_graph::node_at(def, path).is_none() {
        return Err(refusal(
            "camera_panel_unknown_node",
            tr!(
                "ed-camera-panel-canvas-error-the-source-node-does-not-exist",
                "The source node does not exist."
            ),
        ));
    }
    if parent.starts_with(path) {
        return Err(refusal(
            "camera_canvas_cycle",
            tr!(
                "ed-camera-panel-canvas-error-a-subtree-cannot-contain-itself",
                "A subtree cannot contain itself."
            ),
        ));
    }
    let len = edit::list_mut(def, parent)?.len();
    if slot > len {
        return Err(refusal(
            "camera_panel_bad_index",
            tr!(
                "ed-camera-panel-canvas-error-the-insertion-slot-is-past-the-list",
                "The insertion slot is past the list."
            ),
        ));
    }
    let (source_index, source_parent) = path.split_last().ok_or_else(|| {
        refusal(
            "camera_panel_unknown_node",
            tr!(
                "ed-camera-panel-canvas-error-a-node-path-is-required",
                "A node path is required."
            ),
        )
    })?;
    let mut destination = parent.to_vec();
    if destination.len() > source_parent.len()
        && destination.starts_with(source_parent)
        && destination[source_parent.len()] > *source_index
    {
        destination[source_parent.len()] -= 1;
    }
    let index = if source_parent == parent && *source_index < slot {
        slot - 1
    } else {
        slot
    };
    let node = edit::list_mut(def, source_parent)?.remove(*source_index);
    edit::list_mut(def, &destination)?.insert(index, node);
    let issues = candidate.validate(&|_| true);
    if issues
        .iter()
        .any(|issue| issue.severity == regia_framework::camera::asset::Severity::Error)
    {
        return Err(refusal("camera_asset_invalid", format!("{issues:?}")));
    }
    destination.push(index);
    *asset = candidate;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_subtree_slots_cover_forward_backward_end_and_no_op() {
        for (source, slot, expected) in [
            (1, 3, vec![0, 2, 1, 3]),
            (1, 4, vec![0, 2, 3, 1]),
            (3, 0, vec![3, 0, 1, 2]),
            (1, 1, vec![0, 1, 2, 3]),
            (1, 2, vec![0, 1, 2, 3]),
        ] {
            let mut asset = edit::new_asset("slots");
            asset.rigs[0].root = (0..4)
                .map(|n| Node::Fov {
                    degrees: regia_framework::camera::asset::Value::Literal(60.0 + n as f32),
                })
                .collect();
            let original = asset.rigs[0].root.clone();
            move_subtree(&mut asset, "follow", &[source], &[], slot).expect("valid move");
            assert_eq!(
                asset.rigs[0].root,
                expected
                    .into_iter()
                    .map(|n| original[n].clone())
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn camera_subtree_invalid_parent_slot_and_cycle_leave_candidate_unchanged() {
        let mut asset = edit::new_asset("refusals");
        asset.rigs[0].root.push(Node::Group {
            enabled: regia_framework::camera::asset::Value::Literal(true),
            nodes: Vec::new(),
        });
        let original = asset.clone();
        for (path, parent, slot, code) in [
            (vec![0], vec![3], 0, "camera_panel_not_a_group"),
            (vec![0], vec![], 6, "camera_panel_bad_index"),
            (vec![9], vec![], 0, "camera_panel_unknown_node"),
            (vec![4], vec![4], 0, "camera_canvas_cycle"),
        ] {
            assert_eq!(
                move_subtree(&mut asset, "follow", &path, &parent, slot)
                    .expect_err("refused")
                    .code,
                code
            );
            assert_eq!(asset, original);
        }
    }

    #[test]
    fn camera_view_fit_centers_cards_at_a_readable_zoom() {
        let view = egui::Rect::from_min_size(egui::pos2(0.0, 289.3), egui::vec2(1000.0, 409.8));
        let short = egui::Rect::from_min_max(egui::pos2(220.0, 10.0), egui::pos2(690.0, 486.0));
        let fit = fit_view(short, view).expect("cards fit");
        assert!(fit.scaling >= MIN_READABLE_ZOOM && fit.scaling <= MAX_FIT_ZOOM);
        let shown = fit * short;
        assert!(
            (shown.center().x - view.center().x).abs() < 0.01,
            "centered across: {shown:?}"
        );
        assert!(
            (shown.center().y - view.center().y).abs() < 0.01,
            "centered down: {shown:?}"
        );
        assert!(view.contains_rect(shown));
        let small = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(200.0, 80.0));
        assert_eq!(
            fit_view(small, view).map(|t| t.scaling),
            Some(MAX_FIT_ZOOM),
            "never magnified"
        );
        let tall = egui::Rect::from_min_max(egui::pos2(66.0, 24.0), egui::pos2(536.0, 968.0));
        let fit = fit_view(tall, view).expect("tall cards");
        assert_eq!(fit.scaling, MIN_READABLE_ZOOM, "a tall rig keeps a readable zoom");
        let shown = fit * tall;
        assert!(
            (shown.center().x - view.center().x).abs() < 0.01,
            "still centered across"
        );
        assert!(
            (shown.top() - (view.top() + FIT_MARGIN)).abs() < 0.01,
            "top cards shown first"
        );
        assert_eq!(fit_view(egui::Rect::NOTHING, view), None, "no cards, no fit");
        let tiny = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(10.0, 10.0));
        assert_eq!(
            fit_view(short, tiny),
            None,
            "a canvas inside its margins has no fit"
        );
    }

    #[test]
    fn camera_card_bounds_use_each_cards_measured_extent_around_its_position() {
        let mut session = Session::new(edit::new_asset("bounds"), 1);
        session.project();
        let projection = session.projection.take().expect("projection");
        let (path, id) = projection
            .ids
            .iter()
            .next()
            .map(|(path, id)| (path.clone(), *id))
            .expect("a card");
        let pos = projection.snarl.get_node_info(id).expect("node").pos;
        let only = Projection {
            snarl: projection.snarl,
            ids: BTreeMap::from([(path.clone(), id)]),
            links: Vec::new(),
            overview: projection.overview,
        };
        // egui-snarl reports a card's rect with its frame margin, outside the card's position.
        let extent = egui::Rect::from_min_max(egui::pos2(-7.0, -7.0), egui::pos2(463.0, 77.0));
        assert_eq!(
            card_bounds(&only, &BTreeMap::from([(path, extent)])),
            extent.translate(pos.to_vec2()),
            "the measured card, frame margin included"
        );
        assert_eq!(
            card_bounds(&only, &BTreeMap::new()),
            CARD_ESTIMATE.translate(pos.to_vec2()),
            "an unmeasured card uses the estimate"
        );
    }

    #[test]
    fn camera_view_refits_until_held_and_restores_a_held_view_on_new_ids() {
        use egui::emath::TSTransform;
        let scope = egui::Id::new(("camera-session", "follow"));
        let fitted = TSTransform::new(egui::vec2(265.0, 300.0), 0.8);
        let resized = TSTransform::new(egui::vec2(180.0, 290.0), 0.75);
        assert_eq!(
            CanvasView::place(None, scope, false, None, Some(fitted)),
            Some(fitted)
        );
        let mut view = CanvasView {
            scope,
            transform: fitted,
            held: false,
        };
        assert_eq!(
            CanvasView::place(Some(&view), scope, false, Some(fitted), Some(resized)),
            Some(resized),
            "an unheld view follows a resize"
        );
        assert_eq!(
            CanvasView::settle(fitted, Some(fitted), Some(fitted)),
            (fitted, false),
            "an unchanged view is not a move"
        );
        let nudged = TSTransform::new(fitted.translation + egui::vec2(0.2, 0.0), fitted.scaling);
        assert_eq!(
            CanvasView::settle(fitted, Some(fitted), Some(nudged)),
            (fitted, false),
            "a sub-tolerance refit is skipped"
        );
        let snarl_fit = TSTransform::new(egui::vec2(500.0, 330.0), 0.38);
        assert_eq!(
            CanvasView::settle(snarl_fit, None, Some(fitted)),
            (fitted, false),
            "egui-snarl's own first fit on a new id is replaced, not taken for a move"
        );
        let zoomed = TSTransform::new(egui::vec2(200.0, 250.0), 1.25);
        assert_eq!(
            CanvasView::settle(zoomed, Some(fitted), Some(resized)),
            (zoomed, true),
            "a pan or zoom wins over the fit"
        );
        view = CanvasView {
            scope,
            transform: zoomed,
            held: true,
        };
        assert!(CanvasView::held(Some(&view), scope));
        assert_eq!(
            CanvasView::place(Some(&view), scope, false, Some(zoomed), Some(resized)),
            None,
            "a held view survives a resize"
        );
        assert_eq!(
            CanvasView::place(Some(&view), scope, false, None, Some(resized)),
            Some(zoomed),
            "a semantic edit's new widget id gets the held view back"
        );
        assert_eq!(
            CanvasView::place(Some(&view), scope, true, None, Some(resized)),
            None,
            "framing a card leaves egui-snarl's framed view"
        );
        let other = egui::Id::new(("camera-session", "orbit"));
        assert!(!CanvasView::held(Some(&view), other));
        assert_eq!(
            CanvasView::place(Some(&view), other, false, None, Some(resized)),
            Some(resized),
            "another rig fits afresh"
        );
    }
}

/// Smallest zoom the automatic fit uses. Below it card text is too small to read, so a rig too
/// tall for the canvas at this zoom keeps it and shows the top of its cards instead.
pub(super) const MIN_READABLE_ZOOM: f32 = 0.75;
/// Largest zoom the automatic fit uses: cards at their natural size.
pub(super) const MAX_FIT_ZOOM: f32 = 1.0;
/// Margin, in points, the automatic fit keeps between the cards and the canvas edge.
const FIT_MARGIN: f32 = 12.0;
/// Card extent, in graph units relative to the card's position, assumed until a card has been
/// drawn and measured.
const CARD_ESTIMATE: egui::Rect = egui::Rect::from_min_max(egui::pos2(-7.0, -7.0), egui::pos2(433.0, 73.0));

/// The view transform the canvas is drawn with, kept across widget ids.
///
/// egui-snarl stores one view per widget id and fits a new id to the node positions alone (card
/// sizes ignored), which leaves the cards right of center and, for a tall list, too small to
/// read. The panel therefore places the view itself: it fits the measured cards on every frame
/// until the user pans, zooms, drags or frames a card, and then restores that held view on the
/// new widget ids that semantic edits and Escape create, so an edit never moves the user's view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct CanvasView {
    /// Document session and rig the view belongs to; another rig or document fits afresh.
    pub scope: egui::Id,
    /// View transform (graph units to points) after the draw.
    pub transform: egui::emath::TSTransform,
    /// The user panned, zoomed, dragged or framed a card, so the view is no longer fitted.
    pub held: bool,
}

impl CanvasView {
    /// Translation change, in points, below which a new automatic fit is not applied, so
    /// measurement rounding never makes the view creep.
    const TOLERANCE: f32 = 0.5;

    /// The transform to impose in `scope` this frame. `drawn` is the transform the widget id drew
    /// last frame, as kept in egui memory beside egui-snarl's own view (None for a new id or
    /// fresh memory, where egui-snarl starts from its own fit). A held view is restored only
    /// where egui-snarl lost it; an unheld one follows the automatic `fit`. None keeps
    /// egui-snarl's transform (the user's view, or a single framed card).
    #[must_use]
    pub fn place(
        view: Option<&Self>,
        scope: egui::Id,
        framing: bool,
        drawn: Option<egui::emath::TSTransform>,
        fit: Option<egui::emath::TSTransform>,
    ) -> Option<egui::emath::TSTransform> {
        if framing {
            return None;
        }
        match view.filter(|view| view.scope == scope) {
            Some(view) if view.held => drawn.is_none().then_some(view.transform),
            _ => fit,
        }
    }

    /// Whether the view in `scope` is held by the user.
    #[must_use]
    pub fn held(view: Option<&Self>, scope: egui::Id) -> bool {
        view.is_some_and(|view| view.scope == scope && view.held)
    }

    /// Settles the transform egui-snarl reports (`current`) against the one the same widget id
    /// drew last frame (`drawn`) and the one to impose (`place`). egui-snarl reports `drawn`
    /// unchanged unless the user panned or zoomed. Returns the transform to draw with and whether
    /// the user moved the view this frame (a move always wins over `place`).
    #[must_use]
    pub fn settle(
        current: egui::emath::TSTransform,
        drawn: Option<egui::emath::TSTransform>,
        place: Option<egui::emath::TSTransform>,
    ) -> (egui::emath::TSTransform, bool) {
        if drawn.is_some_and(|drawn| drawn != current) {
            return (current, true);
        }
        match place {
            Some(place)
                if (place.translation - current.translation).length() > Self::TOLERANCE
                    || (place.scaling - current.scaling).abs() > place.scaling * 1e-3 =>
            {
                (place, false)
            }
            _ => (current, false),
        }
    }
}

/// The view transform that shows `content` (graph units) inside `view` (points): zoomed to fit
/// between `MIN_READABLE_ZOOM` and `MAX_FIT_ZOOM` and centered. On an axis the content overflows
/// even at the minimum zoom, its start (top or left edge) is aligned with the canvas instead.
/// None for empty content or a canvas smaller than its margins.
#[must_use]
pub(super) fn fit_view(content: egui::Rect, view: egui::Rect) -> Option<egui::emath::TSTransform> {
    let room = view.shrink(FIT_MARGIN);
    if !content.is_positive() || !room.is_positive() {
        return None;
    }
    let zoom = (room.width() / content.width())
        .min(room.height() / content.height())
        .clamp(MIN_READABLE_ZOOM, MAX_FIT_ZOOM);
    let axis = |start: f32, room: f32, content_start: f32, content: f32| {
        let spare = room - content * zoom;
        start + spare.max(0.0) * 0.5 - content_start * zoom
    };
    let translation = egui::vec2(
        axis(room.min.x, room.width(), content.min.x, content.width()),
        axis(room.min.y, room.height(), content.min.y, content.height()),
    );
    translation
        .is_finite()
        .then_some(egui::emath::TSTransform::new(translation, zoom))
}

/// The graph-space bounds of the projected cards: each card's measured extent (`extents`,
/// relative to its position) at its position, or an estimate for a card not drawn yet. egui-snarl
/// draws a card's frame margin outside its position, so a card's extent starts left of and above
/// it, and bounds built from positions and sizes alone would fit the cards off center.
#[must_use]
pub(super) fn card_bounds(projection: &Projection, extents: &BTreeMap<Path, egui::Rect>) -> egui::Rect {
    projection
        .ids
        .iter()
        .filter_map(|(path, id)| {
            let info = projection.snarl.get_node_info(*id)?;
            let extent = extents.get(path).copied().unwrap_or(CARD_ESTIMATE);
            Some(extent.translate(info.pos.to_vec2()))
        })
        .fold(egui::Rect::NOTHING, |bounds, card| bounds.union(card))
}

#[derive(Clone)]
pub(super) struct ViewState {
    pub rig: String,
    pub positions: BTreeMap<Path, egui::Pos2>,
    pub collapsed: BTreeSet<Path>,
}

impl Session {
    pub fn view(&self) -> ViewState {
        ViewState {
            rig: self.rig.clone(),
            positions: self.positions.clone(),
            collapsed: self.collapsed.clone(),
        }
    }

    pub fn select_rig(&mut self, rig: &str) {
        if rig == self.rig {
            return;
        }
        let view = self.rig_views.remove(rig).unwrap_or_else(|| ViewState {
            rig: rig.to_owned(),
            positions: BTreeMap::new(),
            collapsed: BTreeSet::new(),
        });
        self.restore_view(&view);
    }

    pub fn restore_view(&mut self, view: &ViewState) {
        if view.rig != self.rig {
            self.rig_views.insert(self.rig.clone(), self.view());
        }
        self.rig.clone_from(&view.rig);
        self.positions.clone_from(&view.positions);
        self.collapsed.clone_from(&view.collapsed);
        self.invalidate();
    }
}

impl ViewState {
    pub fn insert_path(&mut self, inserted: &[usize]) {
        self.shift_paths(inserted, false);
    }

    pub fn remove_path(&mut self, removed: &[usize]) {
        self.shift_paths(removed, true);
    }

    fn shift_paths(&mut self, changed: &[usize], removal: bool) {
        let Some((index, parent)) = changed.split_last() else {
            return;
        };
        let remap = |path: &[usize]| -> Option<Path> {
            if removal && path.starts_with(changed) {
                return None;
            }
            let mut next = path.to_vec();
            if path.len() > parent.len() && path.starts_with(parent) {
                let at = &mut next[parent.len()];
                if removal && *at > *index {
                    *at -= 1;
                } else if !removal && *at >= *index {
                    *at += 1;
                }
            }
            Some(next)
        };
        self.positions = self
            .positions
            .iter()
            .filter_map(|(path, position)| Some((remap(path)?, *position)))
            .collect();
        self.collapsed = self.collapsed.iter().filter_map(|path| remap(path)).collect();
    }

    /// Applies removal and insertion index shifts to every retained session address.
    pub fn move_paths(&mut self, source: &[usize], destination: &[usize]) {
        let Some((source_index, source_parent)) = source.split_last() else {
            return;
        };
        let Some((destination_index, destination_parent)) = destination.split_last() else {
            return;
        };
        let remap = |path: &[usize]| {
            if path.starts_with(source) {
                let mut next = destination.to_vec();
                next.extend_from_slice(&path[source.len()..]);
                return next;
            }
            let mut next = path.to_vec();
            if next.len() > source_parent.len()
                && next.starts_with(source_parent)
                && next[source_parent.len()] > *source_index
            {
                next[source_parent.len()] -= 1;
            }
            if next.len() > destination_parent.len()
                && next.starts_with(destination_parent)
                && next[destination_parent.len()] >= *destination_index
            {
                next[destination_parent.len()] += 1;
            }
            next
        };
        self.positions = self
            .positions
            .iter()
            .map(|(path, position)| (remap(path), *position))
            .collect();
        self.collapsed = self.collapsed.iter().map(|path| remap(path)).collect();
    }
}
