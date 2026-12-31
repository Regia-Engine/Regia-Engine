// SPDX-License-Identifier: MPL-2.0
//! Geometry graph canvas, typed sockets, parameter editing and a bounded wireframe preview.

use super::{GeometryNodesEditor, evaluate, replace};
use crate::graph_kit::{
    self,
    snarl::{
        InPin, InPinId, OutPin, OutPinId, Snarl,
        ui::{PinInfo, SnarlViewer, SnarlWidget},
    },
};
use regia_ecs::prelude::*;
use regia_gen::geometry_graph::{Graph, NodeId, NodeOp, SocketType};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Resource, Default)]
struct PanelState {
    snarl: Snarl<NodeId>,
    revision: Option<u64>,
    selected: Option<NodeId>,
    search: String,
    message: String,
    path: String,
    parameter_json: Option<(NodeId, String)>,
    applied_frame: Option<u64>,
    keys: crate::canvas_keys::GraphKeys,
    anchor: Option<NodeId>,
}

struct Viewer<'a> {
    graph: &'a mut Graph,
    selected: &'a mut Option<NodeId>,
    message: &'a mut String,
}
fn color(ui: &egui::Ui, ty: SocketType) -> egui::Color32 {
    let palette = crate::theme::ui_tokens(ui.ctx()).data_kinds;
    let index = match ty {
        SocketType::Mesh => 0,
        SocketType::Curve => 1,
        SocketType::Points => 2,
        SocketType::Float => 3,
        SocketType::Vector => 4,
        SocketType::Int => 5,
        SocketType::Bool => 6,
        SocketType::Field => 7,
    };
    palette[index]
}
impl SnarlViewer<NodeId> for Viewer<'_> {
    fn title(&mut self, node: &NodeId) -> String {
        self.graph
            .nodes
            .get(node)
            .map_or_else(|| "?".into(), |n| format!("{} #{node}", n.op.kind()))
    }
    fn inputs(&mut self, node: &NodeId) -> usize {
        self.graph.nodes.get(node).map_or(0, |n| n.op.inputs().len())
    }
    fn outputs(&mut self, _node: &NodeId) -> usize {
        1
    }
    fn show_header(
        &mut self,
        node: graph_kit::snarl::NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<NodeId>,
    ) {
        if let Some(id) = snarl.get_node(node).copied() {
            let title = self.title(&id);
            if ui.selectable_label(*self.selected == Some(id), title).clicked() {
                *self.selected = Some(id);
            }
        }
    }
    fn show_input(
        &mut self,
        pin: &InPin,
        ui: &mut egui::Ui,
        snarl: &mut Snarl<NodeId>,
    ) -> impl graph_kit::snarl::ui::SnarlPin + 'static {
        let socket = snarl
            .get_node(pin.id.node)
            .and_then(|id| self.graph.nodes.get(id))
            .and_then(|n| n.op.inputs().get(pin.id.input).copied());
        if let Some(socket) = socket {
            ui.label(format!("{} ({:?})", socket.name, socket.ty));
            PinInfo::circle().with_fill(color(ui, socket.ty))
        } else {
            PinInfo::circle()
        }
    }
    fn show_output(
        &mut self,
        pin: &OutPin,
        ui: &mut egui::Ui,
        snarl: &mut Snarl<NodeId>,
    ) -> impl graph_kit::snarl::ui::SnarlPin + 'static {
        let ty = snarl
            .get_node(pin.id.node)
            .and_then(|id| self.graph.nodes.get(id))
            .map_or(SocketType::Mesh, |n| n.op.output_type());
        ui.label(format!("{ty:?}"));
        PinInfo::circle().with_fill(color(ui, ty))
    }
    fn connect(&mut self, from: &OutPin, to: &InPin, snarl: &mut Snarl<NodeId>) {
        let (Some(&a), Some(&b)) = (snarl.get_node(from.id.node), snarl.get_node(to.id.node)) else {
            return;
        };
        let input = self
            .graph
            .nodes
            .get(&b)
            .and_then(|n| n.op.inputs().get(to.id.input).copied());
        if let Some(input) = input {
            match self.graph.connect(a, b, input.name) {
                Ok(()) => {
                    snarl.drop_inputs(to.id);
                    snarl.connect(from.id, to.id);
                    self.message.clear();
                }
                Err(e) => *self.message = e.to_string(),
            }
        }
    }
    fn disconnect(&mut self, from: &OutPin, to: &InPin, snarl: &mut Snarl<NodeId>) {
        if let Some(&id) = snarl.get_node(to.id.node)
            && let Some(node) = self.graph.nodes.get_mut(&id)
            && let Some(input) = node.op.inputs().get(to.id.input)
        {
            node.inputs.remove(input.name);
        }
        snarl.disconnect(from.id, to.id);
    }
    fn drop_inputs(&mut self, pin: &InPin, snarl: &mut Snarl<NodeId>) {
        if let Some(&id) = snarl.get_node(pin.id.node)
            && let Some(node) = self.graph.nodes.get_mut(&id)
            && let Some(input) = node.op.inputs().get(pin.id.input)
        {
            node.inputs.remove(input.name);
        }
        snarl.drop_inputs(pin.id);
    }
    fn drop_outputs(&mut self, pin: &OutPin, snarl: &mut Snarl<NodeId>) {
        if let Some(&id) = snarl.get_node(pin.id.node) {
            for node in self.graph.nodes.values_mut() {
                node.inputs.retain(|_, source| *source != id);
            }
        }
        snarl.drop_outputs(pin.id);
    }
}
fn rebuild(state: &mut PanelState, graph: &Graph) {
    state.snarl = Snarl::new();
    let ids: BTreeMap<_, _> = graph
        .nodes
        .iter()
        .map(|(&id, node)| {
            (
                id,
                state
                    .snarl
                    .insert_node(egui::pos2(node.position[0], node.position[1]), id),
            )
        })
        .collect();
    for (&id, node) in &graph.nodes {
        for (input, socket) in node.op.inputs().iter().enumerate() {
            if let Some(source) = node.inputs.get(socket.name).and_then(|s| ids.get(s)) {
                state.snarl.connect(
                    OutPinId {
                        node: *source,
                        output: 0,
                    },
                    InPinId {
                        node: ids[&id],
                        input,
                    },
                );
            }
        }
    }
}
fn keyboard_action(
    state: &mut PanelState,
    graph: &mut Graph,
    ids: &[NodeId],
    action: crate::canvas_keys::GraphAction,
) -> Result<(), String> {
    use crate::canvas_keys::GraphAction;
    let row = match &action {
        GraphAction::Activate(row)
        | GraphAction::Delete(row)
        | GraphAction::Nudge(row, _)
        | GraphAction::AddAfter(row, _)
        | GraphAction::Connect(row, _) => *row,
    };
    let Some(&id) = ids.get(row) else { return Ok(()) };
    let mut next = graph.clone();
    match action {
        GraphAction::Activate(_) => {
            state.selected = Some(id);
            state.keys.frame = state
                .snarl
                .node_ids()
                .find(|(_, node)| **node == id)
                .map(|(id, _)| id);
            state.keys.frame_epoch = state.keys.frame_epoch.wrapping_add(1);
            return Ok(());
        }
        GraphAction::Delete(_) => {
            next.nodes.remove(&id);
            for node in next.nodes.values_mut() {
                node.inputs.retain(|_, source| *source != id);
            }
            if next.output == id {
                next.output = next.nodes.last_key_value().map_or(0, |(&id, _)| id);
            }
        }
        GraphAction::Nudge(_, delta) => {
            if let Some(node) = next.nodes.get_mut(&id) {
                node.position = [node.position[0] + delta[0], node.position[1] + delta[1]];
            }
        }
        GraphAction::AddAfter(_, kind) => {
            let source = next.nodes.get(&id).ok_or("Missing source node")?;
            let op = NodeOp::catalog()
                .into_iter()
                .find(|op| op.kind() == kind)
                .ok_or("Unknown node kind")?;
            let input = op
                .inputs()
                .into_iter()
                .find(|input| input.ty == source.op.output_type())
                .ok_or("No compatible input")?
                .name;
            let position = [source.position[0] + 220.0, source.position[1]];
            let added = next.add(op, position).map_err(|e| e.to_string())?;
            next.connect(id, added, input).map_err(|e| e.to_string())?;
        }
        GraphAction::Connect(_, form) => {
            let target = next
                .nodes
                .iter()
                .find(|(id, node)| {
                    form.target.trim() == id.to_string()
                        || form.target.trim() == format!("{} #{id}", node.op.kind())
                })
                .map(|(&id, _)| id)
                .ok_or("Target must be a node number or its row name")?;
            next.connect(id, target, form.input.trim())
                .map_err(|e| e.to_string())?;
        }
    }
    next.validate_authoring().map_err(|e| e.to_string())?;
    *graph = next;
    if state.selected.is_some_and(|id| !graph.nodes.contains_key(&id)) {
        state.selected = None;
    }
    state.keys.frame = None;
    rebuild(state, graph);
    Ok(())
}
fn keyboard_ui(ui: &mut egui::Ui, state: &mut PanelState, graph: &mut Graph, fresh: bool) {
    use crate::canvas_keys::{GraphRows, graph_keys_ui};
    let ids: Vec<_> = graph.nodes.keys().copied().collect();
    graph_kit::canvas::follow_anchor(&mut state.keys, state.anchor.as_ref(), &ids);
    let name = |row: usize| {
        ids.get(row)
            .and_then(|id| {
                graph
                    .nodes
                    .get(id)
                    .map(|node| format!("{} #{id}", node.op.kind()))
            })
            .unwrap_or_default()
    };
    let kinds = |row: usize, filter: &str| {
        let source = ids.get(row).and_then(|id| graph.nodes.get(id));
        NodeOp::catalog()
            .into_iter()
            .filter(|op| {
                source.is_some_and(|source| {
                    op.inputs()
                        .iter()
                        .any(|input| input.ty == source.op.output_type())
                }) && graph_kit::search::fuzzy_score(filter, op.kind()).is_some()
            })
            .map(|op| op.kind().to_string())
            .collect()
    };
    let actions = graph_keys_ui(
        ui,
        "geometry-nodes-keys",
        &mut state.keys,
        &GraphRows {
            len: ids.len(),
            name: &name,
            selected: state
                .selected
                .and_then(|id| ids.iter().position(|item| *item == id)),
            kinds: &kinds,
            named_outputs: false,
            read_only: false,
            input_pins: true,
            deletable: true,
            heading: "Nodes",
            noun: "node",
        },
    );
    state.anchor = graph_kit::canvas::anchor_of(&state.keys, &ids);
    if fresh {
        for action in actions {
            if let Err(error) = keyboard_action(state, graph, &ids, action) {
                state.message = error;
            }
        }
    }
}
fn edit_value(ui: &mut egui::Ui, value: &mut Value) -> bool {
    match value {
        Value::Bool(v) => ui.checkbox(v, "").changed(),
        Value::Number(n) => {
            if let Some(mut v) = n.as_i64() {
                let changed = ui.add(egui::DragValue::new(&mut v)).changed();
                if changed {
                    *n = v.into();
                }
                changed
            } else if let Some(mut v) = n.as_u64() {
                let changed = ui.add(egui::DragValue::new(&mut v)).changed();
                if changed {
                    *n = v.into();
                }
                changed
            } else {
                let mut v = n.as_f64().unwrap_or(0.0);
                let changed = ui.add(egui::DragValue::new(&mut v).speed(0.01)).changed();
                if changed && let Some(next) = serde_json::Number::from_f64(v) {
                    *n = next;
                }
                changed
            }
        }
        Value::String(v) => {
            let edit = crate::controls::floor_text_line(ui, v);
            ui.add(edit).changed()
        }
        Value::Array(values) => {
            let mut changed = false;
            ui.horizontal_wrapped(|ui| {
                for value in values.iter_mut() {
                    changed |= edit_value(ui, value);
                }
            });
            if values.is_empty() {
                ui.weak(tr!(
                    "ed-geometry-nodes-selection-all",
                    "Empty selection means all faces"
                ));
            }
            changed
        }
        _ => false,
    }
}
fn preview(ui: &mut egui::Ui, state: &GeometryNodesEditor) {
    let Some(result) = &state.result else {
        return;
    };
    ui.label(tr!(
        "ed-geometry-nodes-eval-summary",
        "{ $executed } executed, { $cached } cached · { $hash }",
        executed = result.executed.len(),
        cached = result.cached.len(),
        hash = &result.hash[..12]
    ));
    let Some(mesh) = result.mesh() else {
        return;
    };
    ui.label(tr!(
        "ed-geometry-nodes-mesh-counts",
        "{ $vertices } vertices · { $triangles } triangles",
        vertices = mesh.positions.len(),
        triangles = mesh.triangles.len()
    ));
    egui::CollapsingHeader::new(tr!("ed-geometry-nodes-preview", "Wireframe preview"))
        .default_open(true)
        .show(ui, |ui| {
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width().max(80.0), 160.0),
                egui::Sense::hover(),
            );
            let project = |p: [f32; 3]| {
                [
                    f64::from(p[0]) - f64::from(p[1]) * 0.5,
                    -f64::from(p[2]) + f64::from(p[1]) * 0.5,
                ]
            };
            let projected: Vec<_> = mesh
                .triangles
                .iter()
                .take(2000)
                .map(|tri| tri.map(|index| project(mesh.positions[index as usize])))
                .collect();
            let mut lo = [f64::INFINITY; 2];
            let mut hi = [f64::NEG_INFINITY; 2];
            for p in projected.iter().flatten() {
                for k in 0..2 {
                    lo[k] = lo[k].min(p[k]);
                    hi[k] = hi[k].max(p[k]);
                }
            }
            let scale = (f64::from(rect.width() - 12.0) / (hi[0] - lo[0]).max(0.001))
                .min(f64::from(rect.height() - 12.0) / (hi[1] - lo[1]).max(0.001));
            let point = |p: [f64; 2]| {
                rect.center()
                    + egui::vec2(
                        ((p[0] - (lo[0] + hi[0]) * 0.5) * scale) as f32,
                        ((p[1] - (lo[1] + hi[1]) * 0.5) * scale) as f32,
                    )
            };
            let painter = ui.painter_at(rect);
            let stroke = egui::Stroke::new(0.7, ui.visuals().text_color());
            for tri in projected {
                for k in 0..3 {
                    painter.line_segment([point(tri[k]), point(tri[(k + 1) % 3])], stroke);
                }
            }
            if mesh.triangles.len() > 2000 {
                ui.weak(tr!(
                    "ed-geometry-nodes-preview-limit",
                    "Preview shows the first 2,000 triangles; evaluation includes all geometry."
                ));
            }
        });
}

/// Draw the geometry-node editor with typed graph_kit sockets and shared undoable mutations.
pub fn panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::trace_span!("editor.geometry_nodes").entered();
    let mut state = world.remove_resource::<PanelState>().unwrap_or_default();
    let mut graph = world
        .get_resource::<GeometryNodesEditor>()
        .and_then(|s| s.document.clone());
    let revision = world
        .get_resource::<GeometryNodesEditor>()
        .map_or(0, |s| s.revision);
    let fresh = state.applied_frame != Some(ui.ctx().cumulative_frame_nr());
    let mut run = false;
    let mut load = false;
    let mut save = false;
    let mut parameters_changed = false;
    ui.horizontal(|ui| {
        if ui.button(tr!("ed-geometry-nodes-new", "New graph")).clicked() && fresh {
            graph = Some(Graph::default());
            state.revision = None;
        }
        if ui
            .button(tr!("ed-geometry-nodes-sample", "Scattered rocks sample"))
            .clicked()
            && fresh
        {
            graph = Some(Graph::scattered_rocks());
            state.revision = None;
        }
        run = ui.button(tr!("ed-geometry-nodes-evaluate", "Evaluate")).clicked() && fresh;
    });
    ui.horizontal(|ui| {
        let edit = crate::controls::floor_text_line(ui, &mut state.path);
        ui.add(edit);
        load = ui.button(tr!("ed-geometry-nodes-load", "Load")).clicked() && fresh;
        save = ui.button(tr!("ed-geometry-nodes-save", "Save")).clicked() && fresh;
    });
    if let Some(doc) = graph.as_mut() {
        if state.revision != Some(revision) {
            rebuild(&mut state, doc);
            state.revision = Some(revision);
            state.parameter_json = None;
        }
        ui.horizontal(|ui| {
            ui.label(tr!("ed-geometry-nodes-search", "Find node"));
            let edit = crate::controls::floor_text_line(ui, &mut state.search);
            ui.add(edit);
            ui.menu_button(tr!("ed-geometry-nodes-add", "Add node"), |ui| {
                for op in NodeOp::catalog()
                    .into_iter()
                    .filter(|op| graph_kit::search::fuzzy_score(&state.search, op.kind()).is_some())
                {
                    if ui.button(op.kind()).clicked() && fresh {
                        match doc.add(op, [100.0, 100.0]) {
                            Ok(id) => {
                                state.selected = Some(id);
                                state.revision = None;
                            }
                            Err(e) => state.message = e.to_string(),
                        }
                        ui.close();
                    }
                }
            });
        });
        if let Some(id) = state.selected
            && let Some(node) = doc.nodes.get(&id)
        {
            let mut raw = serde_json::to_value(&node.op).unwrap_or(Value::Null);
            let mut changed = false;
            egui::CollapsingHeader::new(format!("{} #{id}", node.op.kind()))
                .default_open(true)
                .show(ui, |ui| {
                    if let Some(fields) = raw.as_object_mut() {
                        for (name, value) in fields.iter_mut().filter(|(name, _)| name.as_str() != "kind") {
                            ui.horizontal(|ui| {
                                ui.label(name);
                                changed |= edit_value(ui, value);
                            });
                        }
                    }
                    if state.parameter_json.as_ref().is_none_or(|(node, _)| *node != id) {
                        state.parameter_json =
                            Some((id, serde_json::to_string_pretty(&raw).unwrap_or_default()));
                    }
                    if let Some((_, draft)) = state.parameter_json.as_mut() {
                        ui.collapsing(
                            tr!("ed-geometry-nodes-parameters-json", "Parameters JSON"),
                            |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(draft)
                                        .desired_rows(5)
                                        .char_limit(65_536),
                                );
                                if ui
                                    .button(tr!("ed-geometry-nodes-apply-parameters", "Apply parameters"))
                                    .clicked()
                                    && fresh
                                {
                                    match serde_json::from_str::<Value>(draft) {
                                        Ok(next) if next.get("kind") == raw.get("kind") => {
                                            raw = next;
                                            changed = true;
                                        }
                                        Ok(_) => state.message = "The node kind cannot change".into(),
                                        Err(e) => state.message = e.to_string(),
                                    }
                                }
                            },
                        );
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .button(tr!("ed-geometry-nodes-use-output", "Use as output"))
                            .clicked()
                            && fresh
                        {
                            doc.output = id;
                        }
                        if ui
                            .button(tr!("ed-geometry-nodes-remove", "Remove node"))
                            .clicked()
                            && fresh
                        {
                            doc.nodes.remove(&id);
                            for node in doc.nodes.values_mut() {
                                node.inputs.retain(|_, source| *source != id);
                            }
                            if doc.output == id {
                                doc.output = doc.nodes.last_key_value().map_or(0, |(&id, _)| id);
                            }
                            state.selected = None;
                            state.revision = None;
                        }
                    });
                });
            if changed && fresh {
                match serde_json::from_value::<NodeOp>(raw) {
                    Ok(op) => {
                        if let Some(node) = doc.nodes.get_mut(&id) {
                            node.op = op;
                            parameters_changed = true;
                        }
                    }
                    Err(e) => state.message = e.to_string(),
                }
            }
        }
        keyboard_ui(ui, &mut state, doc, fresh);
        let before_canvas = (!fresh).then(|| doc.clone());
        let canvas_height = (ui.available_height() - 245.0).max(180.0);
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), canvas_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                graph_kit::canvas::show(
                    ui,
                    &SnarlWidget::new().id_salt(("geometry-nodes-canvas", state.keys.frame_epoch)),
                    &mut state.snarl,
                    &mut Viewer {
                        graph: doc,
                        selected: &mut state.selected,
                        message: &mut state.message,
                    },
                    state.keys.frame.take(),
                    "Geometry node graph",
                );
            },
        );
        if fresh && !ui.input(|i| i.pointer.any_down()) {
            for (_, pos, id) in state.snarl.nodes_pos_ids() {
                if let Some(node) = doc.nodes.get_mut(id) {
                    node.position = [pos.x, pos.y];
                }
            }
        }
        if let Some(previous) = before_canvas {
            *doc = previous;
        }
    }
    if fresh {
        if let Some(graph) = graph
            && (parameters_changed
                || world
                    .get_resource::<GeometryNodesEditor>()
                    .and_then(|state| state.document.as_ref())
                    != Some(&graph))
            && let Err(e) = replace(world, graph)
        {
            state.message = e.to_string();
            state.revision = None;
        }
        if run {
            match evaluate(world) {
                Ok(_) => state.message.clear(),
                Err(e) => state.message = e.to_string(),
            }
        }
        for (enabled, method) in [(load, "geonodes.load"), (save, "geonodes.save")] {
            if enabled
                && let Some((_, handler)) = super::methods()
                    .into_iter()
                    .find(|(schema, _)| schema.name == method)
            {
                match handler(world, &serde_json::json!({"path":state.path})) {
                    Ok(_) => state.message.clear(),
                    Err(e) => state.message = e.message,
                }
            }
        }
        state.applied_frame = Some(ui.ctx().cumulative_frame_nr());
    }
    if !state.message.is_empty() {
        ui.colored_label(ui.visuals().error_fg_color, &state.message);
    }
    if let Some(editor) = world.get_resource::<GeometryNodesEditor>() {
        preview(ui, editor);
    }
    world.insert_resource(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas_keys::{ConnectForm, GraphAction};

    #[test]
    fn keyboard_edits_use_typed_connections_and_keep_rejections_atomic() {
        let mut graph = Graph::default();
        let cube = graph
            .add(NodeOp::Cube { size: [1.0; 3] }, [0.0; 2])
            .expect("cube");
        let output = graph.add(NodeOp::Output, [100.0; 2]).expect("output");
        let mut state = PanelState::default();
        rebuild(&mut state, &graph);
        keyboard_action(&mut state, &mut graph, &[cube, output], GraphAction::Activate(0)).expect("select");
        assert_eq!(state.selected, Some(cube));
        assert!(state.keys.frame.is_some());
        keyboard_action(
            &mut state,
            &mut graph,
            &[cube, output],
            GraphAction::Nudge(0, [16.0, -16.0]),
        )
        .expect("move");
        assert_eq!(graph.nodes[&cube].position, [16.0, -16.0]);
        keyboard_action(
            &mut state,
            &mut graph,
            &[cube, output],
            GraphAction::Connect(
                0,
                ConnectForm {
                    target: output.to_string(),
                    input: "mesh".into(),
                    ..Default::default()
                },
            ),
        )
        .expect("connect");
        assert_eq!(graph.nodes[&output].inputs["mesh"], cube);
        let before = graph.clone();
        assert!(
            keyboard_action(
                &mut state,
                &mut graph,
                &[cube, output],
                GraphAction::Connect(
                    0,
                    ConnectForm {
                        target: output.to_string(),
                        input: "missing".into(),
                        ..Default::default()
                    }
                )
            )
            .is_err()
        );
        assert_eq!(graph, before);
        keyboard_action(
            &mut state,
            &mut graph,
            &[cube, output],
            GraphAction::AddAfter(0, "transform".into()),
        )
        .expect("add");
        assert_eq!(graph.nodes[&3].inputs["mesh"], cube);
        keyboard_action(&mut state, &mut graph, &[cube, output], GraphAction::Delete(0)).expect("delete");
        assert!(!graph.nodes.contains_key(&cube));
        assert!(graph.nodes[&output].inputs.is_empty());
    }
}
