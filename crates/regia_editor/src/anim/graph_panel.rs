// SPDX-License-Identifier: MPL-2.0
//! The Anim Graph panel: toolbar (new/open/save, undo/redo, preview rig), parameter list with
//! preview controls, the blend-tree canvas (egui-snarl) or a state machine's canvas, the
//! selected item's inspector, and the live preview with PIE highlighting.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use egui_snarl::ui::{PinInfo, SnarlStyle, SnarlViewer, SnarlWidget};
use egui_snarl::{InPin, InPinId, OutPin, OutPinId, Snarl};
use regia_animation::debug::{NodeDebug, NodeDebugState};
use regia_animation::params::ParamValue;
use regia_core::math::{Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_render::RenderDevice;

use crate::graph_kit::layout::{CanvasLayout, CommentFrame};
use crate::graph_kit::overlay::{self, LayoutDrag, LayoutEvent, PinKey, RecordedPin, SharedPins};
use crate::graph_kit::{badges, clipboard as clip, frames, preview as slot, search, tabs};
use clip::Editor as _;

use super::canvas_layout::CanvasWire;
use super::model::{GraphModel, NodeId, NodeKind, Scope};
use super::preview_mesh::{self, MeshSource, View};
use super::sm_canvas::{MachineActivity, machine_canvas};
use super::{AnimEditor, AnimUi, PendingEdit, PreviewRig, apply_pending};

/// A node on the blend-tree canvas: a model node, or the scope's output sink.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CanvasNode {
    /// A model node.
    Node(NodeId),
    /// The scope's output.
    Output,
}

/// A non-document action requested by the panel (applied after drawing).
#[derive(Clone, Debug)]
pub enum PanelAction {
    /// Undo through the shared stack.
    Undo,
    /// Redo through the shared stack.
    Redo,
    /// Start a new graph.
    New,
    /// Open a graph file.
    Open(String),
    /// Save (to the open path, or to the given path).
    Save(Option<String>),
    /// Preview the built-in demo rig.
    DemoRig,
    /// Preview the selected entity's rig.
    SelectedRig,
    /// Preview a glTF file's rig.
    GltfRig(String),
    /// Save the rig's `.animedit.ron`.
    SaveEdits(Option<String>),
}

/// Resolves a user path: absolute as given, otherwise under the project's `assets/`.
#[must_use]
pub fn resolve_path(world: &World, path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.is_absolute() {
        return p;
    }
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone());
    match root {
        Some(root) => {
            let rel = path.strip_prefix("assets/").unwrap_or(path);
            root.join("assets").join(rel)
        }
        None => p,
    }
}

/// [`resolve_path`] for a path from an agent request (ADR-1816, ADR-7388): an absolute path must lie under
/// the project or the temp dir, a relative one under the project's `assets/` (the working directory
/// with no project open); `..` and symlinks leading out are `path_outside_project`.
///
/// # Errors
/// `path_outside_project`.
pub fn agent_path(world: &World, key: &str, path: &str) -> Result<PathBuf, regia_agent::protocol::RpcError> {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone());
    match root {
        Some(root) if !std::path::Path::new(path).is_absolute() => {
            let rel = path.strip_prefix("assets/").unwrap_or(path);
            regia_agent::req_path::project_path_in(&root, key, &format!("assets/{rel}"))
        }
        _ => crate::agent_ext::document_request_path(world, key, path),
    }
}

/// The selected entity's preview rig (`SkinnedMesh` + graph `Animator` clips), if any.
#[must_use]
pub fn entity_rig(world: &World, entity: Entity) -> Option<PreviewRig> {
    let binding = world.get::<regia_animation::SkinnedMesh>(entity)?;
    let clips = match world.get::<regia_animation::Animator>(entity).map(|a| &a.source) {
        Some(regia_animation::AnimatorSource::Graph { clips, .. }) => {
            clips.names().filter_map(|n| clips.get(n).cloned()).collect()
        }
        Some(regia_animation::AnimatorSource::SingleClip { clip, .. }) => vec![clip.clone()],
        None => Vec::new(),
    };
    Some(PreviewRig {
        name: crate::outliner::display_name(world, entity),
        source: super::RigSource::Entity(entity.to_bits()),
        skeleton: binding.skeleton.clone(),
        clips,
    })
}

/// Applies a [`PanelAction`]; failures land in the toast.
pub fn perform(world: &mut World, action: PanelAction) {
    let result: Result<(), String> = match action {
        PanelAction::Undo => {
            crate::command::step_panel(
                world,
                crate::shell::Panel::AnimGraph,
                crate::command::HistoryDirection::Undo,
            );
            Ok(())
        }
        PanelAction::Redo => {
            crate::command::step_panel(
                world,
                crate::shell::Panel::AnimGraph,
                crate::command::HistoryDirection::Redo,
            );
            Ok(())
        }
        PanelAction::New => {
            world.resource_mut::<AnimEditor>().new_graph(None);
            Ok(())
        }
        PanelAction::Open(path) => {
            let full = resolve_path(world, &path);
            world.resource_mut::<AnimEditor>().open_graph(&full)
        }
        PanelAction::Save(path) => {
            let full = path.map(|p| resolve_path(world, &p));
            world
                .resource_mut::<AnimEditor>()
                .save_graph(full.as_deref())
                .map(|_| ())
        }
        PanelAction::DemoRig => world
            .resource_mut::<AnimEditor>()
            .set_rig(PreviewRig::demo(), None),
        PanelAction::SelectedRig => {
            let entity = world
                .get_resource::<crate::selection::Selection>()
                .and_then(crate::selection::Selection::primary);
            match entity.and_then(|e| entity_rig(world, e)) {
                Some(rig) => world.resource_mut::<AnimEditor>().set_rig(rig, None),
                None => Err("the selection has no SkinnedMesh".into()),
            }
        }
        PanelAction::GltfRig(path) => {
            let full = resolve_path(world, &path);
            PreviewRig::from_gltf(&full).and_then(|rig| world.resource_mut::<AnimEditor>().set_rig(rig, None))
        }
        PanelAction::SaveEdits(path) => {
            let full = path.map(|p| resolve_path(world, &p));
            world
                .resource_mut::<AnimEditor>()
                .save_edits(full.as_deref())
                .map(|_| ())
        }
    };
    if let Err(err) = result {
        world.resource_mut::<AnimEditor>().toast = err;
    }
}

/// The debug state per model node: PIE's snapshot when PIE runs this graph, else the preview's.
#[must_use]
pub fn node_debug(editor: &AnimEditor) -> BTreeMap<NodeId, NodeDebug> {
    let debug = editor
        .pie_debug
        .as_ref()
        .map(|p| &p.debug)
        .or(editor.preview.debug.as_ref());
    let Some(debug) = debug else {
        return BTreeMap::new();
    };
    let by_path: HashMap<&str, &NodeDebug> = debug.nodes.iter().map(|n| (n.path.as_str(), n)).collect();
    editor
        .preview
        .paths
        .iter()
        .filter_map(|(id, path)| by_path.get(path.as_str()).map(|d| (*id, (*d).clone())))
        .collect()
}

/// A machine's live state from the debug map.
#[must_use]
pub fn machine_activity(debug: &BTreeMap<NodeId, NodeDebug>, machine: NodeId) -> MachineActivity {
    match debug.get(&machine).map(|d| &d.state) {
        Some(NodeDebugState::StateMachine {
            current, transition, ..
        }) => MachineActivity {
            current: Some(current.clone()),
            transition: transition.clone(),
        },
        _ => MachineActivity::default(),
    }
}

/// One-line summary of a node for its canvas body.
#[must_use]
pub fn node_summary(kind: &NodeKind) -> String {
    match kind {
        NodeKind::Clip(c) => format!(
            "{}{} ×{:.2}{}",
            if c.clip.is_empty() { "(no clip)" } else { &c.clip },
            if c.looping { " ⟳" } else { "" },
            c.speed,
            c.sync_group
                .as_ref()
                .map(|g| format!(" [{g}]"))
                .unwrap_or_default()
        ),
        NodeKind::BlendSpace1D(b) => format!("{} · {} samples", b.space.param, b.space.samples.len()),
        NodeKind::BlendSpace2D(b) => format!(
            "{} × {} · {} samples",
            b.space.param_x,
            b.space.param_y,
            b.space.samples.len()
        ),
        NodeKind::StateMachine(m) => {
            format!("{} states · {} transitions", m.states.len(), m.transitions.len())
        }
        NodeKind::Blend { alpha_param } => format!("α = {alpha_param}"),
        NodeKind::Additive { weight_param } => format!("w = {weight_param}"),
        NodeKind::Layer { layers } => format!("{} layer(s)", layers.len()),
        NodeKind::TwoBoneIK(ik) => format!("{} -> {}", ik.chain[0], ik.chain[2]),
        NodeKind::LookAt(l) => format!("aim {}", l.joint),
        NodeKind::RootMotion { mode } => format!("{mode:?}"),
        NodeKind::Slot { name, .. } => format!("slot {name}"),
        NodeKind::ChainIK(c) => format!("{} -> {} · {:?}", c.root, c.tip, c.solver),
        NodeKind::BodyAim(a) => format!("{} joint(s) aim {}", a.joints.len(), a.aim_joint),
        NodeKind::StrideWarp(w) => format!("{:?} by {}", w.settings.mode, w.ground_speed_param),
        NodeKind::OrientationWarp(w) => format!("{} to {}", w.pelvis, w.heading_param),
        NodeKind::FullBodyIk(f) => format!("{} effector(s) · {:?}", f.effectors.len(), f.solver),
        NodeKind::HandGrip(h) => format!("{} on {}", h.hand[2], h.attach),
    }
}

/// Human title of a kind label.
#[must_use]
pub fn kind_title(label: &str) -> &'static str {
    match label {
        "clip" => "Clip",
        "blend_space_1d" => "Blend Space 1D",
        "blend_space_2d" => "Blend Space 2D",
        "state_machine" => "State Machine",
        "blend" => "Blend",
        "additive" => "Additive",
        "layer" => "Layers",
        "two_bone_ik" => "Two-Bone IK",
        "look_at" => "Look At",
        "root_motion" => "Root Motion",
        "slot" => "Montage Slot",
        "chain_ik" => "Chain IK",
        "body_aim" => "Body Aim",
        "stride_warp" => "Stride Warp",
        "orientation_warp" => "Orientation Warp",
        "full_body_ik" => "Full-Body IK",
        "hand_grip" => "Hand Grip",
        _ => "Node",
    }
}

/// The node kinds the canvas graph menu and the Nodes list's add palette offer for `query`, best
/// fuzzy match first ([`search::rank`] over each kind's title and its saved label).
#[must_use]
pub fn menu_hits(query: &str) -> Vec<&'static str> {
    search::rank(
        NodeKind::LABELS,
        query,
        |_| true,
        |label| vec![kind_title(label).to_string(), label.replace('_', " ")],
    )
}

/// The size a node is taken to have when a frame is fitted around it from the Frames list
/// (canvas points): the canvas's typical pose node.
pub const FRAMED_NODE_SIZE: egui::Vec2 = egui::vec2(180.0, 90.0);

/// The wires of `scope` that have reroute points in `layout` and still exist: the canvas draws
/// them through their points instead of leaving them to snarl.
#[must_use]
pub(crate) fn rerouted_wires(
    model: &GraphModel,
    scope: &Scope,
    layout: Option<&CanvasLayout<CanvasWire>>,
) -> BTreeSet<CanvasWire> {
    layout
        .into_iter()
        .flat_map(CanvasLayout::reroutes)
        .filter(|(wire, points)| !points.is_empty() && wire.exists(model, scope))
        .map(|(wire, _)| wire.clone())
        .collect()
}

/// The wires leaving `child` on the canvas of `scope`: into each parent input it feeds, and into
/// the output when it is the scope's output.
#[must_use]
pub(crate) fn wires_from(model: &GraphModel, scope: &Scope, child: NodeId) -> Vec<CanvasWire> {
    let mut wires: Vec<CanvasWire> = model
        .nodes_in(scope)
        .flat_map(|(parent, node)| {
            let names = node.kind.input_names();
            node.inputs
                .iter()
                .enumerate()
                .filter(|(_, c)| **c == Some(child))
                .filter_map(|(slot, _)| names.get(slot).cloned())
                .map(move |input| CanvasWire {
                    child,
                    parent: Some(parent),
                    input: Some(input),
                })
                .collect::<Vec<_>>()
        })
        .collect();
    if model.scope_output(scope) == Some(child) {
        wires.push(CanvasWire {
            child,
            parent: None,
            input: None,
        });
    }
    wires
}

/// Builds the canvas for `scope` from the model.
#[must_use]
pub fn build_snarl(model: &GraphModel, scope: &Scope, output_pos: Option<[f32; 2]>) -> Snarl<CanvasNode> {
    build_snarl_rerouted(model, scope, output_pos, &BTreeSet::new())
}

/// [`build_snarl`] without the wires in `rerouted`: the canvas draws those through their reroute
/// points (egui-snarl has no wire hook, ADR-9970).
#[must_use]
pub(crate) fn build_snarl_rerouted(
    model: &GraphModel,
    scope: &Scope,
    output_pos: Option<[f32; 2]>,
    rerouted: &BTreeSet<CanvasWire>,
) -> Snarl<CanvasNode> {
    let mut snarl = Snarl::new();
    let mut ids = HashMap::new();
    let mut max_x = f32::MIN;
    for (id, node) in model.nodes_in(scope) {
        max_x = max_x.max(node.pos[0]);
        ids.insert(
            id,
            snarl.insert_node(egui::pos2(node.pos[0], node.pos[1]), CanvasNode::Node(id)),
        );
    }
    let out_pos = output_pos.unwrap_or([if max_x == f32::MIN { 300.0 } else { max_x + 460.0 }, 0.0]);
    let out = snarl.insert_node(egui::pos2(out_pos[0], out_pos[1]), CanvasNode::Output);
    for (id, node) in model.nodes_in(scope) {
        let names = node.kind.input_names();
        for (slot, child) in node.inputs.iter().enumerate() {
            let skipped = child.zip(names.get(slot)).is_some_and(|(child, input)| {
                rerouted.contains(&CanvasWire {
                    child,
                    parent: Some(id),
                    input: Some(input.clone()),
                })
            });
            if skipped {
                continue;
            }
            if let (Some(child), Some(parent)) = (child.and_then(|c| ids.get(&c)), ids.get(&id)) {
                snarl.connect(
                    OutPinId {
                        node: *child,
                        output: 0,
                    },
                    InPinId {
                        node: *parent,
                        input: slot,
                    },
                );
            }
        }
    }
    if let Some(child) = model.scope_output(scope)
        && let Some(o) = ids.get(&child)
        && !rerouted.contains(&CanvasWire {
            child,
            parent: None,
            input: None,
        })
    {
        snarl.connect(OutPinId { node: *o, output: 0 }, InPinId { node: out, input: 0 });
    }
    snarl
}

struct Viewer<'a> {
    model: &'a GraphModel,
    scope: Scope,
    pending: &'a mut Vec<PendingEdit>,
    debug: &'a BTreeMap<NodeId, NodeDebug>,
    selected: &'a mut Option<NodeId>,
    picked: &'a mut BTreeSet<NodeId>,
    clipboard: &'a mut Option<clip::Action>,
    transform: egui::emath::TSTransform,
    open_machine: &'a mut Option<NodeId>,
    accents: crate::theme::AccentTokens,
    /// The node whose Nodes list row has the keyboard focus: it draws the focus ring.
    focused: Option<NodeId>,
    /// The theme's focus color.
    focus: egui::Color32,
    /// SpaceMouse View2D motion for this frame's canvas pass.
    spacemouse: Option<crate::spacemouse_panes::CanvasMotion>,
    /// Where snarl drew each pin this frame (rerouted wires are drawn between them).
    pins: SharedPins,
    /// The canvas's frames and reroute points (view state, edited in place).
    layout: &'a mut CanvasLayout<CanvasWire>,
    /// The frame or point grip held.
    drag: &'a mut Option<LayoutDrag<CanvasWire>>,
    /// What the grips did this frame.
    events: Vec<LayoutEvent>,
    /// The shape slot reserved behind the nodes for the rerouted wires.
    wire_slot: Option<(egui::Painter, egui::layers::ShapeIdx)>,
    /// The graph menu's search text.
    menu_query: &'a mut String,
    /// The frame whose title is being edited (drawn without its title).
    editing_frame: Option<u32>,
    /// Why the preview cannot show the graph (shown in the selected node's preview slot).
    preview_error: Option<&'a str>,
    /// The theme colors the canvas draws with.
    tokens: std::sync::Arc<crate::theme::ThemeTokens>,
}

impl Viewer<'_> {
    fn kind(&self, node: &CanvasNode) -> Option<&NodeKind> {
        match node {
            CanvasNode::Node(id) => self.model.nodes.get(id).map(|n| &n.kind),
            CanvasNode::Output => None,
        }
    }

    fn wire_edit(&mut self, child: NodeId, target: CanvasNode, slot: usize, connect: bool) {
        let scope = self.scope.clone();
        match target {
            CanvasNode::Node(parent) => {
                let slot = slot.to_string();
                if connect {
                    self.pending.push(PendingEdit::new("connect", None, move |d| {
                        d.graph.connect(child, parent, &slot)
                    }));
                } else {
                    self.pending.push(PendingEdit::new("disconnect", None, move |d| {
                        d.graph.disconnect(parent, &slot)
                    }));
                }
            }
            CanvasNode::Output => {
                let node = connect.then_some(child);
                self.pending.push(PendingEdit::new("set output", None, move |d| {
                    d.graph.set_output(&scope, node)
                }));
            }
        }
    }
}

impl SnarlViewer<CanvasNode> for Viewer<'_> {
    fn title(&mut self, node: &CanvasNode) -> String {
        match self.kind(node) {
            Some(kind) => kind_title(kind.label()).to_string(),
            None => "Output".into(),
        }
    }

    fn show_header(
        &mut self,
        node: egui_snarl::NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<CanvasNode>,
    ) {
        let Some(value) = snarl.get_node(node).copied() else {
            return;
        };
        let title = self.title(&value);
        match value {
            CanvasNode::Node(id) => {
                let response = ui.selectable_label(
                    *self.selected == Some(id) || self.picked.contains(&id),
                    format!("{title}  #{id}"),
                );
                let unwired = self
                    .model
                    .nodes
                    .get(&id)
                    .map_or(0, |n| n.inputs.iter().filter(|c| c.is_none()).count());
                badges::count_badge(
                    ui,
                    badges::Severity::Warning,
                    unwired,
                    &tr!(
                        "ed-anim-unwired-inputs",
                        "{ $count } inputs not connected",
                        count = unwired
                    ),
                );
                if response.clicked() {
                    if ui.input(|input| input.modifiers.shift) {
                        *self.picked = clip::choose(self.picked, self.selected.as_ref());
                        clip::toggle(self.picked, id);
                        *self.selected = self.picked.first().copied();
                    } else {
                        self.picked.clear();
                        *self.selected = Some(id);
                    }
                }
                if response.double_clicked() && matches!(self.kind(&value), Some(NodeKind::StateMachine(_))) {
                    *self.open_machine = Some(id);
                }
            }
            CanvasNode::Output => {
                ui.strong(title);
            }
        }
    }

    fn current_transform(
        &mut self,
        to_global: &mut egui::emath::TSTransform,
        _snarl: &mut Snarl<CanvasNode>,
    ) {
        if let Some(motion) = self.spacemouse.take() {
            motion.apply_transform(to_global);
        }
        self.transform = *to_global;
    }

    fn inputs(&mut self, node: &CanvasNode) -> usize {
        match self.kind(node) {
            Some(kind) => kind.input_names().len(),
            None => 1,
        }
    }

    fn outputs(&mut self, node: &CanvasNode) -> usize {
        usize::from(matches!(node, CanvasNode::Node(_)))
    }

    fn show_input(
        &mut self,
        pin: &InPin,
        ui: &mut egui::Ui,
        snarl: &mut Snarl<CanvasNode>,
    ) -> impl egui_snarl::ui::SnarlPin + 'static {
        let target = snarl.get_node(pin.id.node).copied();
        let name = match target.as_ref().and_then(|n| self.kind(n)) {
            Some(kind) => kind.input_names().get(pin.id.input).cloned().unwrap_or_default(),
            None => tr!("ed-anim-pose", "pose"),
        };
        ui.label(name);
        // A rerouted input has no snarl wire: the model says whether it is connected.
        let wired = match target {
            Some(CanvasNode::Node(id)) => self
                .model
                .nodes
                .get(&id)
                .and_then(|n| n.inputs.get(pin.id.input))
                .is_some_and(Option::is_some),
            Some(CanvasNode::Output) => self.model.scope_output(&self.scope).is_some(),
            None => !pin.remotes.is_empty(),
        };
        let fill = if wired {
            self.tokens.accents.ok
        } else {
            self.tokens.warn
        };
        RecordedPin::new(
            PinInfo::circle().with_fill(fill),
            PinKey::In(pin.id),
            self.pins.clone(),
        )
    }

    fn show_output(
        &mut self,
        pin: &OutPin,
        ui: &mut egui::Ui,
        _snarl: &mut Snarl<CanvasNode>,
    ) -> impl egui_snarl::ui::SnarlPin + 'static {
        ui.label(tr!("ed-anim-pose", "pose"));
        RecordedPin::new(
            PinInfo::circle().with_fill(self.tokens.signal),
            PinKey::Out(pin.id),
            self.pins.clone(),
        )
    }

    fn has_body(&mut self, node: &CanvasNode) -> bool {
        matches!(node, CanvasNode::Node(_))
    }

    fn show_body(
        &mut self,
        node: egui_snarl::NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<CanvasNode>,
    ) {
        let Some(CanvasNode::Node(id)) = snarl.get_node(node).copied() else {
            return;
        };
        if let Some(kind) = self.model.nodes.get(&id).map(|n| &n.kind) {
            ui.weak(node_summary(kind));
            if matches!(kind, NodeKind::StateMachine(_))
                && ui
                    .add(crate::controls::floor_button(
                        ui,
                        tr!("ed-anim-open-states", "Open states ›"),
                    ))
                    .clicked()
            {
                *self.open_machine = Some(id);
            }
        }
        if let Some(debug) = self.debug.get(&id) {
            let bar = egui::ProgressBar::new(debug.weight.clamp(0.0, 1.0))
                .desired_width(110.0)
                .text(tr!(
                    "ed-anim-w",
                    "w { $weight }",
                    weight = format!("{:.2}", debug.weight)
                ));
            ui.add(bar);
            if let NodeDebugState::StateMachine { current, .. } = &debug.state {
                ui.colored_label(self.tokens.warn, format!("▶ {current}"));
            }
        }
        // The node the preview poses says here when the preview cannot show it.
        if *self.selected == Some(id) {
            let why = self.preview_error.map_or(slot::Slot::Empty, slot::Slot::Failed);
            slot::show(ui, why, slot::NODE_SWATCH_SIDE);
        }
    }

    fn node_frame(
        &mut self,
        default: egui::Frame,
        node: egui_snarl::NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        snarl: &Snarl<CanvasNode>,
    ) -> egui::Frame {
        let Some(CanvasNode::Node(id)) = snarl.get_node(node).copied() else {
            return default.fill(self.tokens.raised);
        };
        if self.focused == Some(id) {
            // The keyboard focus ring (FU-5): wider than the selection outline.
            default.stroke(egui::Stroke::new(
                crate::canvas_keys::FOCUS_RING_WIDTH + 1.0,
                self.focus,
            ))
        } else if *self.selected == Some(id) {
            default.stroke(egui::Stroke::new(2.0, self.accents.select))
        } else if self.debug.get(&id).is_some_and(|d| d.active) {
            default.stroke(egui::Stroke::new(2.0, self.accents.active))
        } else {
            default
        }
    }

    fn connect(&mut self, from: &OutPin, to: &InPin, snarl: &mut Snarl<CanvasNode>) {
        let (Some(CanvasNode::Node(child)), Some(target)) = (
            snarl.get_node(from.id.node).copied(),
            snarl.get_node(to.id.node).copied(),
        ) else {
            return;
        };
        self.wire_edit(child, target, to.id.input, true);
        snarl.drop_inputs(to.id);
        snarl.connect(from.id, to.id);
    }

    fn disconnect(&mut self, from: &OutPin, to: &InPin, snarl: &mut Snarl<CanvasNode>) {
        let (Some(CanvasNode::Node(child)), Some(target)) = (
            snarl.get_node(from.id.node).copied(),
            snarl.get_node(to.id.node).copied(),
        ) else {
            return;
        };
        self.wire_edit(child, target, to.id.input, false);
        snarl.disconnect(from.id, to.id);
    }

    fn drop_inputs(&mut self, pin: &InPin, snarl: &mut Snarl<CanvasNode>) {
        if let Some(target) = snarl.get_node(pin.id.node).copied()
            && !pin.remotes.is_empty()
        {
            self.wire_edit(0, target, pin.id.input, false);
        }
        snarl.drop_inputs(pin.id);
    }

    fn drop_outputs(&mut self, pin: &OutPin, snarl: &mut Snarl<CanvasNode>) {
        for remote in &pin.remotes {
            if let Some(target) = snarl.get_node(remote.node).copied() {
                self.wire_edit(0, target, remote.input, false);
            }
        }
        snarl.drop_outputs(pin.id);
    }

    fn has_graph_menu(&mut self, _pos: egui::Pos2, _snarl: &mut Snarl<CanvasNode>) -> bool {
        true
    }

    fn show_graph_menu(&mut self, pos: egui::Pos2, ui: &mut egui::Ui, snarl: &mut Snarl<CanvasNode>) {
        // `pos` is graph space. A kind with an input, placed on a drawn wire, is spliced into it.
        // A clip, blend space or state machine has no input, so it is added beside the wire.
        let under = anim_wire_under(self.model, &self.scope, &self.pins, snarl, pos);
        ui.label(tr!("ed-anim-add-node", "Add node"));
        let hint = tr!("ed-anim-search-nodes", "Search nodes");
        let empty = tr!("ed-anim-no-matching-nodes", "No matching nodes");
        let list = search::SearchList {
            hint: &hint,
            spoken: &hint,
            max_hits: NodeKind::LABELS.len(),
            max_height: 260.0,
            empty: Some(&empty),
            width: Some(180.0),
        };
        if let Some(label) = list.show(ui, self.menu_query, menu_hits, |l| kind_title(l).to_string()) {
            let scope = self.scope.clone();
            let can_splice = NodeKind::default_of(label).is_some_and(|kind| !kind.input_names().is_empty());
            if let Some((child, consumer, slot)) = under.filter(|_| can_splice) {
                self.pending.push(PendingEdit::new("splice node", None, move |d| {
                    splice_kind(&mut d.graph, label, scope, [pos.x, pos.y], child, consumer, slot).map(|_| ())
                }));
            } else {
                self.pending.push(PendingEdit::new(
                    format!("add {}", kind_title(label)),
                    None,
                    move |d| {
                        let kind =
                            NodeKind::default_of(label).ok_or_else(|| format!("unknown kind {label}"))?;
                        d.graph.add_node(kind, scope, [pos.x, pos.y]).map(|_| ())
                    },
                ));
            }
            ui.close();
        }
    }

    fn draw_background(
        &mut self,
        background: Option<&egui_snarl::ui::BackgroundPattern>,
        viewport: &egui::Rect,
        snarl_style: &SnarlStyle,
        style: &egui::Style,
        painter: &egui::Painter,
        _snarl: &Snarl<CanvasNode>,
    ) {
        if let Some(background) = background {
            background.draw(viewport, snarl_style, style, painter);
        }
        let frame_style = overlay::FrameStyle::of(painter.ctx());
        overlay::paint_frames(painter, self.layout, &frame_style, self.editing_frame);
        // Rerouted wires go here once snarl has placed the pins: above the frames, behind the
        // nodes.
        self.wire_slot = Some((painter.clone(), painter.add(egui::Shape::Noop)));
        let hint = tr!(
            "ed-anim-wire-guide-hint",
            "Drag to move; double-click adds a point after it; right-click removes it"
        );
        let (model, scope) = (self.model, &self.scope);
        self.events = overlay::layout_grips(
            overlay::GripCanvas {
                painter,
                to_global: self.transform,
                salt: egui::Id::new(("anim-canvas-layout", format!("{scope:?}"))),
                read_only: false,
                point_hint: &hint,
                point_color: frame_style.point,
            },
            self.layout,
            self.drag,
            |wire| wire.exists(model, scope),
        );
    }

    fn has_node_menu(&mut self, node: &CanvasNode) -> bool {
        matches!(node, CanvasNode::Node(_))
    }

    fn show_node_menu(
        &mut self,
        node: egui_snarl::NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<CanvasNode>,
    ) {
        let Some(CanvasNode::Node(id)) = snarl.get_node(node).copied() else {
            return;
        };
        if ui.button(tr!("ed-anim-make-output", "Make output")).clicked() {
            let scope = self.scope.clone();
            self.pending.push(PendingEdit::new("set output", None, move |d| {
                d.graph.set_output(&scope, Some(id))
            }));
            ui.close();
        }
        if matches!(self.kind(&CanvasNode::Node(id)), Some(NodeKind::StateMachine(_)))
            && ui.button(tr!("ed-anim-open-states-2", "Open states")).clicked()
        {
            *self.open_machine = Some(id);
            ui.close();
        }
        if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::GRAPH_DUPLICATE).clicked() {
            if !self.picked.contains(&id) {
                self.picked.clear();
                *self.selected = Some(id);
            }
            *self.clipboard = Some(clip::Action::Duplicate);
            ui.close();
        }
        if ui.button(tr!("ed-anim-delete", "Delete")).clicked() {
            self.pending.push(PendingEdit::new("delete node", None, move |d| {
                d.graph.remove_node(id)
            }));
            if *self.selected == Some(id) {
                *self.selected = None;
            }
            ui.close();
        }
    }
}

/// The canvas title chain for the current view, root first.
#[must_use]
pub fn breadcrumbs(model: &GraphModel, ui: &AnimUi) -> Vec<(String, Option<Scope>, Option<NodeId>)> {
    let mut chain = Vec::new();
    let mut scope = ui.scope.clone().unwrap_or(Scope::Root);
    let mut machine_view = ui.machine_view;
    loop {
        if let Some(machine) = machine_view {
            chain.push((format!("State Machine #{machine}"), None, Some(machine)));
            scope = model
                .node(machine)
                .map(|n| n.scope.clone())
                .unwrap_or(Scope::Root);
            machine_view = None;
            continue;
        }
        match scope.clone() {
            Scope::Root => {
                chain.push(("Root".into(), Some(Scope::Root), None));
                break;
            }
            Scope::State { machine, state } => {
                chain.push((state.clone(), Some(scope.clone()), None));
                machine_view = Some(machine);
            }
        }
        if chain.len() > 64 {
            break;
        }
    }
    chain.reverse();
    chain
}

/// Draws the Anim Graph panel against the world's [`AnimEditor`].
#[tracing::instrument(target = "regia_editor", skip_all, name = "anim_graph_panel")]
pub fn anim_graph_panel(ui: &mut egui::Ui, world: &mut World, device: Option<&RenderDevice>) {
    let _span = tracing::info_span!("anim_graph_panel").entered();
    crate::spacemouse_panes::PaneNav::publish(ui.ctx(), world);
    if !world.contains_resource::<AnimEditor>() {
        world.init_resource::<AnimEditor>();
    }
    let tab_action = tabs::toolbar::<AnimEditor>(ui, world);
    let dt = ui.input(|i| i.stable_dt).clamp(0.0, 0.1);
    let (undo, redo) = crate::command::next_in_panel(world, crate::shell::Panel::AnimGraph);
    let find_param = world.resource_mut::<AnimEditor>().ui.find_param.take();
    if let Some(name) = &find_param {
        crate::graph_usages::find_term(world, crate::graph_usages::GraphKind::Anim, "param", name);
    }
    egui::CollapsingHeader::new(tr!("ed-anim-find-usages", "Find usages"))
        .id_salt("anim-find-usages")
        .open(find_param.is_some().then_some(true))
        .show(ui, |ui| {
            crate::graph_usages::find_bar(ui, world, crate::graph_usages::GraphKind::Anim);
        });
    let mut pending = Vec::new();
    let mut actions = Vec::new();
    let clipboard = world.resource_scope(|world, mut editor: Mut<AnimEditor>| {
        let editor = &mut *editor;
        let rig = editor.rig_or_demo().clone();
        let revision = editor.revision;
        editor.preview.tick_graph(&rig, &editor.docs, revision, dt);
        draw(
            ui,
            editor,
            &rig,
            (world, device, dt),
            (undo, redo),
            &mut pending,
            &mut actions,
        )
    });
    apply_pending(world, pending);
    for action in actions {
        perform(world, action);
    }
    super::blend_tools::run_queued_drop(world);
    super::new_clip::run_queued_request(world);
    let result = if let Some(action) = tab_action {
        tabs::run::<AnimEditor>(world, action).map(|_| ())
    } else if let Some(action) = clipboard {
        clip::perform::<AnimEditor>(ui.ctx(), world, action)
    } else {
        Ok(())
    };
    if let Err(err) = result {
        world.resource_mut::<AnimEditor>().toast = err;
    }
    let editor = world.resource::<AnimEditor>();
    if editor.preview.playing || editor.ui.find_param.is_some() {
        ui.ctx().request_repaint();
    }
}

#[allow(clippy::too_many_arguments)] // the panel's disjoint borrows, passed once
fn draw(
    ui: &mut egui::Ui,
    editor: &mut AnimEditor,
    rig: &PreviewRig,
    (world, device, dt): (&mut World, Option<&RenderDevice>, f32),
    (undo, redo): (Option<String>, Option<String>),
    pending: &mut Vec<PendingEdit>,
    actions: &mut Vec<PanelAction>,
) -> Option<clip::Action> {
    toolbar(ui, editor, (undo, redo), actions);
    ui.separator();
    let debug = node_debug(editor);
    egui::Panel::left("anim-graph-side")
        .resizable(true)
        .default_size(270.0)
        .show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                parameters_ui(ui, editor, pending);
                ui.separator();
                super::graph_inspector::inspector_ui(
                    ui,
                    &editor.docs,
                    rig,
                    &mut editor.ui,
                    &mut editor.preview,
                    &debug,
                    pending,
                );
            });
        });
    egui::Panel::right("anim-graph-preview")
        .resizable(true)
        .default_size(300.0)
        .show(ui, |ui| {
            // The controls above the viewport wrap into more lines in a narrow column or a long
            // language; in a short pane they scroll instead of running past its bottom edge.
            egui::ScrollArea::vertical()
                .id_salt("anim-graph-preview-scroll")
                .show(ui, |ui| preview_ui(ui, world, editor, rig, device, dt));
        });
    egui::Panel::left("anim-graph-nodes")
        .resizable(true)
        .default_size(200.0)
        .show(ui, |ui| {
            if editor.ui.machine_view.is_some() {
                super::sm_canvas::states_ui(ui, editor, pending);
            } else {
                nodes_ui(ui, editor, pending);
                ui.separator();
                frames_ui(ui, editor);
            }
        });
    egui::CentralPanel::default()
        .show(ui, |ui| canvas_ui(ui, editor, &debug, pending))
        .inner
}

fn toolbar(
    ui: &mut egui::Ui,
    editor: &mut AnimEditor,
    (undo, redo): (Option<String>, Option<String>),
    actions: &mut Vec<PanelAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.strong(tr!("ed-anim-anim-graph", "Anim Graph"));
        match &editor.graph_path {
            Some(path) => ui.weak(path.display().to_string()),
            None => ui.weak(tr!("ed-anim-unsaved-graph", "(unsaved graph)")),
        };
        if editor.graph_dirty() {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).accents.unsaved,
                tr!("ed-anim-unsaved", "· unsaved"),
            );
        }
        ui.separator();
        if ui.button(tr!("ed-anim-new", "New")).clicked() {
            actions.push(PanelAction::New);
        }
        let path_id = egui::Id::new("anim-graph-path");
        let mut path: String = ui.data(|d| d.get_temp(path_id)).unwrap_or_default();
        ui.add(
            crate::controls::floor_singleline(ui, &mut path)
                .hint_text(tr!("ed-anim-graphs-x-animgraph-ron", "graphs/x.animgraph.ron"))
                .desired_width(170.0),
        );
        if ui.button(tr!("ed-anim-open", "Open")).clicked() && !path.is_empty() {
            actions.push(PanelAction::Open(path.clone()));
        }
        if ui.button(tr!("ed-anim-save", "Save")).clicked() {
            actions.push(PanelAction::Save((!path.is_empty()).then(|| path.clone())));
        }
        crate::diff_view::graph_file_buttons(ui, editor.graph_path.as_deref());
        ui.data_mut(|d| d.insert_temp(path_id, path));
        ui.separator();
        if ui
            .add_enabled(undo.is_some(), egui::Button::new(tr!("ed-anim-undo", "Undo")))
            .on_hover_text(undo.unwrap_or_default())
            .clicked()
        {
            actions.push(PanelAction::Undo);
        }
        if ui
            .add_enabled(redo.is_some(), egui::Button::new(tr!("ed-anim-redo", "Redo")))
            .on_hover_text(redo.unwrap_or_default())
            .clicked()
        {
            actions.push(PanelAction::Redo);
        }
        ui.separator();
        ui.label(tr!("ed-anim-rig", "Rig:"));
        // The built-in rig's name is editor text; an imported rig's name is project data.
        let rig_name = match editor.rig.as_ref() {
            Some(r) if r.source != crate::anim::RigSource::Demo => r.name.clone(),
            _ => tr!("ed-anim-demo-biped", "Demo biped"),
        };
        egui::ComboBox::from_id_salt("anim-rig")
            .selected_text(rig_name)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(false, tr!("ed-anim-demo-biped", "Demo biped"))
                    .clicked()
                {
                    actions.push(PanelAction::DemoRig);
                }
                if ui
                    .selectable_label(false, tr!("ed-anim-selected-entity", "Selected entity"))
                    .clicked()
                {
                    actions.push(PanelAction::SelectedRig);
                }
            });
        let gltf_id = egui::Id::new("anim-rig-gltf");
        let mut gltf: String = ui.data(|d| d.get_temp(gltf_id)).unwrap_or_default();
        ui.add(
            crate::controls::floor_singleline(ui, &mut gltf)
                .hint_text(tr!("ed-anim-characters-x-glb", "characters/x.glb"))
                .desired_width(130.0),
        );
        if ui.button(tr!("ed-anim-load-rig", "Load rig")).clicked() && !gltf.is_empty() {
            actions.push(PanelAction::GltfRig(gltf.clone()));
        }
        ui.data_mut(|d| d.insert_temp(gltf_id, gltf));
    });
}

/// A short label of a parameter kind.
#[must_use]
pub fn param_kind(value: &ParamValue) -> &'static str {
    match value {
        ParamValue::Float(_) => "float",
        ParamValue::Int(_) => "int",
        ParamValue::Bool(_) => "bool",
        ParamValue::Vec2(_) => "vec2",
        ParamValue::Vec3(_) => "vec3",
        ParamValue::Trigger => "trigger",
    }
}

/// The default value of a parameter kind label.
#[must_use]
pub fn param_default(kind: &str) -> Option<ParamValue> {
    Some(match kind {
        "float" => ParamValue::Float(0.0),
        "int" => ParamValue::Int(0),
        "bool" => ParamValue::Bool(false),
        "vec2" => ParamValue::Vec2(Vec2::ZERO),
        "vec3" => ParamValue::Vec3(Vec3::ZERO),
        "trigger" => ParamValue::Trigger,
        _ => return None,
    })
}

/// One parameter's value field (a focusable widget per component, a button for a trigger).
/// Returns the new value when the user changed it.
fn value_field(ui: &mut egui::Ui, name: &str, value: ParamValue) -> Option<ParamValue> {
    let named = |r: egui::Response, kind| {
        crate::a11y_audit::name(r, kind, &tr!("ed-anim-value", "{ $name } value", name = name))
    };
    match value {
        ParamValue::Float(mut v) => named(
            ui.add(egui::DragValue::new(&mut v).speed(0.05)),
            egui::WidgetType::DragValue,
        )
        .changed()
        .then_some(ParamValue::Float(v)),
        ParamValue::Int(mut v) => named(ui.add(egui::DragValue::new(&mut v)), egui::WidgetType::DragValue)
            .changed()
            .then_some(ParamValue::Int(v)),
        ParamValue::Bool(mut v) => named(ui.checkbox(&mut v, ""), egui::WidgetType::Checkbox)
            .changed()
            .then_some(ParamValue::Bool(v)),
        ParamValue::Vec2(mut v) => {
            let mut changed = false;
            for (axis, c) in [("x", &mut v.x), ("y", &mut v.y)] {
                let r = ui.add(egui::DragValue::new(c).speed(0.05));
                changed |= crate::a11y_audit::name(r, egui::WidgetType::DragValue, &format!("{name} {axis}"))
                    .changed();
            }
            changed.then_some(ParamValue::Vec2(v))
        }
        ParamValue::Vec3(mut v) => {
            let mut changed = false;
            for (axis, c) in [("x", &mut v.x), ("y", &mut v.y), ("z", &mut v.z)] {
                let r = ui.add(egui::DragValue::new(c).speed(0.05));
                changed |= crate::a11y_audit::name(r, egui::WidgetType::DragValue, &format!("{name} {axis}"))
                    .changed();
            }
            changed.then_some(ParamValue::Vec3(v))
        }
        ParamValue::Trigger => ui
            .add(crate::controls::floor_button(ui, tr!("ed-anim-fire", "fire")))
            .clicked()
            .then_some(ParamValue::Trigger),
    }
}

fn parameters_ui(ui: &mut egui::Ui, editor: &mut AnimEditor, pending: &mut Vec<PendingEdit>) {
    // The recorder (P-206) sits above the parameters it records.
    super::recorder::recorder_ui(ui, editor);
    super::new_clip::new_clip_ui(ui, editor);
    ui.separator();
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let decls = editor.docs.graph.parameters.clone();
    let pie = editor.pie_debug.as_ref().map(|p| p.debug.parameters.clone());
    // A scrubbed recording shows recorded values; a running session writes live (P-201).
    let replaying = editor.recorder.scrub().is_some();
    ui.horizontal(|ui| {
        ui.strong(tr!("ed-anim-parameters", "Parameters"));
        if pie.is_some() && !replaying {
            ui.colored_label(tokens.accents.alert, tr!("ed-anim-live", "Live"))
                .on_hover_text(tr!(
                    "ed-anim-edits-write-to-the-running",
                    "Edits write to the running animator in play. They are not saved and end when play stops."
                ));
        } else if replaying {
            ui.colored_label(tokens.accents.select, tr!("ed-anim-recorded", "Recorded"));
        }
    });
    egui::Grid::new("anim-params")
        .num_columns(5)
        .striped(true)
        .show(ui, |ui| {
            for decl in &decls {
                let name = decl.0.clone();
                ui.label(&name);
                ui.weak(param_kind(&decl.1));
                match &pie {
                    Some(pie) if replaying => {
                        let value = pie.iter().find(|p| p.0 == name).map(|p| p.1);
                        ui.monospace(value.map_or_else(|| "–".to_string(), |v| format!("{v:?}")));
                    }
                    Some(pie) => {
                        // The running animator's value; an edit is a live debug write.
                        let value = pie
                            .iter()
                            .find(|p| p.0 == name)
                            .map(|p| p.1)
                            .or_else(|| editor.live.written.get(&name).copied())
                            .unwrap_or(decl.1);
                        if let Some(v) = value_field(ui, &name, value) {
                            editor
                                .live
                                .queue_from_panel(&name, v, ui.ctx().cumulative_frame_nr());
                        }
                    }
                    None => {
                        let value = editor.preview.params.get(&name).unwrap_or(decl.1);
                        if let Some(v) = value_field(ui, &name, value) {
                            editor.preview.set_param(&name, v);
                        }
                    }
                }
                let find = crate::a11y_audit::name(
                    ui.add(crate::controls::floor_button(
                        ui,
                        tr!("ed-anim-param-uses", "Uses"),
                    )),
                    egui::WidgetType::Button,
                    &tr!(
                        "ed-anim-param-uses-name",
                        "Find usages of parameter { $name }",
                        name = name.clone()
                    ),
                );
                if find.clicked() {
                    editor.ui.find_param = Some(name.clone());
                }
                if ui
                    .add(crate::controls::floor_button(ui, "×"))
                    .on_hover_text(tr!("ed-anim-remove-declaration", "Remove declaration"))
                    .clicked()
                {
                    let n = name.clone();
                    pending.push(PendingEdit::new(
                        format!("remove parameter {n}"),
                        None,
                        move |d| {
                            if d.graph.remove_param(&n) {
                                Ok(())
                            } else {
                                Err(format!("no parameter {n}"))
                            }
                        },
                    ));
                }
                ui.end_row();
            }
        });
    ui.horizontal(|ui| {
        let name_id = egui::Id::new("anim-new-param");
        let kind_id = egui::Id::new("anim-new-param-kind");
        let mut name: String = ui.data(|d| d.get_temp(name_id)).unwrap_or_default();
        let mut kind: String = ui
            .data(|d| d.get_temp(kind_id))
            .unwrap_or_else(|| "float".to_string());
        let field = ui.add(
            crate::controls::floor_singleline(ui, &mut name)
                .hint_text(tr!("ed-anim-name-2", "name"))
                .desired_width(90.0),
        );
        crate::a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-anim-new-parameter-name", "New parameter name"),
        );
        let combo = egui::ComboBox::from_id_salt("anim-new-param-kind-combo")
            .selected_text(kind.as_str())
            .width(70.0)
            .show_ui(ui, |ui| {
                for k in ["float", "int", "bool", "vec2", "vec3", "trigger"] {
                    ui.selectable_value(&mut kind, k.to_string(), k);
                }
            });
        crate::a11y_audit::name(
            combo.response,
            egui::WidgetType::ComboBox,
            &tr!("ed-anim-new-parameter-kind", "New parameter kind"),
        );
        if ui.button(tr!("ed-anim-add", "Add")).clicked()
            && !name.is_empty()
            && let Some(value) = param_default(&kind)
        {
            let n = std::mem::take(&mut name);
            pending.push(PendingEdit::new(format!("add parameter {n}"), None, move |d| {
                d.graph.set_param(&n, value);
                Ok(())
            }));
        }
        ui.data_mut(|d| {
            d.insert_temp(name_id, name);
            d.insert_temp(kind_id, kind);
        });
    });
}

fn canvas_ui(
    ui: &mut egui::Ui,
    editor: &mut AnimEditor,
    debug: &BTreeMap<NodeId, NodeDebug>,
    pending: &mut Vec<PendingEdit>,
) -> Option<clip::Action> {
    // Breadcrumbs.
    let crumbs = breadcrumbs(&editor.docs.graph, &editor.ui);
    ui.horizontal_wrapped(|ui| {
        for (i, (label, scope, machine)) in crumbs.iter().enumerate() {
            if i > 0 {
                ui.weak("›");
            }
            if ui.link(label).clicked() {
                editor.ui.scope = scope.clone().or_else(|| {
                    machine.and_then(|m| editor.docs.graph.node(m).ok().map(|n| n.scope.clone()))
                });
                editor.ui.machine_view = *machine;
            }
        }
        if editor.ui.machine_view.is_none()
            && ui
                .button(tr!("ed-anim-frame-all", "Frame all"))
                .on_hover_text(tr!(
                    "ed-anim-frame-all-nodes-in-canvas",
                    "Fit every node on the canvas into view"
                ))
                .clicked()
        {
            editor.ui.keys.frame = None;
            editor.ui.keys.frame_epoch += 1;
        }
        // The graph's diagnostic: a badge spoken as its message, and the message beside it.
        let diagnostic = match &editor.preview.error {
            Some(err) => Some((badges::Severity::Error, err.clone())),
            None => editor
                .docs
                .graph
                .compile_validated()
                .err()
                .map(|err| (badges::Severity::Warning, err)),
        };
        if let Some((severity, message)) = diagnostic {
            let message = compile_error_text(&message);
            badges::badge(ui, severity, &message);
            compile_error_line(ui, severity.color(&crate::theme::ui_tokens(ui.ctx())), message);
        }
    });
    // A deleted machine or state falls back to the root canvas.
    if let Some(machine) = editor.ui.machine_view
        && editor.docs.graph.machine(machine).is_err()
    {
        editor.ui.machine_view = None;
    }
    if let Some(Scope::State { machine, state }) = editor.ui.scope.clone()
        && !editor
            .docs
            .graph
            .machine(machine)
            .is_ok_and(|m| m.states.iter().any(|s| s.name == state))
    {
        editor.ui.scope = Some(Scope::Root);
    }

    if let Some(machine_id) = editor.ui.machine_view {
        let machine = editor.docs.graph.machine(machine_id).ok()?.clone();
        let activity = machine_activity(debug, machine_id);
        machine_canvas(ui, machine_id, &machine, &activity, &mut editor.ui, pending);
        return None;
    }

    let mut clipboard = clip::toolbar(
        ui,
        editor.ui.selected_node.is_some(),
        true,
        editor.ui.clipboard_at,
    );
    let scope = editor.ui.scope.clone().unwrap_or(Scope::Root);
    let key = (scope.clone(), editor.revision);
    let rerouted = rerouted_wires(&editor.docs.graph, &scope, editor.ui.canvas_layout.get(&scope));
    if editor.ui.snarl_key.as_ref() != Some(&key)
        || editor.ui.snarl.is_none()
        || editor.ui.snarl_rerouted != rerouted
    {
        let was_empty = editor
            .ui
            .snarl
            .as_ref()
            .is_some_and(|s| s.node_ids().count() <= 1);
        let output_pos = output_pos_memory(ui, &scope);
        let built = build_snarl_rerouted(&editor.docs.graph, &scope, output_pos, &rerouted);
        // When a graph gains its first user nodes after an Output-only canvas was initialized,
        // re-fit the whole graph instead of keeping the zoomed-in Output view (ADR-13681).
        if was_empty && built.node_ids().count() > 1 {
            editor.ui.keys.frame = None;
            editor.ui.keys.frame_epoch += 1;
        }
        editor.ui.snarl = Some(built);
        editor.ui.snarl_key = Some(key);
        editor.ui.snarl_rerouted = rerouted;
    }
    let mut snarl = editor.ui.snarl.take()?;
    // A Find usages hit: frame the node under a fresh canvas id once this scope's canvas holds it.
    if let Some(id) = editor.ui.frame_node
        && let Some(sid) = snarl
            .node_ids()
            .find(|(_, n)| **n == CanvasNode::Node(id))
            .map(|(sid, _)| sid)
    {
        editor.ui.frame_node = None;
        editor.ui.keys.frame = Some(sid);
        editor.ui.keys.frame_epoch += 1;
    }
    let mut selected = editor.ui.selected_node;
    let mut open_machine = None;
    let pins = SharedPins::default();
    let canvas_edits = pending.len();
    let events;
    {
        let focused = editor
            .ui
            .keys
            .list
            .focused()
            .and_then(|row| scope_nodes(&editor.docs.graph, &scope).get(row).copied());
        let canvas_id = egui::Id::new("regia_editor.anim_graph_canvas");
        let spacemouse = crate::spacemouse_panes::CanvasMotion::for_graph_canvas(ui, canvas_id);
        let mut viewer = Viewer {
            model: &editor.docs.graph,
            scope: scope.clone(),
            pending,
            debug,
            selected: &mut selected,
            picked: &mut editor.ui.clipboard_selection,
            clipboard: &mut clipboard,
            transform: Default::default(),
            open_machine: &mut open_machine,
            accents: crate::theme::ui_tokens(ui.ctx()).accents,
            focused,
            focus: crate::canvas_keys::focus_color(ui.ctx()),
            spacemouse,
            pins: pins.clone(),
            layout: editor.ui.canvas_layout.entry(scope.clone()).or_default(),
            drag: &mut editor.ui.layout_drag,
            events: Vec::new(),
            wire_slot: None,
            menu_query: &mut editor.ui.menu_query,
            editing_frame: editor.ui.frame_title.as_ref().map(|(id, _)| *id),
            preview_error: editor.preview.error.as_deref(),
            tokens: crate::theme::ui_tokens(ui.ctx()),
        };
        let style = SnarlStyle {
            collapsible: Some(false),
            ..SnarlStyle::new()
        };
        // A fresh canvas id per Enter in the Nodes list (ADR-7383).
        let widget = SnarlWidget::new()
            .id_salt((
                "anim-graph-canvas",
                editor.graph_session,
                format!("{scope:?}"),
                editor.ui.keys.frame_epoch,
            ))
            .style(style);
        let framed = editor.ui.keys.frame.take();
        let name = tr!(
            "ed-anim-clipboard-anim-canvas",
            "Animation graph canvas, { $count } nodes",
            count = editor.docs.graph.nodes_in(&scope).count()
        );
        let response = crate::graph_kit::canvas::show(ui, &widget, &mut snarl, &mut viewer, framed, &name);
        draw_rerouted(&snarl, &pins, &mut viewer);
        let to_global = viewer.transform;
        events = std::mem::take(&mut viewer.events);
        drop(viewer);
        if wire_feedback(ui.ctx(), editor, &snarl, to_global, &pins, pending, canvas_edits) {
            // The canvas dropped the picked-up wires itself: rebuild it from the model.
            editor.ui.snarl_key = None;
        }
        frame_title_field(ui, editor, &scope, to_global);
        if let Some(payload) = response.dnd_release_payload::<crate::dnd::ContentDrag>()
            && crate::inspector::impls::asset_drop_verdict("*.cooked", &payload.path, payload.kind).is_ok()
        {
            let path = payload.path.clone();
            let dropped_scope = scope.clone();
            pending.push(PendingEdit::new("drop clip", None, move |d| {
                drop_graph_clip(&mut d.graph, &dropped_scope, &path)
            }));
        }
        if let Some(at) = clip::cursor(&response, to_global) {
            editor.ui.clipboard_at = at;
        }
        if framed.is_none()
            && let Some(nodes) = clip::snarl_box(
                ui,
                &widget,
                &snarl,
                |node| match node {
                    CanvasNode::Node(id) => Some(*id),
                    CanvasNode::Output => None,
                },
                &mut editor.ui.clipboard_box,
            )
        {
            editor.ui.selected_node = nodes.first().copied();
            editor.ui.clipboard_selection = nodes;
            selected = editor.ui.selected_node;
        }
        clipboard = clipboard.or_else(|| clip::shortcut(&response, editor.ui.clipboard_at));
    }
    drop_empty_layout(editor, &scope);
    layout_events(editor, &scope, &events, pending);
    // Node drags: write moved positions back as coalesced edits.
    for (sid, pos, value) in snarl.nodes_pos_ids() {
        let _ = sid;
        match *value {
            CanvasNode::Node(id) => {
                if let Ok(node) = editor.docs.graph.node(id)
                    && ((node.pos[0] - pos.x).abs() > 0.5 || (node.pos[1] - pos.y).abs() > 0.5)
                {
                    let p = [pos.x, pos.y];
                    pending.push(PendingEdit::new(
                        "move node",
                        Some(format!("move:{id}")),
                        move |d| d.graph.move_node(id, p),
                    ));
                }
            }
            CanvasNode::Output => set_output_pos_memory(ui, &scope, [pos.x, pos.y]),
        }
    }
    editor.ui.snarl = Some(snarl);
    editor.ui.selected_node = selected;
    if let Some(machine) = open_machine {
        editor.ui.clipboard_selection.clear();
        editor.ui.machine_view = Some(machine);
        editor.ui.selected_node = Some(machine);
    }
    clipboard
}

/// Adds a clip node in `scope` named from the cooked file's stem. One caller, one undo step.
///
/// # Errors
///
/// The scope does not exist.
fn drop_graph_clip(graph: &mut GraphModel, scope: &Scope, path: &str) -> Result<(), String> {
    let mut kind = NodeKind::default_of("clip").ok_or_else(|| "unknown kind clip".to_string())?;
    if let NodeKind::Clip(node) = &mut kind {
        node.clip = clip_stem(path);
    }
    graph.add_node(kind, scope.clone(), [0.0, 0.0])?;
    Ok(())
}

fn clip_stem(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    if let Some(stripped) = lower.strip_suffix(".cooked") {
        // ASCII lowercase keeps every byte offset, so the stripped length cuts `name` in place.
        name[..stripped.len()].to_string()
    } else {
        name.to_string()
    }
}

/// Inserts `label` into the wire from `child` into `consumer`'s `slot` (`Output` is the scope sink).
///
/// The new node takes `child` on its first input and drives the old consumer. Kinds with no input
/// are refused.
///
/// # Errors
///
/// Unknown kind, a kind with no input, or a wire the model refuses.
fn splice_kind(
    graph: &mut GraphModel,
    label: &str,
    scope: Scope,
    pos: [f32; 2],
    child: NodeId,
    consumer: CanvasNode,
    slot: usize,
) -> Result<NodeId, String> {
    let kind = NodeKind::default_of(label).ok_or_else(|| format!("unknown kind {label}"))?;
    let input = kind
        .input_names()
        .first()
        .cloned()
        .ok_or_else(|| format!("a {label} node has no input to take the wire"))?;
    let id = graph.add_node(kind, scope.clone(), pos)?;
    graph.connect(child, id, &input)?;
    match consumer {
        CanvasNode::Node(parent) => graph.connect(id, parent, &slot.to_string())?,
        CanvasNode::Output => graph.set_output(&scope, Some(id))?,
    }
    Ok(id)
}

/// The model wire under `at` (graph space), including wires drawn through reroute points.
fn anim_wire_under(
    model: &GraphModel,
    scope: &Scope,
    pins: &SharedPins,
    snarl: &Snarl<CanvasNode>,
    at: egui::Pos2,
) -> Option<ModelWire> {
    let recorded = overlay::lock(pins).pins();
    let wires = model_wires(model, scope, &BTreeSet::new());
    let sid = |node: CanvasNode| snarl.node_ids().find(|(_, n)| **n == node).map(|(id, _)| id);
    let rows = wires.into_iter().filter_map(|wire| {
        let (child, consumer, slot) = wire;
        let out = sid(CanvasNode::Node(child))?;
        let inp = sid(consumer)?;
        let a = crate::graph_kit::interaction::recorded_pos(
            &recorded,
            PinKey::Out(OutPinId { node: out, output: 0 }),
        )?;
        let b = crate::graph_kit::interaction::recorded_pos(
            &recorded,
            PinKey::In(InPinId {
                node: inp,
                input: slot,
            }),
        )?;
        Some((wire, a, b))
    });
    crate::graph_kit::interaction::wire_under(at, rows)
}

/// A wire of the model on the canvas: `(child, consumer, input slot)`; the consumer is a node or
/// the scope's output.
type ModelWire = (NodeId, CanvasNode, usize);

/// The model's wires on the canvas of `scope`, without the ones drawn through reroute points
/// (snarl does not hold those, so a pin pick-up must not move them).
fn model_wires(model: &GraphModel, scope: &Scope, rerouted: &BTreeSet<CanvasWire>) -> Vec<ModelWire> {
    let mut wires = Vec::new();
    for (parent, node) in model.nodes_in(scope) {
        let names = node.kind.input_names();
        for (slot, child) in node.inputs.iter().enumerate() {
            let Some(child) = *child else { continue };
            let wire = CanvasWire {
                child,
                parent: Some(parent),
                input: names.get(slot).cloned(),
            };
            if !rerouted.contains(&wire) {
                wires.push((child, CanvasNode::Node(parent), slot));
            }
        }
    }
    if let Some(child) = model.scope_output(scope)
        && !rerouted.contains(&CanvasWire {
            child,
            parent: None,
            input: None,
        })
    {
        wires.push((child, CanvasNode::Output, 0));
    }
    wires
}

/// The model wires on `pin` of the canvas `snarl`.
fn wires_on(snarl: &Snarl<CanvasNode>, wires: &[ModelWire], pin: PinKey) -> Vec<ModelWire> {
    match pin {
        PinKey::In(p) => {
            let consumer = snarl.get_node(p.node).copied();
            wires
                .iter()
                .filter(|(_, c, slot)| Some(*c) == consumer && *slot == p.input)
                .copied()
                .collect()
        }
        PinKey::Out(p) => match snarl.get_node(p.node) {
            Some(CanvasNode::Node(child)) => wires.iter().filter(|(c, ..)| c == child).copied().collect(),
            _ => Vec::new(),
        },
    }
}

/// The pins at the other end of the model wires on `pin`.
fn remotes_of(snarl: &Snarl<CanvasNode>, wires: &[ModelWire], pin: PinKey) -> Vec<PinKey> {
    let sid = |node: CanvasNode| {
        snarl
            .nodes_ids_data()
            .find(|(_, n)| n.value == node)
            .map(|(sid, _)| sid)
    };
    wires_on(snarl, wires, pin)
        .into_iter()
        .filter_map(|(child, consumer, slot)| match pin {
            PinKey::In(_) => {
                sid(CanvasNode::Node(child)).map(|node| PinKey::Out(OutPinId { node, output: 0 }))
            }
            PinKey::Out(_) => sid(consumer).map(|node| PinKey::In(InPinId { node, input: slot })),
        })
        .collect()
}

/// Whether a wire from `out` onto `inp` would connect: a trial connect on a copy of the model
/// (cycles and unknown slots are refused there).
fn anim_verdict(
    model: &GraphModel,
    snarl: &Snarl<CanvasNode>,
    out: OutPinId,
    inp: InPinId,
) -> crate::graph_kit::connect_feedback::Verdict {
    use crate::graph_kit::connect_feedback::{CYCLE, Refusal, TYPE_MISMATCH};
    let (Some(CanvasNode::Node(child)), Some(consumer)) = (
        snarl.get_node(out.node).copied(),
        snarl.get_node(inp.node).copied(),
    ) else {
        return Ok(());
    };
    let CanvasNode::Node(parent) = consumer else {
        return Ok(());
    };
    let mut trial = model.clone();
    trial
        .connect(child, parent, &inp.input.to_string())
        .map_err(|message| {
            let reason = if message.contains("cycle") {
                CYCLE
            } else {
                TYPE_MISMATCH
            };
            Refusal::new(reason, message)
        })
}

/// One edit that removes `wires` from the model (`scope`'s output for the output sink).
fn unwire_edit(label: &str, scope: &Scope, wires: Vec<ModelWire>) -> PendingEdit {
    let scope = scope.clone();
    PendingEdit::new(label, None, move |d| {
        for (_, consumer, slot) in &wires {
            match consumer {
                CanvasNode::Node(parent) => d.graph.disconnect(*parent, &slot.to_string())?,
                CanvasNode::Output => d.graph.set_output(&scope, None)?,
            }
        }
        Ok(())
    })
}

/// Live connect feedback, Alt + click break and the Command pick-up on the blend-tree canvas.
/// `canvas_edits` is where this pass's canvas edits start in `pending`. Returns whether picked-up
/// wires were released (snarl dropped them itself, so the canvas is rebuilt from the model).
fn wire_feedback(
    ctx: &egui::Context,
    editor: &mut AnimEditor,
    snarl: &Snarl<CanvasNode>,
    to_global: egui::emath::TSTransform,
    pins: &SharedPins,
    pending: &mut Vec<PendingEdit>,
    canvas_edits: usize,
) -> bool {
    use crate::graph_kit::connect_feedback::PointerRead;
    let scope = editor.ui.scope.clone().unwrap_or(Scope::Root);
    let pins = overlay::lock(pins).pins();
    let read = PointerRead::read(ctx);
    let model = &editor.docs.graph;
    let wires = model_wires(model, &scope, &editor.ui.snarl_rerouted);
    let feedback = &mut editor.ui.feedback;
    if let Some(stroke) = crate::graph_kit::interaction::take_released_stroke(
        ctx,
        egui::Id::new("anim-graph-wire-cut"),
        &read,
        to_global,
        &pins,
        |pin| remotes_of(snarl, &wires, pin),
    ) {
        let sid = |node: CanvasNode| {
            snarl
                .nodes_ids_data()
                .find(|(_, info)| info.value == node)
                .map(|(id, _)| id)
        };
        let ends = wires.iter().filter_map(|wire| {
            let (child, consumer, slot) = *wire;
            let out = sid(CanvasNode::Node(child))?;
            let inp = sid(consumer)?;
            let a = crate::graph_kit::interaction::recorded_pos(
                &pins,
                PinKey::Out(OutPinId { node: out, output: 0 }),
            )?;
            let b = crate::graph_kit::interaction::recorded_pos(
                &pins,
                PinKey::In(InPinId {
                    node: inp,
                    input: slot,
                }),
            )?;
            Some((*wire, a, b))
        });
        let cut = crate::graph_kit::interaction::plan_cut(&stroke, ends);
        if !cut.is_empty() {
            pending.push(unwire_edit("cut wires", &scope, cut));
        }
    }
    feedback.update(
        &read,
        to_global,
        editor.revision,
        &pins,
        |pin| remotes_of(snarl, &wires, pin),
        |out, inp| anim_verdict(model, snarl, out, inp),
    );
    feedback.paint(ctx, to_global, &pins);
    if let Some(pin) = feedback.take_break(&read, to_global, &pins) {
        let on_pin = wires_on(snarl, &wires, pin);
        if !on_pin.is_empty() {
            pending.push(unwire_edit("break wires", &scope, on_pin));
        }
    }
    if let Some(relink) =
        crate::graph_kit::interaction::take_released_relink(ctx, egui::Id::new("anim-graph-wire-cut"), &read)
        && let Some((_old, (out, inp))) = crate::graph_kit::interaction::relink_pair(&relink)
        && let Some(CanvasNode::Node(child)) = snarl.get_node(out.node).copied()
        && let Some(consumer) = snarl.get_node(inp.node).copied()
    {
        // Snarl's connect (or "set output") is its own undo. A relink replaces it with one
        // connect, which detaches the child from the wire it left. A release off a pin leaves
        // the existing yank.
        let tail = pending.split_off(canvas_edits);
        pending.extend(
            tail.into_iter()
                .filter(|edit| edit.label != "connect" && edit.label != "set output"),
        );
        let scope = scope.clone();
        let slot = inp.input;
        pending.push(PendingEdit::new("relink wire", None, move |d| match consumer {
            CanvasNode::Node(parent) => d.graph.connect(child, parent, &slot.to_string()),
            CanvasNode::Output => d.graph.set_output(&scope, Some(child)),
        }));
        return true;
    }
    let Some((yank, _)) = feedback.take_yank_release(&read, to_global, &pins) else {
        return false;
    };
    let connected = pending.get(canvas_edits..).is_some_and(|edits| {
        edits
            .iter()
            .any(|e| e.label == "connect" || e.label == "set output")
    });
    if !connected {
        let picked = wires_on(snarl, &wires, yank.pin);
        if !picked.is_empty() {
            pending.push(unwire_edit("pick up wire", &scope, picked));
        }
    }
    true
}

/// Draws the rerouted wires of the viewer's layout between the pins snarl recorded this frame.
fn draw_rerouted(snarl: &Snarl<CanvasNode>, pins: &SharedPins, viewer: &mut Viewer<'_>) {
    let _span = tracing::trace_span!("anim_canvas_reroutes").entered();
    let ids: HashMap<CanvasNode, egui_snarl::NodeId> = snarl.node_ids().map(|(id, n)| (*n, id)).collect();
    let map = overlay::lock(pins);
    let (model, scope) = (viewer.model, &viewer.scope);
    overlay::draw_rerouted(
        viewer.wire_slot.take(),
        viewer.layout,
        |wire: &CanvasWire| {
            if !wire.exists(model, scope) {
                return None;
            }
            let from = map.output(OutPinId {
                node: *ids.get(&CanvasNode::Node(wire.child))?,
                output: 0,
            })?;
            let to = match (wire.parent, wire.input.as_deref()) {
                (Some(parent), Some(input)) => {
                    let slot = model
                        .node(parent)
                        .ok()?
                        .kind
                        .input_names()
                        .iter()
                        .position(|n| n == input)?;
                    map.input(InPinId {
                        node: *ids.get(&CanvasNode::Node(parent))?,
                        input: slot,
                    })?
                }
                _ => map.input(InPinId {
                    node: *ids.get(&CanvasNode::Output)?,
                    input: 0,
                })?,
            };
            Some((from.0, from.1, to.0, to.1))
        },
        2.0,
    );
}

/// Answers the frame grips: a header press notes the nodes inside the frame, its drag moves them
/// with it (one coalesced document edit per drag), a double-click opens the title for editing.
fn layout_events(
    editor: &mut AnimEditor,
    scope: &Scope,
    events: &[LayoutEvent],
    pending: &mut Vec<PendingEdit>,
) {
    for event in events {
        match *event {
            LayoutEvent::FrameGrabbed(id) => {
                let Some(frame) = editor.ui.canvas_layout.get(scope).and_then(|l| l.frame(id)) else {
                    continue;
                };
                let positions: Vec<(NodeId, [f32; 2])> = editor
                    .docs
                    .graph
                    .nodes_in(scope)
                    .map(|(n, node)| (n, node.pos))
                    .collect();
                let inside = frames::nodes_inside(frame.min, frame.max, positions.iter().copied());
                editor.ui.frame_carry = positions
                    .into_iter()
                    .filter(|(n, _)| inside.contains(n))
                    .collect();
            }
            LayoutEvent::FrameMoved { frame, travel } => {
                if editor.ui.frame_carry.is_empty() {
                    continue;
                }
                let moved = frames::carry(&editor.ui.frame_carry, travel);
                pending.push(PendingEdit::new(
                    "move frame",
                    Some(format!("frame:{frame}")),
                    move |d| {
                        for (id, p) in moved {
                            d.graph.move_node(id, p)?;
                        }
                        Ok(())
                    },
                ));
            }
            LayoutEvent::RenameFrame(id) => {
                if let Some(frame) = editor.ui.canvas_layout.get(scope).and_then(|l| l.frame(id)) {
                    editor.ui.frame_title = Some((id, frame.title.clone()));
                }
            }
        }
    }
    if editor.ui.layout_drag.is_none() {
        editor.ui.frame_carry.clear();
    }
}

/// The title field over a frame's header (a double-click on the header opens it): Enter or
/// leaving the field keeps the text, Escape drops it.
fn frame_title_field(
    ui: &egui::Ui,
    editor: &mut AnimEditor,
    scope: &Scope,
    to_global: egui::emath::TSTransform,
) {
    let Some((id, mut text)) = editor.ui.frame_title.take() else {
        return;
    };
    let Some(frame) = editor
        .ui
        .canvas_layout
        .get(scope)
        .and_then(|l| l.frame(id))
        .cloned()
    else {
        return;
    };
    let at = to_global * egui::pos2(frame.min[0] + 4.0, frame.min[1] + 2.0);
    let spoken = tr!("ed-anim-frame-title", "Frame title");
    let area = egui::Area::new(egui::Id::new(("anim-frame-title", id)))
        .fixed_pos(at)
        .order(egui::Order::Foreground)
        .show(ui.ctx(), |ui| {
            let field = ui.add(crate::controls::floor_singleline(ui, &mut text).desired_width(200.0));
            let field = crate::a11y_audit::name(field, egui::WidgetType::TextEdit, &spoken);
            if search::opened_this_frame(ui.ctx(), field.id) {
                field.request_focus();
            }
            field
        });
    let field = area.inner;
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        return;
    }
    if field.lost_focus() || field.clicked_elsewhere() {
        if let Some(layout) = editor.ui.canvas_layout.get_mut(scope) {
            let renamed = CommentFrame { title: text, ..frame };
            if let Err(err) = layout.set_frame(id, renamed) {
                editor.toast = err.to_string();
            }
        }
        return;
    }
    editor.ui.frame_title = Some((id, text));
}

/// Drops the layout of `scope` when it holds nothing: the canvas and the Frames list borrow an
/// entry for every scope they show.
fn drop_empty_layout(editor: &mut AnimEditor, scope: &Scope) {
    if editor
        .ui
        .canvas_layout
        .get(scope)
        .is_some_and(|l| l.frames().len() == 0 && l.reroutes().len() == 0)
    {
        editor.ui.canvas_layout.remove(scope);
    }
}

/// The Frames list under the Nodes list: the canvas's frames and wire guides by keyboard. It
/// edits the same session layout as the canvas grips and the `editor.anim_canvas_layout` method
/// (view state: never on the undo stack, never in the saved graph).
fn frames_ui(ui: &mut egui::Ui, editor: &mut AnimEditor) {
    let scope = editor.ui.scope.clone().unwrap_or(Scope::Root);
    let mut toast = None;
    egui::CollapsingHeader::new(tr!("ed-anim-frames", "Frames"))
        .id_salt("anim-graph-frames")
        .default_open(true)
        .show(ui, |ui| {
            let model = &editor.docs.graph;
            let mut picked: Vec<NodeId> = editor.ui.clipboard_selection.iter().copied().collect();
            if picked.is_empty() {
                picked.extend(editor.ui.selected_node);
            }
            picked.retain(|id| model.node(*id).is_ok_and(|n| n.scope == scope));
            let output_pos = output_pos_memory(ui, &scope);
            let layout = editor.ui.canvas_layout.entry(scope.clone()).or_default();
            let add = ui.add_enabled(
                !picked.is_empty(),
                egui::Button::new(tr!("ed-anim-frame-selection", "Frame selection")),
            );
            let add = crate::a11y_audit::name(
                add,
                egui::WidgetType::Button,
                &tr!("ed-anim-frame-selection-spoken", "Frame the selected nodes"),
            );
            if add.clicked() {
                let rects = picked
                    .iter()
                    .filter_map(|id| model.node(*id).ok())
                    .map(|n| egui::Rect::from_min_size(egui::pos2(n.pos[0], n.pos[1]), FRAMED_NODE_SIZE));
                if let Some(frame) = overlay::frame_around(rects, tr!("ed-anim-frame-default-title", "Frame"))
                {
                    match layout.add_frame(frame) {
                        Ok(id) => editor.ui.frame_row = Some(id),
                        Err(err) => toast = Some(err.to_string()),
                    }
                }
            }
            let rows: Vec<(u32, CommentFrame)> = layout.frames().map(|(id, f)| (id, f.clone())).collect();
            if rows.is_empty() {
                ui.weak(tr!("ed-anim-no-frames", "No frames on this canvas"));
            }
            let mut removed = None;
            for (id, frame) in rows {
                ui.push_id(id, |ui| {
                    ui.horizontal(|ui| {
                        let mut next = frame.clone();
                        let field = ui
                            .add(crate::controls::floor_singleline(ui, &mut next.title).desired_width(90.0));
                        let field = crate::a11y_audit::name(
                            field,
                            egui::WidgetType::TextEdit,
                            &tr!("ed-anim-frame-row-title", "Frame { $id } title", id = id),
                        );
                        if editor.ui.frame_row == Some(id) {
                            field.request_focus();
                            editor.ui.frame_row = None;
                        }
                        let (mut x, mut y) = (frame.min[0], frame.min[1]);
                        for (value, spoken) in [
                            (&mut x, tr!("ed-anim-frame-row-x", "Frame { $id } x", id = id)),
                            (&mut y, tr!("ed-anim-frame-row-y", "Frame { $id } y", id = id)),
                        ] {
                            let drag = ui.add(egui::DragValue::new(&mut *value).speed(1.0));
                            crate::a11y_audit::named_drag_value(drag, &spoken, f64::from(*value));
                        }
                        next = overlay::nudged(&next, [x - frame.min[0], y - frame.min[1]]);
                        if next != frame
                            && let Err(err) = layout.set_frame(id, next)
                        {
                            toast = Some(err.to_string());
                        }
                        let remove = crate::a11y_audit::glyph_button(
                            ui,
                            "✕",
                            &tr!("ed-anim-frame-row-remove", "Remove frame { $id }", id = id),
                        );
                        if remove.clicked() {
                            removed = Some(id);
                        }
                    });
                });
            }
            if let Some(id) = removed {
                layout.remove_frame(id);
            }

            // The selected node's outgoing wires: a guide point bends the first unguided one.
            let Some(node) = editor
                .ui
                .selected_node
                .filter(|id| model.node(*id).is_ok_and(|n| n.scope == scope))
            else {
                return;
            };
            let wires = wires_from(model, &scope, node);
            let guided = wires.iter().filter(|w| !layout.points(w).is_empty()).count();
            ui.weak(tr!(
                "ed-anim-wire-guides-count",
                "{ $count } of { $total } wires from this node guided",
                count = guided,
                total = wires.len()
            ));
            let unguided = wires.iter().find(|w| layout.points(w).is_empty()).cloned();
            let add = ui.add_enabled(
                unguided.is_some(),
                egui::Button::new(tr!("ed-anim-add-wire-guide", "Add wire guide")),
            );
            let add = crate::a11y_audit::name(
                add,
                egui::WidgetType::Button,
                &tr!(
                    "ed-anim-add-wire-guide-spoken",
                    "Add a guide point to the node's next wire"
                ),
            );
            if add.clicked()
                && let Some(wire) = unguided
                && let Some(points) = guide_for(model, &wire, output_pos)
                && let Err(err) = layout.set_points(wire, points)
            {
                toast = Some(err.to_string());
            }
            let clear = ui.add_enabled(
                guided > 0,
                egui::Button::new(tr!("ed-anim-clear-wire-guides", "Clear wire guides")),
            );
            let clear = crate::a11y_audit::name(
                clear,
                egui::WidgetType::Button,
                &tr!(
                    "ed-anim-clear-wire-guides-spoken",
                    "Clear the guide points of the node's wires"
                ),
            );
            if clear.clicked() {
                for wire in wires {
                    let _ = layout.set_points(wire, Vec::new());
                }
            }
        });
    drop_empty_layout(editor, &scope);
    if let Some(toast) = toast {
        editor.toast = toast;
    }
}

/// A guide point halfway along `wire`: from the child's output side to the parent's input side
/// (the output node's remembered place, else a node width past the child).
fn guide_for(model: &GraphModel, wire: &CanvasWire, output_pos: Option<[f32; 2]>) -> Option<Vec<[f32; 2]>> {
    let child = model.node(wire.child).ok()?.pos;
    let from = egui::pos2(child[0] + FRAMED_NODE_SIZE.x, child[1] + FRAMED_NODE_SIZE.y * 0.5);
    let to = match wire.parent {
        Some(parent) => {
            let at = model.node(parent).ok()?.pos;
            egui::pos2(at[0], at[1] + FRAMED_NODE_SIZE.y * 0.5)
        }
        None => output_pos.map_or(from + egui::vec2(220.0, 0.0), |at| {
            egui::pos2(at[0], at[1] + FRAMED_NODE_SIZE.y * 0.5)
        }),
    };
    Some(vec![overlay::midpoint(from, to)])
}

/// The nodes of `scope` in Nodes list order (by id).
fn scope_nodes(model: &GraphModel, scope: &Scope) -> Vec<NodeId> {
    model.nodes_in(scope).map(|(id, _)| id).collect()
}

/// The Nodes list row (and accessible) name of a node: its kind title and id ("Clip #1").
#[must_use]
pub fn node_row_name(model: &GraphModel, id: NodeId) -> String {
    model.node(id).map_or_else(
        |_| format!("Node #{id}"),
        |n| format!("{} #{id}", kind_title(n.kind.label())),
    )
}

/// The canvas node a **Connect…** form names: "Output" (the canvas output), a row name
/// ("Blend #2"), "#2" or "2". `None`: no such node on this canvas.
#[must_use]
pub fn connect_target(model: &GraphModel, nodes: &[NodeId], text: &str) -> Option<CanvasNode> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("output") {
        return Some(CanvasNode::Output);
    }
    let id = text.trim_start_matches('#').parse::<NodeId>().ok().or_else(|| {
        nodes
            .iter()
            .copied()
            .find(|id| node_row_name(model, *id).eq_ignore_ascii_case(text))
    })?;
    nodes.contains(&id).then_some(CanvasNode::Node(id))
}

/// The Nodes list beside the canvas: the keyboard route to add, wire, move, delete and select
/// nodes (FU-5, the convention of `canvas_keys`). Its edits are the ones the canvas's mouse
/// menus and drags make (`editor.anim_add_node`, `editor.anim_connect`, `editor.anim_set_node`,
/// `editor.anim_remove_node`).
fn nodes_ui(ui: &mut egui::Ui, editor: &mut AnimEditor, pending: &mut Vec<PendingEdit>) {
    use crate::canvas_keys::{GraphAction, GraphRows, graph_keys_ui};
    let scope = editor.ui.scope.clone().unwrap_or(Scope::Root);
    let model = &editor.docs.graph;
    let nodes = scope_nodes(model, &scope);
    let names: Vec<String> = nodes.iter().map(|id| node_row_name(model, *id)).collect();
    // The focus follows its node when rows move.
    let anchored = editor
        .ui
        .keys_node
        .and_then(|n| nodes.iter().position(|m| *m == n));
    if anchored.is_some() {
        editor.ui.keys.list.retarget(anchored);
    }
    let selected = editor
        .ui
        .selected_node
        .and_then(|s| nodes.iter().position(|n| *n == s));
    let name = |i: usize| names.get(i).cloned().unwrap_or_default();
    // The canvas menu's fuzzy search, best first.
    let kinds = |_: usize, filter: &str| {
        menu_hits(filter)
            .into_iter()
            .map(|l| kind_title(l).to_string())
            .collect()
    };
    let nodes_heading = tr!("ed-anim-nodes", "Nodes");
    let rows = GraphRows {
        len: nodes.len(),
        name: &name,
        selected,
        kinds: &kinds,
        named_outputs: false,
        read_only: false,
        input_pins: true,
        deletable: true,
        heading: &nodes_heading,
        noun: "node",
    };
    let actions = graph_keys_ui(ui, "anim-graph-nodes", &mut editor.ui.keys, &rows);
    editor.ui.keys_node = editor.ui.keys.list.current.and_then(|i| nodes.get(i).copied());
    for action in actions {
        let at = |row: usize| nodes.get(row).copied();
        match action {
            GraphAction::Activate(row) => {
                let Some(id) = at(row) else { continue };
                if ui.input(|input| input.modifiers.shift) {
                    let mut picked = editor.selected();
                    clip::toggle(&mut picked, id);
                    editor.select(picked);
                    continue;
                }
                editor.ui.clipboard_selection.clear();
                if editor.ui.selected_node == Some(id)
                    && matches!(
                        editor.docs.graph.node(id).map(|n| &n.kind),
                        Ok(NodeKind::StateMachine(_))
                    )
                {
                    // Enter on the selected state machine: the node menu's Open states.
                    editor.ui.machine_view = Some(id);
                    continue;
                }
                editor.ui.keys.frame = editor.ui.snarl.as_ref().and_then(|s| {
                    s.node_ids()
                        .find(|(_, n)| **n == CanvasNode::Node(id))
                        .map(|(sid, _)| sid)
                });
                editor.ui.keys.frame_epoch += 1;
                editor.ui.selected_node = Some(id);
            }
            GraphAction::Delete(row) => {
                let Some(id) = at(row) else { continue };
                if editor.ui.selected_node == Some(id) {
                    editor.ui.selected_node = None;
                }
                // The node menu's Delete.
                pending.push(PendingEdit::new("delete node", None, move |d| {
                    d.graph.remove_node(id)
                }));
            }
            GraphAction::Nudge(row, delta) => {
                let Some(id) = at(row) else { continue };
                let Ok(node) = editor.docs.graph.node(id) else {
                    continue;
                };
                let p = [node.pos[0] + delta[0], node.pos[1] + delta[1]];
                // The canvas drag's edit, without its merge key: one undo entry per press.
                pending.push(PendingEdit::new("move node", None, move |d| {
                    d.graph.move_node(id, p)
                }));
            }
            GraphAction::AddAfter(row, title) => {
                let Some(from) = at(row) else { continue };
                let Some(label) = NodeKind::LABELS.iter().copied().find(|l| kind_title(l) == title) else {
                    continue;
                };
                let Ok(node) = editor.docs.graph.node(from) else {
                    continue;
                };
                let pos = [node.pos[0] + 220.0, node.pos[1]];
                let scope = scope.clone();
                // The graph menu's add, then the wire into the new node's first input: one entry.
                pending.push(PendingEdit::new(format!("add {title}"), None, move |d| {
                    let kind = NodeKind::default_of(label).ok_or_else(|| format!("unknown kind {label}"))?;
                    let wired = !kind.input_names().is_empty();
                    let id = d.graph.add_node(kind, scope, pos)?;
                    if wired {
                        d.graph.connect(from, id, "0")?;
                    }
                    Ok(())
                }));
            }
            GraphAction::Connect(row, form) => {
                let Some(child) = at(row) else { continue };
                match connect_target(&editor.docs.graph, &nodes, &form.target) {
                    Some(CanvasNode::Output) => {
                        let scope = scope.clone();
                        pending.push(PendingEdit::new("set output", None, move |d| {
                            d.graph.set_output(&scope, Some(child))
                        }));
                    }
                    Some(CanvasNode::Node(parent)) => {
                        let slot = match form.input.trim() {
                            "" => "0".to_string(),
                            s => s.to_string(),
                        };
                        pending.push(PendingEdit::new("connect", None, move |d| {
                            d.graph.connect(child, parent, &slot)
                        }));
                    }
                    None => {
                        editor.toast = format!("no node {:?} on this canvas", form.target.trim());
                    }
                }
            }
        }
    }
}

fn output_pos_memory(ui: &egui::Ui, scope: &Scope) -> Option<[f32; 2]> {
    ui.data(|d| d.get_temp(egui::Id::new(("anim-output-pos", format!("{scope:?}")))))
}

fn set_output_pos_memory(ui: &egui::Ui, scope: &Scope, pos: [f32; 2]) {
    ui.data_mut(|d| d.insert_temp(egui::Id::new(("anim-output-pos", format!("{scope:?}"))), pos));
}

/// A graph compile error as shown in the panel: the missing-output case is drawn in the editor's
/// language; other errors name nodes and parameters and stay as the compiler wrote them.
fn compile_error_text(err: &str) -> String {
    if err == super::model::NO_OUTPUT_NODE {
        tr!(
            "ed-anim-graph-no-output-node",
            "the graph has no output node (connect a node to Output)"
        )
    } else {
        err.to_owned()
    }
}

/// Draws a compile error on one line, elided to the row's width with the full text on hover, so
/// a long error (or a longer translation) never pushes the clipboard toolbar below the canvas.
fn compile_error_line(ui: &mut egui::Ui, color: egui::Color32, text: String) {
    ui.add(egui::Label::new(egui::RichText::new(text.as_str()).color(color)).truncate())
        .on_hover_text(text);
}

fn preview_ui(
    ui: &mut egui::Ui,
    world: &mut World,
    editor: &mut AnimEditor,
    rig: &PreviewRig,
    device: Option<&RenderDevice>,
    dt: f32,
) {
    ui.horizontal(|ui| {
        ui.strong(tr!("ed-anim-preview", "Preview"));
        // The built-in rig has a fixed English name; an imported rig shows its file name.
        if rig.source == crate::anim::RigSource::Demo {
            ui.weak(tr!("ed-anim-demo-biped", "Demo biped"));
        } else {
            ui.weak(&rig.name);
        }
    });
    ui.horizontal(|ui| {
        let label = if editor.preview.playing {
            tr!("ed-anim-pause", "Pause")
        } else {
            tr!("ed-anim-play", "Play")
        };
        if ui.button(label).clicked() {
            editor.preview.playing = !editor.preview.playing;
        }
        if ui.button(tr!("ed-anim-restart", "Restart")).clicked() {
            editor.preview.reset();
        }
        ui.add(egui::Slider::new(&mut editor.preview.speed, 0.0..=2.0).text(tr!("ed-anim-speed", "speed")));
    });
    ui.checkbox(
        &mut editor.preview.apply_root_motion,
        tr!("ed-anim-apply-root-motion", "Apply root motion"),
    );
    if let Some(pie) = &editor.pie_debug {
        let kib_status_color_1 = crate::theme::tone(
            ui.ctx(),
            crate::theme::Tone::Warn,
            egui::Color32::from_rgb(255, 160, 60),
        );
        ui.colored_label(
            kib_status_color_1,
            crate::controls::status_line(
                crate::theme::Tone::Warn,
                tr!(
                    "ed-anim-pie-debugging",
                    "PIE: debugging { $n }",
                    n = pie.name.clone().unwrap_or_else(|| format!("{:x}", pie.entity))
                ),
            ),
        );
    }
    if let Some(state) = editor
        .pie_debug
        .as_ref()
        .map(|p| &p.debug)
        .or(editor.preview.debug.as_ref())
        .and_then(|d| d.first_state())
    {
        ui.label(tr!("ed-anim-state-2", "State: { $state }", state = state));
    }
    for (age, name) in editor.preview.fired.iter().rev().take(4) {
        ui.weak(tr!(
            "ed-anim-notify-s-ago",
            "notify { $name } ({ $age }s ago)",
            name = name,
            age = format!("{:.1}", age)
        ));
    }
    let skeleton = rig.edited_skeleton(&editor.docs.edits);
    let blend = editor
        .preview
        .blend_pose(rig, &editor.docs, editor.revision, editor.ui.selected_node, dt);
    let view = if blend.is_some() {
        View::BlendSpace
    } else {
        View::Graph
    };
    let source = MeshSource::for_rig(world, rig);
    let appearance = preview_mesh::controls(ui, world, view, &rig.skeleton, source);
    // A scrubbed recording poses the graph preview when the recording has the same rig.
    let globals = match (blend, editor.recorder.scrub_frame()) {
        (Some(pose), _) => skeleton.globals(&pose, None),
        (None, Some(frame)) if frame.pose.len() == skeleton.len() => skeleton.globals(&frame.pose, None),
        _ => editor.preview.globals(&skeleton),
    };
    let viewport = super::preview::skinned_widget(
        ui,
        "anim-graph-preview",
        (&skeleton, &globals),
        &mut editor.preview.orbit,
        editor.ui.selected_joint,
        &appearance,
        device,
    );
    if viewport.joint.is_some() {
        editor.ui.selected_joint = viewport.joint;
    }
    super::preview::locomotion_section(ui, &mut editor.locomotion);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A world with the editor, an undo stack and a new graph holding `nodes` (kind, position)
    /// added through `editor.anim_add_node`; returns the node ids.
    fn graph_world(nodes: &[(&str, [f32; 2])]) -> (World, Vec<NodeId>) {
        let mut world = World::new();
        world.init_resource::<AnimEditor>();
        world.init_resource::<crate::command::UndoStack>();
        call(
            &mut world,
            "editor.anim_open",
            serde_json::json!({ "create": true }),
        );
        let ids = nodes
            .iter()
            .map(|(kind, pos)| {
                call(
                    &mut world,
                    "editor.anim_add_node",
                    serde_json::json!({ "kind": kind, "pos": pos }),
                )["node"]
                    .as_u64()
                    .and_then(|n| NodeId::try_from(n).ok())
                    .unwrap_or_else(|| panic!("node id"))
            })
            .collect();
        (world, ids)
    }

    fn call(world: &mut World, method: &str, params: serde_json::Value) -> serde_json::Value {
        let handler = super::super::agent::methods()
            .into_iter()
            .find(|(s, _)| s.name == method)
            .map(|(_, h)| h)
            .unwrap_or_else(|| panic!("no method {method}"));
        handler(world, &params).unwrap_or_else(|e| panic!("{method}: {e:?}"))
    }

    /// The open graph document as text (its model, field by field): what the keyboard and the
    /// mouse paths must leave identical. The model, not the saved file: saving validates the
    /// whole graph, which a half-built test graph does not pass.
    fn doc_text(world: &World) -> String {
        format!("{:#?}", world.resource::<AnimEditor>().docs.graph)
    }

    const SIZE: [f32; 2] = [1500.0, 900.0];

    /// FU-5: the Nodes list selects (Enter), adds a node wired after the focused one
    /// (Ctrl+Shift+A, filter, Enter), moves it (Alt+Right, one undo entry) and makes it the output
    /// (Ctrl+Shift+C, "Output", Enter) with keys only; the saved graph equals the one the mouse's edits build
    /// (the same model ops, driven here through the agent methods that share them).
    #[test]
    fn the_nodes_list_edits_by_keyboard_what_the_mouse_edits() {
        use crate::canvas_keys::test_input::{focused_name, frame, key, labels_of, tab_to, text};
        use egui::{Key, Modifiers};
        use serde_json::json;
        let (mut mouse, ids) = graph_world(&[("clip", [0.0, 0.0])]);
        let clip = ids[0];
        let add = call(
            &mut mouse,
            "editor.anim_add_node",
            json!({ "kind": "root_motion", "pos": [220.0, 0.0] }),
        )["node"]
            .as_u64()
            .unwrap_or_default();
        call(
            &mut mouse,
            "editor.anim_connect",
            json!({ "child": clip, "parent": add, "slot": "0" }),
        );
        call(
            &mut mouse,
            "editor.anim_set_node",
            json!({ "node": add, "pos": [236.0, 0.0] }),
        );
        call(&mut mouse, "editor.anim_connect", json!({ "child": add }));

        let (mut world, _) = graph_world(&[("clip", [0.0, 0.0])]);
        let toast = world.resource::<AnimEditor>().toast.clone();
        let ctx = egui::Context::default();
        let draw = |world: &mut World, events: Vec<egui::Event>| {
            frame(&ctx, SIZE, events, |ui| anim_graph_panel(ui, world, None))
        };
        let first = draw(&mut world, vec![]);
        assert!(
            labels_of(&first, egui::accesskit::Role::Canvas)
                .contains(&"Animation graph canvas, 1 nodes".to_string()),
            "{:?}",
            labels_of(&first, egui::accesskit::Role::Canvas)
        );
        let clip_row = format!("Clip #{clip}");
        tab_to(&ctx, SIZE, &clip_row, false, 400, |ui| {
            anim_graph_panel(ui, &mut world, None)
        });
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        assert_eq!(
            world.resource::<AnimEditor>().ui.selected_node,
            Some(clip),
            "Enter selects"
        );
        let depth = world.resource::<crate::command::UndoStack>().undo_depth();
        draw(
            &mut world,
            vec![key(Key::A, Modifiers::COMMAND | Modifiers::SHIFT)],
        );
        draw(&mut world, vec![]);
        draw(&mut world, vec![text("root")]);
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_depth(),
            depth + 1,
            "add and wire is one undo entry"
        );
        draw(&mut world, vec![]);
        let back = draw(&mut world, vec![]);
        assert_eq!(
            focused_name(&back).as_deref(),
            Some(clip_row.as_str()),
            "the focus came back"
        );
        draw(&mut world, vec![key(Key::ArrowDown, Modifiers::NONE)]);
        let down = draw(&mut world, vec![]);
        assert_eq!(focused_name(&down), Some(format!("Root Motion #{add}")));
        draw(&mut world, vec![key(Key::ArrowRight, Modifiers::ALT)]);
        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_depth(),
            depth + 2,
            "one move entry per key press"
        );
        // Ctrl+Shift+C on the row starts the connection (Connect…, its first field focused).
        draw(
            &mut world,
            vec![key(Key::C, Modifiers::COMMAND | Modifiers::SHIFT)],
        );
        draw(&mut world, vec![]);
        draw(&mut world, vec![text("Output")]);
        draw(&mut world, vec![key(Key::Tab, Modifiers::NONE)]);
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        let done = draw(&mut world, vec![]);
        assert!(
            labels_of(&done, egui::accesskit::Role::Canvas)
                .contains(&"Animation graph canvas, 2 nodes".to_string())
        );
        assert_eq!(world.resource::<AnimEditor>().toast, toast, "no edit was refused");
        assert_eq!(doc_text(&world), doc_text(&mouse));
    }

    /// FU-5: a state machine opens by keyboard (Enter on its selected row), and its States list
    /// adds a state with a transition from Any (Ctrl+Shift+A), moves it (Alt+Down) and selects it
    /// (Enter), with keys only; the saved graph equals the mouse's (Add state, Add transition from
    /// Any, a drag).
    #[test]
    fn the_states_list_edits_by_keyboard_what_the_mouse_edits() {
        use super::super::sm_canvas::{ADD_AFTER_OFFSET, ANY_POS};
        use crate::canvas_keys::test_input::{focused_name, frame, key, labels_of, tab_to};
        use egui::{Key, Modifiers};
        use serde_json::json;
        let at = [ANY_POS[0] + ADD_AFTER_OFFSET[0], ANY_POS[1] + ADD_AFTER_OFFSET[1]];

        let (mut mouse, ids) = graph_world(&[("state_machine", [0.0, 0.0])]);
        let machine = ids[0];
        call(
            &mut mouse,
            "editor.anim_state",
            json!({ "machine": machine, "op": "add", "name": "State", "pos": at }),
        );
        call(
            &mut mouse,
            "editor.anim_transition",
            json!({ "machine": machine, "to": "State" }),
        );
        call(
            &mut mouse,
            "editor.anim_state",
            json!({ "machine": machine, "op": "move", "name": "State", "pos": [at[0], at[1] + 16.0] }),
        );

        let (mut world, _) = graph_world(&[("state_machine", [0.0, 0.0])]);
        let toast = world.resource::<AnimEditor>().toast.clone();
        let ctx = egui::Context::default();
        let draw = |world: &mut World, events: Vec<egui::Event>| {
            frame(&ctx, SIZE, events, |ui| anim_graph_panel(ui, world, None))
        };
        draw(&mut world, vec![]);
        tab_to(
            &ctx,
            SIZE,
            &format!("State Machine #{machine}"),
            false,
            400,
            |ui| anim_graph_panel(ui, &mut world, None),
        );
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        assert_eq!(
            world.resource::<AnimEditor>().ui.machine_view,
            Some(machine),
            "Enter on the selected machine opens its states"
        );
        let opened = draw(&mut world, vec![]);
        assert!(
            labels_of(&opened, egui::accesskit::Role::Canvas)
                .contains(&"State machine canvas, 0 states, 0 transitions".to_string()),
            "{:?}",
            labels_of(&opened, egui::accesskit::Role::Canvas)
        );
        tab_to(&ctx, SIZE, "Any state", false, 400, |ui| {
            anim_graph_panel(ui, &mut world, None)
        });
        draw(
            &mut world,
            vec![key(Key::A, Modifiers::COMMAND | Modifiers::SHIFT)],
        );
        draw(&mut world, vec![]);
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        draw(&mut world, vec![]);
        let back = draw(&mut world, vec![]);
        assert_eq!(
            focused_name(&back).as_deref(),
            Some("Any state"),
            "the focus stayed on Any"
        );
        draw(&mut world, vec![key(Key::ArrowUp, Modifiers::NONE)]);
        let up = draw(&mut world, vec![]);
        assert_eq!(focused_name(&up).as_deref(), Some("State State (initial)"));
        draw(&mut world, vec![key(Key::ArrowDown, Modifiers::ALT)]);
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        let done = draw(&mut world, vec![]);
        assert_eq!(
            world.resource::<AnimEditor>().ui.selected_state.as_deref(),
            Some("State"),
            "Enter selects the state"
        );
        assert!(
            labels_of(&done, egui::accesskit::Role::Canvas)
                .contains(&"State machine canvas, 1 states, 1 transitions".to_string())
        );
        assert_eq!(world.resource::<AnimEditor>().toast, toast, "no edit was refused");
        assert_eq!(doc_text(&world), doc_text(&mouse));
    }

    #[test]
    fn connect_target_reads_output_ids_and_row_names() {
        let (world, ids) = graph_world(&[("clip", [0.0, 0.0]), ("blend", [200.0, 0.0])]);
        let model = &world.resource::<AnimEditor>().docs.graph;
        assert_eq!(connect_target(model, &ids, " output "), Some(CanvasNode::Output));
        assert_eq!(
            connect_target(model, &ids, &format!("blend #{}", ids[1])),
            Some(CanvasNode::Node(ids[1]))
        );
        assert_eq!(
            connect_target(model, &ids, &format!("#{}", ids[0])),
            Some(CanvasNode::Node(ids[0]))
        );
        assert_eq!(connect_target(model, &ids, "999"), None, "not on this canvas");
        assert_eq!(connect_target(model, &ids, "Layers"), None);
    }

    #[test]
    fn snarl_mirrors_the_model_and_breadcrumbs_follow_scopes() {
        let mut model = GraphModel::default();
        let sm = model
            .add_node(
                NodeKind::default_of("state_machine").expect("kind"),
                Scope::Root,
                [0.0, 0.0],
            )
            .expect("add");
        model.add_state(sm, "Idle", [0.0, 0.0]).expect("state");
        let blend = model
            .add_node(
                NodeKind::default_of("blend").expect("kind"),
                Scope::Root,
                [200.0, 0.0],
            )
            .expect("add");
        model.connect(sm, blend, "a").expect("connect");
        model.set_output(&Scope::Root, Some(blend)).expect("output");
        let snarl = build_snarl(&model, &Scope::Root, None);
        assert_eq!(snarl.nodes().count(), 3, "two nodes + output");
        assert_eq!(snarl.wires().count(), 2, "sm→blend.a and blend→output");

        let mut ui = AnimUi {
            machine_view: Some(sm),
            ..AnimUi::default()
        };
        let crumbs = breadcrumbs(&model, &ui);
        assert_eq!(crumbs.len(), 2);
        assert_eq!(crumbs[0].0, "Root");
        ui.machine_view = None;
        ui.scope = Some(Scope::State {
            machine: sm,
            state: "Idle".into(),
        });
        let crumbs = breadcrumbs(&model, &ui);
        let labels: Vec<&str> = crumbs.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(labels, vec!["Root", "State Machine #1", "Idle"]);
        assert_eq!(param_kind(&param_default("vec3").expect("kind")), "vec3");
        assert!(node_summary(&model.node(blend).expect("node").kind).starts_with("α"));
    }

    /// P-201 / P-206 keyboard path: with play running, Tab reaches a parameter's field and an
    /// arrow key queues a live write; Tab reaches the recorder's frame slider, an arrow key
    /// scrubs, **Live** returns to the session and **Record** starts a new recording.
    #[test]
    fn live_parameters_and_the_recorder_work_from_the_keyboard() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        use regia_animation::debug::GraphDebug;
        let ctx = egui::Context::default();
        let size = [420.0, 700.0];
        let mut editor = AnimEditor::default();
        editor.docs.graph.set_param("Speed", ParamValue::Float(0.0));
        let pie = super::super::PieDebug {
            entity: 1,
            name: Some("Hero".into()),
            debug: GraphDebug {
                nodes: Vec::new(),
                parameters: vec![("Speed".into(), ParamValue::Float(1.0))],
                ik: Vec::new(),
            },
        };
        editor.pie_debug = Some(pie.clone());
        editor.recorder.start(8);
        for i in 0..3 {
            editor.recorder.push(super::super::recorder::RecordedFrame::new(
                0,
                Some(i),
                &pie,
                Default::default(),
            ));
        }
        editor.recorder.stop();
        let mut pending = Vec::new();
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| parameters_ui(ui, &mut editor, &mut pending));
        };
        frame(&ctx, size, vec![], &mut draw);
        let update = frame(&ctx, size, vec![], &mut draw);
        assert_eq!(crate::a11y_audit::unnamed_widgets(&update), Vec::<String>::new());
        tab_to(&ctx, size, "Speed value", false, 30, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::ArrowUp, egui::Modifiers::NONE)],
            &mut draw,
        );
        tab_to(&ctx, size, "Recorded frame", false, 30, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::ArrowLeft, egui::Modifiers::NONE)],
            &mut draw,
        );
        frame(&ctx, size, vec![], &mut draw);
        drop(draw);
        let queued = editor.live.queued.clone();
        assert!(
            matches!(queued.as_slice(), [(name, ParamValue::Float(v))] if name == "Speed" && *v > 1.0),
            "{queued:?}"
        );
        assert_eq!(editor.recorder.scrub(), Some(1), "Left stepped one frame back");
        assert!(pending.is_empty(), "a live write is not a document edit");
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| parameters_ui(ui, &mut editor, &mut pending));
        };
        tab_to(&ctx, size, "Live", false, 30, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        frame(&ctx, size, vec![], &mut draw);
        tab_to(&ctx, size, "Record", true, 30, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        drop(draw);
        assert_eq!(editor.recorder.scrub(), None);
        assert!(editor.recorder.is_recording());
        assert!(editor.recorder.frames().is_empty(), "a new recording");
    }

    /// LOG-05: the canvas menu and the Nodes list's add palette rank node kinds fuzzily (title or
    /// saved label), best first; an empty query lists every kind in palette order.
    #[test]
    fn log_05_the_canvas_menu_ranks_node_kinds_fuzzily() {
        assert_eq!(menu_hits("rm").first(), Some(&"root_motion"));
        assert_eq!(menu_hits("bs2").first(), Some(&"blend_space_2d"));
        assert_eq!(menu_hits("two bone").first(), Some(&"two_bone_ik"));
        assert_eq!(menu_hits("root").first(), Some(&"root_motion"));
        assert_eq!(menu_hits(""), NodeKind::LABELS.to_vec());
        assert!(menu_hits("qqq").is_empty());
    }

    /// LOG-05: a wire with guide points leaves snarl (the canvas draws it through its points); the
    /// graph's connections and the other wires are untouched, and a guide on a wire that no longer
    /// exists reroutes nothing.
    #[test]
    fn log_05_a_guided_wire_leaves_the_snarl_and_keeps_the_graph() {
        use serde_json::json;
        let (mut world, ids) = graph_world(&[("clip", [0.0, 0.0]), ("clip", [0.0, 140.0])]);
        let blend = call(
            &mut world,
            "editor.anim_add_node",
            json!({ "kind": "blend", "pos": [260.0, 60.0] }),
        )["node"]
            .as_u64()
            .and_then(|n| NodeId::try_from(n).ok())
            .unwrap_or_else(|| panic!("node id"));
        call(
            &mut world,
            "editor.anim_connect",
            json!({ "child": ids[0], "parent": blend, "slot": "0" }),
        );
        call(
            &mut world,
            "editor.anim_connect",
            json!({ "child": ids[1], "parent": blend, "slot": "1" }),
        );
        call(&mut world, "editor.anim_connect", json!({ "child": blend }));
        let model = world.resource::<AnimEditor>().docs.graph.clone();
        let plain = build_snarl(&model, &Scope::Root, None);
        assert_eq!(plain.wires().count(), 3, "two inputs and the output");

        let wires = wires_from(&model, &Scope::Root, ids[0]);
        assert_eq!(wires.len(), 1);
        let mut layout = CanvasLayout::default();
        layout
            .set_points(wires[0].clone(), vec![[130.0, 30.0]])
            .expect("finite point");
        let dead = CanvasWire {
            child: ids[1],
            parent: Some(ids[0]),
            input: Some("pose".into()),
        };
        layout.set_points(dead, vec![[1.0, 1.0]]).expect("finite point");
        let rerouted = rerouted_wires(&model, &Scope::Root, Some(&layout));
        assert_eq!(
            rerouted,
            BTreeSet::from([wires[0].clone()]),
            "only live guided wires"
        );
        let guided = build_snarl_rerouted(&model, &Scope::Root, None, &rerouted);
        assert_eq!(
            guided.wires().count(),
            2,
            "the guided wire is drawn by the canvas"
        );
        assert_eq!(guided.nodes().count(), plain.nodes().count());
        assert_eq!(
            format!("{model:#?}"),
            format!("{:#?}", world.resource::<AnimEditor>().docs.graph),
            "guides never touch the graph"
        );
        // The output wire is guided the same way.
        let out = wires_from(&model, &Scope::Root, blend);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].parent, None);
        let both = BTreeSet::from([wires[0].clone(), out[0].clone()]);
        assert_eq!(
            build_snarl_rerouted(&model, &Scope::Root, None, &both)
                .wires()
                .count(),
            1
        );
    }

    /// LOG-05: the Frames list frames the selected node, renames the frame, moves it and removes
    /// it with keys only, and adds and clears a wire guide; none of it reaches the undo stack or
    /// the graph (layout is session view state, ADR-13143).
    #[test]
    fn log_05_the_frames_list_edits_frames_and_guides_by_keyboard_off_the_undo_stack() {
        use crate::canvas_keys::test_input::{focused_name, frame, key, tab_to, text};
        use egui::{Key, Modifiers};
        use serde_json::json;
        let (mut world, ids) = graph_world(&[("clip", [0.0, 0.0]), ("root_motion", [240.0, 0.0])]);
        call(
            &mut world,
            "editor.anim_connect",
            json!({ "child": ids[0], "parent": ids[1], "slot": "0" }),
        );
        let ctx = egui::Context::default();
        let draw = |world: &mut World, events: Vec<egui::Event>| {
            frame(&ctx, SIZE, events, |ui| anim_graph_panel(ui, world, None))
        };
        let layout = |world: &mut World| call(world, "editor.anim_canvas_layout", json!({ "op": "get" }));
        draw(&mut world, vec![]);
        let clip_row = format!("Clip #{}", ids[0]);
        tab_to(&ctx, SIZE, &clip_row, false, 400, |ui| {
            anim_graph_panel(ui, &mut world, None)
        });
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        assert_eq!(world.resource::<AnimEditor>().ui.selected_node, Some(ids[0]));
        let depth = world.resource::<crate::command::UndoStack>().undo_depth();
        let doc = doc_text(&world);

        tab_to(&ctx, SIZE, "Frame the selected nodes", false, 400, |ui| {
            anim_graph_panel(ui, &mut world, None)
        });
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        let added = layout(&mut world);
        assert_eq!(added["frames"].as_array().map(Vec::len), Some(1), "{added}");
        let id = added["frames"][0]["id"].as_u64().unwrap_or_default();
        let min_x = added["frames"][0]["min"][0].as_f64().unwrap_or_default();
        assert!(min_x < 0.0, "the frame surrounds the clip at the origin: {added}");
        // The new frame's title field takes the focus: select its text and type a title.
        let title = format!("Frame {id} title");
        let focused = draw(&mut world, vec![]);
        assert_eq!(focused_name(&focused).as_deref(), Some(title.as_str()));
        draw(&mut world, vec![key(Key::A, Modifiers::COMMAND)]);
        draw(&mut world, vec![text("Locomotion")]);
        draw(&mut world, vec![]);
        assert_eq!(layout(&mut world)["frames"][0]["title"], "Locomotion");
        // Its x field nudges the frame.
        draw(&mut world, vec![key(Key::Tab, Modifiers::NONE)]);
        let on_x = draw(&mut world, vec![]);
        assert_eq!(focused_name(&on_x), Some(format!("Frame {id} x")));
        draw(&mut world, vec![key(Key::ArrowUp, Modifiers::NONE)]);
        draw(&mut world, vec![]);
        let nudged = layout(&mut world);
        let moved_x = nudged["frames"][0]["min"][0].as_f64().unwrap_or_default();
        assert!(moved_x > min_x, "{min_x} -> {nudged}");
        assert_eq!(nudged["frames"][0]["title"], "Locomotion");

        // A guide point on the clip's wire, then cleared.
        tab_to(
            &ctx,
            SIZE,
            "Add a guide point to the node's next wire",
            false,
            400,
            |ui| anim_graph_panel(ui, &mut world, None),
        );
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        draw(&mut world, vec![]);
        let guided = layout(&mut world);
        assert_eq!(guided["reroutes"].as_array().map(Vec::len), Some(1), "{guided}");
        assert_eq!(guided["reroutes"][0]["wire"]["child"], json!(ids[0]));
        assert_eq!(
            world
                .resource::<AnimEditor>()
                .ui
                .snarl
                .as_ref()
                .map(|s| s.wires().count()),
            Some(0),
            "the guided wire is drawn by the canvas, not snarl"
        );
        tab_to(
            &ctx,
            SIZE,
            "Clear the guide points of the node's wires",
            false,
            400,
            |ui| anim_graph_panel(ui, &mut world, None),
        );
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        draw(&mut world, vec![]);
        assert_eq!(layout(&mut world)["reroutes"].as_array().map(Vec::len), Some(0));

        let remove = format!("Remove frame {id}");
        tab_to(&ctx, SIZE, &remove, false, 400, |ui| {
            anim_graph_panel(ui, &mut world, None)
        });
        draw(&mut world, vec![key(Key::Enter, Modifiers::NONE)]);
        draw(&mut world, vec![]);
        assert_eq!(layout(&mut world)["frames"].as_array().map(Vec::len), Some(0));

        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_depth(),
            depth,
            "layout never reaches the undo stack"
        );
        assert_eq!(doc_text(&world), doc, "layout never reaches the graph");
    }

    #[test]
    fn log_05_removing_earlier_frame_does_not_steal_edit_focus_onto_next_row() {
        use crate::canvas_keys::test_input::{focused_name, frame, tab_to, text};
        use serde_json::json;
        let (mut world, _) = graph_world(&[("clip", [0.0, 0.0])]);
        let f1 = call(
            &mut world,
            "editor.anim_canvas_layout",
            json!({ "op": "add_frame", "title": "First", "min": [0.0, 0.0], "max": [120.0, 100.0] }),
        )["frame"]
            .as_u64()
            .expect("frame 1");
        let f2 = call(
            &mut world,
            "editor.anim_canvas_layout",
            json!({ "op": "add_frame", "title": "Second", "min": [200.0, 0.0], "max": [320.0, 100.0] }),
        )["frame"]
            .as_u64()
            .expect("frame 2");
        let ctx = egui::Context::default();
        let draw = |world: &mut World, events: Vec<egui::Event>| {
            frame(&ctx, SIZE, events, |ui| anim_graph_panel(ui, world, None))
        };
        draw(&mut world, vec![]);
        let title1 = format!("Frame {f1} title");
        let title2 = format!("Frame {f2} title");
        tab_to(&ctx, SIZE, &title1, false, 400, |ui| {
            anim_graph_panel(ui, &mut world, None)
        });
        assert_eq!(
            focused_name(&draw(&mut world, vec![])).as_deref(),
            Some(title1.as_str())
        );

        // Removing the first frame must not shift its widget id and active focus onto frame 2.
        call(
            &mut world,
            "editor.anim_canvas_layout",
            json!({ "op": "remove_frame", "frame": f1 }),
        );
        let after = draw(&mut world, vec![]);
        assert_ne!(
            focused_name(&after).as_deref(),
            Some(title2.as_str()),
            "removing frame {f1} must not transfer focus onto frame {f2}"
        );
        draw(&mut world, vec![text("CLOBBER")]);
        draw(&mut world, vec![]);
        let state = call(&mut world, "editor.anim_canvas_layout", json!({ "op": "get" }));
        assert_eq!(state["frames"][0]["title"], "Second");
    }

    #[test]
    fn log_05_wire_guide_controls_stay_visible_when_box_selection_excludes_selected_node() {
        use crate::canvas_keys::test_input::{frame, labels_of};
        use egui::accesskit::Role;
        use serde_json::json;
        let (mut world, ids) = graph_world(&[("clip", [0.0, 0.0]), ("root_motion", [240.0, 0.0])]);
        call(
            &mut world,
            "editor.anim_connect",
            json!({ "child": ids[0], "parent": ids[1], "slot": "0" }),
        );
        {
            let mut editor = world.resource_mut::<AnimEditor>();
            editor.ui.selected_node = Some(ids[0]);
            editor.ui.clipboard_selection = BTreeSet::from([ids[1]]);
        }
        let ctx = egui::Context::default();
        let update = frame(&ctx, SIZE, vec![], |ui| anim_graph_panel(ui, &mut world, None));
        let buttons = labels_of(&update, Role::Button);
        assert!(
            buttons
                .iter()
                .any(|b| b == "Add a guide point to the node's next wire"),
            "wire-guide controls must stay visible for selected_node in scope: {buttons:?}"
        );
    }

    /// A clip into blend `b1` (`a`), `b1` into blend `b2` (`a`), `b2` into the output; returns the
    /// world, `[clip, b1, b2]` and the canvas built from the model.
    fn wired_world() -> (World, [NodeId; 3], Snarl<CanvasNode>) {
        let (mut world, ids) = graph_world(&[
            ("clip", [0.0, 0.0]),
            ("blend", [200.0, 0.0]),
            ("blend", [400.0, 0.0]),
        ]);
        let [clip, b1, b2] = [ids[0], ids[1], ids[2]];
        {
            let mut editor = world.resource_mut::<AnimEditor>();
            let graph = &mut editor.docs.graph;
            graph.connect(clip, b1, "a").expect("clip into b1");
            graph.connect(b1, b2, "a").expect("b1 into b2");
            graph.set_output(&Scope::Root, Some(b2)).expect("output");
        }
        let snarl = build_snarl(&world.resource::<AnimEditor>().docs.graph, &Scope::Root, None);
        (world, [clip, b1, b2], snarl)
    }

    fn sid(snarl: &Snarl<CanvasNode>, node: CanvasNode) -> egui_snarl::NodeId {
        snarl
            .nodes_ids_data()
            .find(|(_, n)| n.value == node)
            .map(|(id, _)| id)
            .unwrap_or_else(|| panic!("{node:?} is on the canvas"))
    }

    /// LOG-08 on the animation canvas: a wire that would close a loop is refused as a cycle before
    /// release, a free input is allowed, and the pins' remotes come from the model.
    #[test]
    fn log08_anim_verdict_names_the_cycle_and_reads_remotes_from_the_model() {
        use crate::graph_kit::connect_feedback::CYCLE;
        let (world, [clip, b1, b2], snarl) = wired_world();
        let model = &world.resource::<AnimEditor>().docs.graph;
        let out = |n: NodeId| OutPinId {
            node: sid(&snarl, CanvasNode::Node(n)),
            output: 0,
        };
        let inp = |n: NodeId, input: usize| InPinId {
            node: sid(&snarl, CanvasNode::Node(n)),
            input,
        };
        let refusal = anim_verdict(model, &snarl, out(b2), inp(b1, 1)).expect_err("b2 already reads b1");
        assert_eq!(refusal.reason, CYCLE, "{}", refusal.message);
        assert!(anim_verdict(model, &snarl, out(clip), inp(b2, 1)).is_ok());
        let wires = model_wires(model, &Scope::Root, &BTreeSet::new());
        assert_eq!(
            remotes_of(&snarl, &wires, PinKey::In(inp(b1, 0))),
            vec![PinKey::Out(out(clip))]
        );
        let output = InPinId {
            node: sid(&snarl, CanvasNode::Output),
            input: 0,
        };
        assert_eq!(
            remotes_of(&snarl, &wires, PinKey::Out(out(b1))),
            vec![PinKey::In(inp(b2, 0))]
        );
        assert_eq!(
            remotes_of(&snarl, &wires, PinKey::In(output)),
            vec![PinKey::Out(out(b2))]
        );
        assert!(remotes_of(&snarl, &wires, PinKey::In(inp(b2, 1))).is_empty());
    }

    /// LOG-09 on the animation canvas: breaking a pin removes every wire on it in one undo step,
    /// the output sink included.
    #[test]
    fn log09_anim_break_pin_is_one_undo_step() {
        let (mut world, [clip, b1, b2], snarl) = wired_world();
        let depth = world.resource::<crate::command::UndoStack>().undo_depth();
        let wires = model_wires(
            &world.resource::<AnimEditor>().docs.graph,
            &Scope::Root,
            &BTreeSet::new(),
        );
        let out_b1 = PinKey::Out(OutPinId {
            node: sid(&snarl, CanvasNode::Node(b1)),
            output: 0,
        });
        let output = PinKey::In(InPinId {
            node: sid(&snarl, CanvasNode::Output),
            input: 0,
        });
        let mut broken = wires_on(&snarl, &wires, out_b1);
        broken.extend(wires_on(&snarl, &wires, output));
        assert_eq!(broken.len(), 2);
        apply_pending(&mut world, vec![unwire_edit("break wires", &Scope::Root, broken)]);
        let graph = &world.resource::<AnimEditor>().docs.graph;
        assert_eq!(graph.node(b2).expect("b2").inputs[0], None);
        assert_eq!(graph.scope_output(&Scope::Root), None);
        assert_eq!(
            graph.node(b1).expect("b1").inputs[0],
            Some(clip),
            "other wires stay"
        );
        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_depth(),
            depth + 1
        );
    }

    #[test]
    fn kib_editor_graph_interaction_anim_splice_is_one_undo() {
        let (mut world, [clip, b1, b2], _) = wired_world();
        let depth = world.resource::<crate::command::UndoStack>().undo_depth();
        apply_pending(
            &mut world,
            vec![PendingEdit::new("splice node", None, move |d| {
                splice_kind(
                    &mut d.graph,
                    "blend",
                    Scope::Root,
                    [100.0, 40.0],
                    clip,
                    CanvasNode::Node(b1),
                    0,
                )
                .map(|_| ())
            })],
        );
        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_depth(),
            depth + 1
        );
        let graph = &world.resource::<AnimEditor>().docs.graph;
        let spliced = graph
            .nodes
            .iter()
            .find(|(id, node)| node.kind.label() == "blend" && **id != b1 && **id != b2)
            .map(|(id, _)| *id)
            .expect("spliced blend");
        assert_eq!(graph.nodes[&spliced].inputs[0], Some(clip));
        assert_eq!(graph.nodes[&b1].inputs[0], Some(spliced));
        assert!(crate::command::undo_world(&mut world));
        let graph = &world.resource::<AnimEditor>().docs.graph;
        assert_eq!(graph.nodes[&b1].inputs[0], Some(clip));
        assert!(!graph.nodes.contains_key(&spliced));
    }

    #[test]
    fn kib_editor_graph_interaction_anim_relink_is_one_undo() {
        let (mut world, [clip, b1, b2], _) = wired_world();
        let depth = world.resource::<crate::command::UndoStack>().undo_depth();
        apply_pending(
            &mut world,
            vec![PendingEdit::new("relink wire", None, move |d| {
                d.graph.connect(clip, b2, "1")
            })],
        );
        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_depth(),
            depth + 1
        );
        let graph = &world.resource::<AnimEditor>().docs.graph;
        assert_eq!(graph.nodes[&b1].inputs[0], None);
        assert_eq!(graph.nodes[&b2].inputs[1], Some(clip));
        assert_eq!(graph.nodes[&b2].inputs[0], Some(b1));
        assert!(crate::command::undo_world(&mut world));
        let graph = &world.resource::<AnimEditor>().docs.graph;
        assert_eq!(graph.nodes[&b1].inputs[0], Some(clip));
        assert_eq!(graph.nodes[&b2].inputs[1], None);
    }

    #[test]
    fn kib_editor_graph_interaction_anim_drop_is_one_undo() {
        let (mut world, ids) = graph_world(&[("blend", [0.0, 0.0])]);
        let depth = world.resource::<crate::command::UndoStack>().undo_depth();
        let before = world.resource::<AnimEditor>().docs.graph.nodes.len();
        apply_pending(
            &mut world,
            vec![PendingEdit::new("drop clip", None, |d| {
                drop_graph_clip(&mut d.graph, &Scope::Root, "assets/anim/Walk.cooked")
            })],
        );
        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_depth(),
            depth + 1
        );
        let graph = &world.resource::<AnimEditor>().docs.graph;
        assert_eq!(graph.nodes.len(), before + 1);
        let clip = graph
            .nodes
            .values()
            .find_map(|node| match &node.kind {
                NodeKind::Clip(clip) => Some(clip.clip.as_str()),
                _ => None,
            })
            .expect("clip node");
        assert_eq!(clip, "Walk");
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(world.resource::<AnimEditor>().docs.graph.nodes.len(), before);
        assert!(!ids.is_empty());
    }

    #[test]
    fn a_dropped_clip_keeps_a_name_outside_ascii() {
        assert_eq!(clip_stem("assets/anim/歩行.cooked"), "歩行");
        assert_eq!(clip_stem("assets/anim/café.COOKED"), "café");
        assert_eq!(clip_stem("assets/anim/Walk.cooked"), "Walk");
        assert_eq!(clip_stem("assets/anim/café"), "café");
    }
}
