// SPDX-License-Identifier: MPL-2.0
//! Selection, graph-space placement, and clipboard commands for node editors.

use std::collections::{BTreeMap, BTreeSet};

use egui::emath::TSTransform;
use egui_snarl::Snarl;
use egui_snarl::ui::SnarlWidget;
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::ecs::component::Mutable;
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::agent_parity::{self, Handler};

pub(crate) type Point = [f32; 2];

const VERSION: u32 = 1;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const DUPLICATE_STEP: f32 = 32.0;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Logic,
    Anim,
    StateTree,
    BehaviorTree,
    Material,
    Procedural,
    Camera,
}

#[derive(Clone, Debug)]
pub(crate) enum Action {
    Selection,
    Select(Vec<Value>),
    SelectAll,
    BoxSelect([f32; 4]),
    Copy,
    Cut,
    Paste { text: Option<String>, at: Point },
    Duplicate,
    AutoArrange,
}

#[derive(Resource, Default)]
struct Clipboard(String);

#[derive(Serialize, Deserialize)]
struct Payload<T> {
    version: u32,
    kind: String,
    fragment: T,
}

pub(crate) fn encode<T: Serialize>(kind: &str, fragment: T) -> Result<String, String> {
    let text = serde_json::to_string(&Payload {
        version: VERSION,
        kind: kind.into(),
        fragment,
    })
    .map_err(|err| err.to_string())?;
    check_size(&text)?;
    Ok(text)
}

fn check_size(text: &str) -> Result<(), String> {
    if text.len() > MAX_BYTES {
        return Err(tr!(
            "ed-graph-kit-clipboard-too-large",
            "The graph clipboard exceeds 4 MiB."
        ));
    }
    Ok(())
}

pub(crate) fn decode<T: DeserializeOwned>(kind: &str, text: &str) -> Result<T, String> {
    check_size(text)?;
    // Check the envelope before decoding the graph-specific payload.
    let payload: Payload<Value> = serde_json::from_str(text).map_err(|_| invalid_fragment())?;
    if payload.version != VERSION || payload.kind != kind {
        return Err(tr!(
            "ed-graph-kit-clipboard-wrong-kind",
            "The clipboard holds an incompatible graph fragment."
        ));
    }
    serde_json::from_value(payload.fragment).map_err(|_| invalid_fragment())
}

pub(crate) fn origin(points: impl IntoIterator<Item = Point>) -> Point {
    points
        .into_iter()
        .reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1])])
        .unwrap_or_default()
}

pub(crate) fn offset(point: Point, origin: Point) -> Result<Point, String> {
    place(point, [-origin[0], -origin[1]])
}

pub(crate) fn place(at: Point, offset: Point) -> Result<Point, String> {
    let pos = [at[0] + offset[0], at[1] + offset[1]];
    if pos.iter().all(|n| n.is_finite()) {
        Ok(pos)
    } else {
        Err(tr!(
            "ed-graph-kit-clipboard-invalid-position",
            "The graph position must be finite."
        ))
    }
}

pub(crate) fn free_name(
    wanted: &str,
    taken: &BTreeSet<String>,
    valid: impl Fn(&str) -> bool,
    max_base_chars: usize,
    fallback: &str,
) -> String {
    let valid_as_is = valid(wanted);
    if !taken.contains(wanted) && valid_as_is {
        return wanted.into();
    }
    let base: String = wanted
        .chars()
        .filter(|c| valid_as_is || c.is_ascii_alphanumeric() || *c == '_')
        .take(max_base_chars)
        .collect();
    let base = if base.is_empty() { fallback } else { &base };
    (2..)
        .map(|number| format!("{base}_{number}"))
        .find(|candidate| !taken.contains(candidate))
        .unwrap_or_else(|| base.to_owned())
}

pub(crate) fn choose<K: Clone + Ord>(group: &BTreeSet<K>, primary: Option<&K>) -> BTreeSet<K> {
    match primary {
        Some(id) if group.contains(id) => group.clone(),
        Some(id) => BTreeSet::from([id.clone()]),
        None => BTreeSet::new(),
    }
}

pub(crate) fn toggle<K: Ord>(picked: &mut BTreeSet<K>, node: K) {
    if !picked.remove(&node) {
        picked.insert(node);
    }
}

// A clipboard paste is one interactive command. Limit both its serialized size and its fan-out.
const MAX_NODES: usize = 4096;

pub(crate) fn check_node_count(count: usize) -> Result<(), String> {
    if count == 0 {
        Err(empty_selection())
    } else if count > MAX_NODES {
        Err(tr!(
            "ed-graph-kit-clipboard-node-limit",
            "A graph clipboard can hold up to 4,096 nodes."
        ))
    } else {
        Ok(())
    }
}

pub(crate) fn tree_roots<K: Clone + Ord>(
    children: &BTreeMap<K, Vec<K>>,
    max_depth: usize,
) -> Result<Vec<K>, String> {
    let mut has_parent = BTreeSet::new();
    for child in children.values().flatten() {
        if !children.contains_key(child) || !has_parent.insert(child) {
            return Err(invalid_fragment());
        }
    }
    let roots: Vec<_> = children.keys().filter(|id| !has_parent.contains(id)).collect();
    let mut pending: Vec<_> = roots.iter().map(|&root| (root, 0)).collect();
    let mut count = 0;
    while let Some((id, depth)) = pending.pop() {
        if depth >= max_depth {
            return Err(invalid_fragment());
        }
        count += 1;
        pending.extend(children[id].iter().map(|child| (child, depth + 1)));
    }
    if count != children.len() {
        return Err(invalid_fragment());
    }
    Ok(roots.into_iter().cloned().collect())
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Fragment<K: Ord, N> {
    pub(crate) nodes: BTreeMap<K, N>,
    pub(crate) offsets: BTreeMap<K, Point>,
}

impl<K: Clone + Ord, N> Fragment<K, N> {
    pub(crate) fn capture(
        nodes: BTreeMap<K, N>,
        positions: &BTreeMap<K, Point>,
    ) -> Result<(Self, Point), String> {
        check_node_count(nodes.len())?;
        let points = nodes
            .keys()
            .map(|id| positions.get(id).copied().unwrap_or_default());
        let anchor = origin(points.clone());
        let offsets = nodes
            .keys()
            .cloned()
            .zip(points)
            .map(|(id, point)| offset(point, anchor).map(|relative| (id, relative)))
            .collect::<Result<_, _>>()?;
        Ok((Self { nodes, offsets }, anchor))
    }

    pub(crate) fn positions(&self, at: Point) -> Result<BTreeMap<K, Point>, String> {
        check_node_count(self.nodes.len())?;
        if !self.nodes.keys().eq(self.offsets.keys()) {
            return Err(invalid_fragment());
        }
        self.offsets
            .iter()
            .map(|(id, pos)| place(at, *pos).map(|point| (id.clone(), point)))
            .collect()
    }
}

pub(crate) fn invalid_fragment() -> String {
    tr!("ed-graph-kit-clipboard-invalid", "Invalid graph clipboard.")
}

pub(crate) fn cut_label() -> String {
    tr!("ed-graph-kit-clipboard-cut", "Cut nodes")
}

pub(crate) fn paste_label() -> String {
    tr!("ed-graph-kit-clipboard-paste", "Paste nodes")
}

pub(crate) fn arrange_label() -> String {
    tr!("ed-graph-kit-auto-arrange", "Auto-arrange nodes")
}

pub(crate) fn duplicate_label() -> String {
    tr!("ed-graph-kit-clipboard-duplicate", "Duplicate nodes")
}

pub(crate) fn no_document() -> String {
    tr!(
        "ed-graph-kit-clipboard-no-document",
        "Open a graph to use its clipboard."
    )
}

pub(crate) fn id_limit() -> String {
    tr!(
        "ed-graph-kit-clipboard-id-limit",
        "The graph cannot allocate another node ID."
    )
}

pub(crate) fn empty_selection() -> String {
    tr!(
        "ed-graph-kit-clipboard-empty-selection",
        "Select nodes to use the graph clipboard."
    )
}

pub(crate) trait Editor: Resource<Mutability = Mutable> {
    type Id: Clone + Ord + Serialize + DeserializeOwned;
    type Clip: Serialize + DeserializeOwned;
    const KIND: &'static str;

    fn connections(&self) -> Vec<(Self::Id, Self::Id)>;
    fn arrange_nodes(&self) -> BTreeMap<Self::Id, super::arrange::ArrangeNode> {
        self.positions()
            .into_iter()
            .map(|(id, position)| {
                (
                    id,
                    super::arrange::ArrangeNode {
                        position,
                        size: [240.0, 180.0],
                        pinned: false,
                    },
                )
            })
            .collect()
    }
    fn move_nodes(world: &mut World, positions: BTreeMap<Self::Id, Point>) -> Result<(), String>;

    fn encode(clip: Self::Clip) -> Result<String, String> {
        encode(Self::KIND, clip)
    }

    fn decode(text: &str) -> Result<Self::Clip, String> {
        decode(Self::KIND, text)
    }

    fn remember(&mut self, _text: &str) {}

    fn is_open(&self) -> bool;
    fn positions(&self) -> BTreeMap<Self::Id, Point>;

    /// Nodes inside `rect` (`[x0, y0, x1, y1]`, possibly inverted). The default is each node's
    /// position point. A host whose nodes occupy a rectangle (a note frame) overrides this.
    fn box_hits(&self, rect: [f32; 4]) -> BTreeSet<Self::Id> {
        inside(self.positions(), rect)
    }
    fn primary_selection(&self) -> Option<Self::Id> {
        None
    }
    fn restore_primary_selection(&mut self, _primary: Option<Self::Id>) {}

    fn selected(&self) -> BTreeSet<Self::Id>;
    fn select(&mut self, nodes: BTreeSet<Self::Id>);
    fn capture(&self, nodes: &BTreeSet<Self::Id>) -> Result<(Self::Clip, Point), String>;
    fn remove(world: &mut World, nodes: &BTreeSet<Self::Id>) -> Result<(), String>;
    fn insert(
        world: &mut World,
        label: &str,
        fragment: Self::Clip,
        at: Point,
    ) -> Result<BTreeSet<Self::Id>, String>;
}

#[derive(Default, Serialize)]
pub(crate) struct Outcome<K> {
    pub(crate) selected: BTreeSet<K>,
    pub(crate) text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) positions: Option<Vec<(K, Point)>>,
}

pub(crate) fn remember(world: &mut World, text: &str) {
    world.insert_resource(Clipboard(text.to_owned()));
}

pub(crate) fn recalled(world: &World) -> Result<&str, String> {
    world
        .get_resource::<Clipboard>()
        .map(|clip| clip.0.as_str())
        .ok_or_else(|| {
            tr!(
                "ed-graph-kit-clipboard-no-fragment",
                "The graph clipboard is empty."
            )
        })
}

pub(crate) fn inside<K: Ord>(positions: BTreeMap<K, Point>, [x0, y0, x1, y1]: [f32; 4]) -> BTreeSet<K> {
    let rect = egui::Rect::from_two_pos(egui::pos2(x0, y0), egui::pos2(x1, y1));
    positions
        .into_iter()
        .filter_map(|(id, [x, y])| rect.contains(egui::pos2(x, y)).then_some(id))
        .collect()
}

pub(crate) fn explicit_selection<K: Ord + DeserializeOwned>(
    values: Vec<Value>,
    positions: &BTreeMap<K, Point>,
) -> Result<BTreeSet<K>, String> {
    let nodes = serde_json::from_value::<BTreeSet<K>>(Value::Array(values)).map_err(|_| {
        tr!(
            "ed-graph-kit-clipboard-bad-selection",
            "The node IDs do not match the graph kind."
        )
    })?;
    if nodes.iter().any(|id| !positions.contains_key(id)) {
        return Err(tr!(
            "ed-graph-kit-clipboard-missing-node",
            "A selected node is outside the current graph."
        ));
    }
    Ok(nodes)
}

#[tracing::instrument(target = "regia_editor", skip_all, name = "graph_clipboard_edit")]
pub(crate) fn run<E: Editor>(world: &mut World, action: Action) -> Result<Outcome<E::Id>, String> {
    let editor = world
        .get_resource::<E>()
        .filter(|editor| editor.is_open())
        .ok_or_else(no_document)?;
    let mut text = None;
    let inspect_positions = matches!(action, Action::Selection | Action::AutoArrange);
    let arranging = matches!(action, Action::AutoArrange);
    let primary = if arranging {
        editor.primary_selection()
    } else {
        None
    };
    let update_selection = !matches!(action, Action::Copy | Action::Selection);
    let selected = match action {
        Action::Selection => editor.selected(),
        Action::Select(nodes) => explicit_selection(nodes, &editor.positions())?,
        Action::SelectAll => editor.positions().into_keys().collect(),
        Action::BoxSelect(rect) => editor.box_hits(rect),
        Action::Copy | Action::Cut => {
            let nodes = editor.selected();
            let (fragment, _) = editor.capture(&nodes)?;
            let encoded = E::encode(fragment)?;
            check_size(&encoded)?;
            let selected = if matches!(action, Action::Cut) {
                E::remove(world, &nodes)?;
                BTreeSet::new()
            } else {
                nodes
            };
            remember(world, &encoded);
            world.resource_mut::<E>().remember(&encoded);
            text = Some(encoded);
            selected
        }
        Action::Paste { text, at } => {
            let input = match text.as_deref() {
                Some(text) => text,
                None => recalled(world)?,
            };
            check_size(input)?;
            let fragment = E::decode(input)?;
            E::insert(world, &paste_label(), fragment, at)?
        }
        Action::AutoArrange => {
            let selected = editor.selected();
            let positions = super::arrange::auto_arrange(
                &editor.arrange_nodes(),
                &editor.connections(),
                &selected,
                [64.0, 40.0],
            )
            .map_err(|_| {
                tr!(
                    "ed-graph-kit-arrange-refused",
                    "The graph cannot be arranged: check its size, selection and node bounds."
                )
            })?;
            let before = editor.positions();
            if positions.iter().any(|(id, at)| before.get(id) != Some(at)) {
                E::move_nodes(world, positions)?;
            }
            selected
        }
        Action::Duplicate => {
            let (fragment, anchor) = editor.capture(&editor.selected())?;
            let at = place(anchor, [DUPLICATE_STEP, DUPLICATE_STEP])?;
            E::insert(world, &duplicate_label(), fragment, at)?
        }
    };
    if update_selection {
        let mut editor = world.resource_mut::<E>();
        editor.select(selected.clone());
        if arranging {
            editor.restore_primary_selection(primary.filter(|id| selected.contains(id)));
        }
    }
    let positions = inspect_positions.then(|| world.resource::<E>().positions().into_iter().collect());
    Ok(Outcome {
        selected,
        text,
        positions,
    })
}

pub(crate) fn perform<E: Editor>(
    ui: &egui::Context,
    world: &mut World,
    action: Action,
) -> Result<(), String> {
    let outcome = run::<E>(world, action)?;
    if let Some(text) = outcome.text {
        ui.copy_text(text);
    }
    Ok(())
}

pub(crate) fn toolbar(ui: &mut egui::Ui, picked: bool, editable: bool, at: Point) -> Option<Action> {
    toolbar_inner(ui, picked, editable, at, true)
}

pub(crate) fn fixed_toolbar(ui: &mut egui::Ui, picked: bool, editable: bool, at: Point) -> Option<Action> {
    toolbar_inner(ui, picked, editable, at, false)
}

fn toolbar_inner(
    ui: &mut egui::Ui,
    picked: bool,
    editable: bool,
    at: Point,
    arrange: bool,
) -> Option<Action> {
    use agent_parity::*;
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        for (control, enabled, request) in [
            (GRAPH_SELECT_ALL, true, Action::SelectAll),
            (GRAPH_COPY, picked, Action::Copy),
            (GRAPH_CUT, picked && editable, Action::Cut),
            (GRAPH_PASTE, editable, Action::Paste { text: None, at }),
            (GRAPH_DUPLICATE, picked && editable, Action::Duplicate),
        ] {
            if action_enabled(ui, enabled, &control, None).clicked() {
                action = Some(request);
            }
        }
        if arrange && action_enabled(ui, editable, &GRAPH_AUTO_ARRANGE, None).clicked() {
            action = Some(Action::AutoArrange);
        }
    });
    action.filter(|_| {
        crate::canvas_keys::first_in_frame(
            ui.ctx(),
            ui.id().with("graph-clipboard-toolbar"),
            ui.ctx().cumulative_frame_nr(),
        )
    })
}

pub(crate) fn cursor(response: &egui::Response, transform: TSTransform) -> Option<Point> {
    if !response.contains_pointer() {
        return None;
    }
    let global = response.ctx.input(|input| input.pointer.hover_pos())?;
    let local = transform.inverse() * global;
    Some([local.x, local.y])
}

pub(crate) fn shortcut(response: &egui::Response, at: Point) -> Option<Action> {
    let ctx = &response.ctx;
    if !(response.contains_pointer() || response.has_focus()) || ctx.text_edit_focused() {
        return None;
    }
    let event = ctx.input_mut(|input| {
        let at = input.events.iter().position(|event| match event {
            egui::Event::Copy | egui::Event::Cut => true,
            egui::Event::Paste(text) => text.len() <= MAX_BYTES,
            egui::Event::Key {
                key: egui::Key::A | egui::Key::D,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } => modifiers.command && !modifiers.shift && !modifiers.alt,
            _ => false,
        })?;
        Some(input.events.remove(at))
    })?;
    let action = match event {
        egui::Event::Copy => Action::Copy,
        egui::Event::Cut => Action::Cut,
        egui::Event::Paste(text) => Action::Paste { text: Some(text), at },
        egui::Event::Key {
            key: egui::Key::A, ..
        } => Action::SelectAll,
        egui::Event::Key {
            key: egui::Key::D, ..
        } => Action::Duplicate,
        _ => return None,
    };
    crate::canvas_keys::first_in_frame(
        ctx,
        egui::Id::new("graph-clipboard-shortcut"),
        ctx.cumulative_frame_nr(),
    )
    .then_some(action)
}

pub(crate) fn tree_position(row: usize, depth: usize) -> Point {
    // Hierarchy layout is expressed in graph units, before the UI transform scales the canvas.
    [depth as f32 * 168.0, row as f32 * 34.0]
}

pub(crate) fn tree_canvas<'a, K: Ord>(
    ui: &mut egui::Ui,
    nodes: &'a BTreeMap<K, Point>,
    node_size: egui::Vec2,
) -> (
    egui::Response,
    egui::Painter,
    BTreeMap<&'a K, egui::Rect>,
    TSTransform,
) {
    let mut bounds = egui::Rect::from_min_size(egui::Pos2::ZERO, node_size);
    for &[x, y] in nodes.values() {
        bounds = bounds.union(egui::Rect::from_min_size(egui::pos2(x, y), node_size));
    }
    let gap = ui.spacing().item_spacing;
    let size = bounds.size() + gap * 2.0;
    let viewport_width = ui.available_width();
    let width = if viewport_width.is_finite() {
        size.x.max(viewport_width)
    } else {
        size.x
    };
    let size = egui::vec2(width, size.y + ui.spacing().interact_size.y);
    let (response, painter) = ui.allocate_painter(size, egui::Sense::click_and_drag());
    let shift = response.rect.min.to_vec2() - bounds.min.to_vec2() + gap;
    let transform = TSTransform::from_translation(shift);
    let rects = nodes
        .iter()
        .map(|(id, &[x, y])| {
            (
                id,
                transform.mul_rect(egui::Rect::from_min_size(egui::pos2(x, y), node_size)),
            )
        })
        .collect();
    (response, painter, rects, transform)
}

pub(crate) fn marquee<K: Clone + Ord>(
    ui: &egui::Ui,
    response: &egui::Response,
    painter: &egui::Painter,
    rects: &BTreeMap<&K, egui::Rect>,
) -> Option<BTreeSet<K>> {
    let ctx = &response.ctx;
    let (start, position, released) = ctx.input(|input| {
        (
            (input.modifiers.shift && input.pointer.primary_pressed())
                .then(|| input.pointer.interact_pos())
                .flatten()
                .filter(|pos| response.interact_rect.contains(*pos)),
            input.pointer.interact_pos(),
            input.pointer.primary_released(),
        )
    });
    let id = response.id.with("graph-marquee");
    let from = ctx.data_mut(|data| {
        if let Some(start) = start {
            data.insert_temp(id, start);
        }
        let from = data.get_temp::<egui::Pos2>(id);
        if released {
            data.remove::<egui::Pos2>(id);
        }
        from
    })?;
    let to = position?;
    let style = ui.style();
    if (from - to).length_sq() <= style.spacing.item_spacing.length_sq() {
        return None;
    }
    let rect = egui::Rect::from_two_pos(from, to).intersect(response.interact_rect);
    let stroke = style.visuals.selection.stroke;
    painter.rect_stroke(
        rect,
        style.visuals.widgets.active.corner_radius,
        stroke,
        egui::StrokeKind::Inside,
    );
    released.then(|| {
        rects
            .iter()
            .filter(|(_, node)| rect.intersects(**node))
            .map(|(&id, _)| id.clone())
            .collect()
    })
}

fn boxed<T, K: Ord>(
    ui: &egui::Ui,
    widget: &SnarlWidget,
    snarl: &Snarl<T>,
    key: impl Fn(&T) -> Option<K>,
) -> BTreeSet<K> {
    widget
        .get_selected_nodes(ui)
        .into_iter()
        .filter_map(|id| snarl.get_node(id).and_then(&key))
        .collect()
}

pub(crate) fn snarl_box<T, K: Clone + Ord>(
    ui: &egui::Ui,
    widget: &SnarlWidget,
    snarl: &Snarl<T>,
    key: impl Fn(&T) -> Option<K>,
    previous: &mut BTreeSet<K>,
) -> Option<BTreeSet<K>> {
    if !ui.input(|input| input.pointer.primary_released()) {
        return None;
    }
    let picked = boxed(ui, widget, snarl, key);
    if picked == *previous {
        return None;
    }
    previous.clone_from(&picked);
    (!picked.is_empty()).then_some(picked)
}

pub(crate) fn agent_method() -> (MethodSchema, Handler) {
    const fn param(
        name: &'static str,
        kind: &'static str,
        required: bool,
        description: &'static str,
    ) -> ParamSchema {
        ParamSchema {
            name,
            kind,
            required,
            description,
        }
    }
    (
        MethodSchema {
            name: "editor.graph_clipboard",
            tool: "editor_graph_clipboard",
            description: "Select, transfer and auto-arrange graph nodes. Each edit uses one global undo step.",
            params: const {
                &[
                    param(
                        "kind",
                        "string",
                        true,
                        "logic, anim, state_tree, behavior_tree, material, procedural, or camera.",
                    ),
                    param(
                        "action",
                        "string",
                        true,
                        "selection, select, select_all, box_select, copy, cut, paste, duplicate, auto_arrange, tabs, new_tab, switch_tab, or close_tab.",
                    ),
                    param(
                        "rect",
                        "array",
                        false,
                        "Box selection corners [x0, y0, x1, y1] in graph coordinates.",
                    ),
                    param(
                        "at",
                        "array",
                        false,
                        "Paste anchor [x, y] in graph coordinates, default [0, 0].",
                    ),
                    param("nodes", "array", false, "Node IDs for select."),
                    param("tab", "integer", false, "Tab ID for switch_tab or close_tab."),
                    param(
                        "text",
                        "string",
                        false,
                        "Explicit clipboard text for paste, otherwise use the editor clipboard.",
                    ),
                ]
            },
            result: "{ selected, text, positions? } or { tabs }",
            mutating: true,
            permission: Permission::EditScene,
        },
        agent_call as Handler,
    )
}

fn point_param<const N: usize>(params: &Value, key: &str) -> Result<Option<[f32; N]>, RpcError>
where
    [f32; N]: DeserializeOwned,
{
    params
        .get(key)
        .map(|value| {
            serde_json::from_value::<[f32; N]>(value.clone())
                .ok()
                .filter(|numbers| numbers.iter().all(|n| n.is_finite()))
                .ok_or_else(|| {
                    RpcError::invalid_params(format!("{key} must be an array of {N} finite numbers"))
                })
        })
        .transpose()
}

fn agent_call(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let kind = serde_json::from_value(params["kind"].clone())
        .map_err(|_| RpcError::invalid_params("unknown graph kind"))?;
    use super::tabs;
    let tab_id = || {
        params["tab"]
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("action requires a tab ID"))
    };
    let tab_action = match params["action"].as_str() {
        Some("tabs") => Some(tabs::Action::List),
        Some("new_tab") => Some(tabs::Action::New),
        Some("switch_tab") => Some(tabs::Action::Switch(tab_id()?)),
        Some("close_tab") => Some(tabs::Action::Close(tab_id()?)),
        _ => None,
    };
    if let Some(action) = tab_action {
        let tabs = match kind {
            Kind::Logic => tabs::run::<crate::logic_graph_editor::LogicEditor>(world, action),
            Kind::Anim => tabs::run::<crate::anim::AnimEditor>(world, action),
            Kind::StateTree => tabs::run::<crate::state_tree_editor::StEditor>(world, action),
            Kind::BehaviorTree => tabs::run::<crate::bt_editor::BtEditor>(world, action),
            Kind::Material | Kind::Procedural | Kind::Camera => {
                return Err(RpcError::invalid_params(
                    "use the graph kind's document controls to switch documents",
                ));
            }
        }
        .map_err(refused)?;
        return Ok(json!({ "tabs": tabs }));
    }
    let action = match params["action"].as_str() {
        Some("selection") => Action::Selection,
        Some("select") => Action::Select(
            params["nodes"]
                .as_array()
                .cloned()
                .ok_or_else(|| RpcError::invalid_params("select requires nodes"))?,
        ),
        Some("select_all") => Action::SelectAll,
        Some("box_select") => Action::BoxSelect(
            point_param(params, "rect")?
                .ok_or_else(|| RpcError::invalid_params("box_select requires rect"))?,
        ),
        Some("copy") => Action::Copy,
        Some("cut") => Action::Cut,
        Some("paste") => Action::Paste {
            text: params["text"]
                .as_str()
                .map(|text| check_size(text).map(|()| text.to_owned()).map_err(refused))
                .transpose()?,
            at: point_param(params, "at")?.unwrap_or_default(),
        },
        Some("duplicate") => Action::Duplicate,
        Some("auto_arrange") => Action::AutoArrange,
        _ => return Err(RpcError::invalid_params("unknown graph clipboard action")),
    };
    let result = match kind {
        Kind::Logic => run::<crate::logic_graph_editor::LogicEditor>(world, action).map(|out| json!(out)),
        Kind::Anim => run::<crate::anim::AnimEditor>(world, action).map(|out| json!(out)),
        Kind::StateTree => run::<crate::state_tree_editor::StEditor>(world, action).map(|out| json!(out)),
        Kind::BehaviorTree => run::<crate::bt_editor::BtEditor>(world, action).map(|out| json!(out)),
        Kind::Material => run::<crate::matgraph_editor::MatGraphEditor>(world, action).map(|out| json!(out)),
        Kind::Procedural => run::<crate::procgen::doc::ProcGraphDoc>(world, action).map(|out| json!(out)),
        Kind::Camera => crate::camera_panel::clipboard_action(world, action).map(|out| json!(out)),
    };
    result.map_err(refused)
}

fn refused(message: String) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "graph_clipboard_refused",
        message,
        "see book/agents/graph-clipboard.md",
    )
}
