// SPDX-License-Identifier: MPL-2.0
//! The Logic Graph panel (`Panel::LogicGraph`, spec 102 § 6): the egui-snarl canvas, the palette
//! (events, conditions, actions), the inspector of the selected node, the issues list and the live
//! view. The panel reads the document while drawing and collects [`PanelEdit`]s, applied after the
//! frame: every gesture becomes one [`super::edit`] call (one undo step; a node drag coalesces into
//! one step per node).

use std::collections::{BTreeMap, BTreeSet};

use egui_snarl::ui::{AnyPins, PinInfo, SnarlStyle, SnarlViewer, SnarlWidget};
use egui_snarl::{InPin, InPinId, OutPin, OutPinId, Snarl};
use regia_ai::logic::{Binding, LogicEvent};
use regia_ai::logic_edit::{
    CondMode, LogicGraphDoc, LogicIssue, LogicNodeKind, LogicOp, LogicSeverity, NodeId,
};
use regia_ai::state_tree::{Condition, Literal};
use regia_ecs::prelude::*;

use super::breakpoints::{BreakpointChange, BreakpointKind};
use super::variables::{VarScope, VarType, VariableEdit};
use super::watch::{ScopeSnapshot, WatchItem};
use super::{LiveView, LogicEditor, RuleActivity};

use crate::graph_kit::{clipboard as clip, tabs};
use clip::Editor as _;

mod binding_ui;
mod condition_ui;

/// Each wired node's rule name and, for an action, its index in the chain.
pub type NodeOwners = BTreeMap<NodeId, (String, Option<usize>)>;

/// Panel UI state (not undoable).
#[derive(Default)]
pub struct PanelState {
    pub(super) clipboard_selection: BTreeSet<NodeId>,
    pub(super) clipboard_box: BTreeSet<NodeId>,
    pub(super) clipboard_at: clip::Point,
    snarl: Option<Snarl<NodeId>>,
    /// `(session-independent revision, path)` the canvas was built for.
    snarl_rev: Option<u64>,
    /// The path typed for "New…".
    new_path: String,
    /// The path typed for "Open…".
    open_path: String,
    /// Draft RON text of inspector fields, by `(node, field)`.
    drafts: BTreeMap<(NodeId, String), String>,
    /// A new parameter name being typed for the selected action.
    new_key: String,
    /// The issues of the document revision they were computed for (validation compiles every rule,
    /// so it runs once per edit, not once per frame).
    issues: Option<(u64, std::sync::Arc<Vec<LogicIssue>>)>,
    /// Each wired node's rule and action index, for the revision they were computed for.
    owners: Option<(u64, std::sync::Arc<NodeOwners>)>,
    /// The palette's task docs and each rule's sentence, for the document and catalog revisions
    /// they were read at.
    docs: Option<((u64, u64), std::sync::Arc<PanelDocs>)>,
    /// The palette's search text.
    search: String,
    /// The search text of a dropped wire's menu.
    wire_search: String,
    /// A node to frame on the canvas on the next draw (a Problems link, Go to).
    frame: Option<NodeId>,
    /// Bumped by each framing: the canvas id changes so egui-snarl fits the view again.
    frame_epoch: u64,
    /// The node the Nodes list's focused row stands for (KI-ED-078): the canvas asks for its focus ring.
    ring: Option<NodeId>,
    /// The node whose canvas frame got the focus ring in the last frame (`node_frame` ran for it).
    ring_applied: Option<NodeId>,
    /// The bottom-left tab.
    tab: BottomTab,
    /// Which `scene.resolve_entity` nodes resolve in the edit world (the node title and badge).
    resolve: super::drop::ResolveCache,
    /// When (`input.time`) the resolve cache was last refreshed without an edit.
    resolve_at: f64,
    /// Where the canvas drew each pin this pass (graph space, by snarl pin id).
    pins: crate::graph_kit::overlay::SharedPins,
    /// Live connect feedback and the pin modifiers (LOG-08, LOG-09).
    feedback: crate::graph_kit::connect_feedback::ConnectFeedback,
    /// The frame (`cumulative_frame_nr`) debugger edits were last taken in: egui may run the
    /// panel twice in one frame, and a breakpoint toggle must happen once.
    debug_frame: Option<u64>,
    /// Drafts of the Variables list (rename fields, new names, defaults), by field.
    var_drafts: BTreeMap<String, String>,
    /// The type a new local gets.
    new_local_type: Option<VarType>,
    /// The Watch list's add field.
    watch_draft: String,
    /// The evaluate box.
    eval_draft: String,
    /// The Nodes list beside the canvas: its keyboard route (FU-5, ADR-8628).
    keys: crate::canvas_keys::GraphKeys,
    /// The node the Nodes list's focus belongs to (the focus follows it when rows move).
    keys_node: Option<NodeId>,
    /// Where the canvas drew nodes and pins in the last pass (the wire hover test).
    geometry: PinGeometry,
    /// The pickers' lists, for the `(document, binding catalog)` revisions they were built for.
    bindings: Option<((u64, u64), std::sync::Arc<binding_ui::BindingView>)>,
    /// The type name typed for "New handler".
    handler_name: String,
    canvas_doc: Option<(u64, bool, std::sync::Arc<LogicGraphDoc>)>,
    variable_rows: Option<(u64, std::sync::Arc<Vec<super::variables::VarRow>>)>,
    variable_row: usize,
    variable_focus: Option<usize>,
}

impl PanelState {
    /// Drops the cached issues (the binding catalog changed, so task checks may differ).
    pub(super) fn forget_canvas(&mut self) {
        self.snarl_rev = None;
    }

    pub(super) fn forget_issues(&mut self) {
        self.issues = None;
    }
}

/// The bottom-left tabs of the panel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BottomTab {
    /// The issues list.
    #[default]
    Issues,
    /// The Breakpoints list.
    Breakpoints,
    /// The Variables list.
    Variables,
    /// The Watch list.
    Watch,
    /// The last Find usages answer (P-183).
    Usages,
}

impl BottomTab {
    const ALL: [(Self, &'static str); 5] = [
        (Self::Issues, "Issues"),
        (Self::Breakpoints, "Breakpoints"),
        (Self::Variables, "Variables"),
        (Self::Watch, "Watch"),
        (Self::Usages, "Usages"),
    ];
}

impl PanelState {
    /// Frames `node` on the canvas on the next draw.
    pub fn frame_node(&mut self, node: NodeId) {
        self.frame = Some(node);
    }

    /// Shows a bottom-left tab.
    pub fn show_tab(&mut self, tab: BottomTab) {
        self.tab = tab;
    }

    /// The bottom-left tab shown.
    #[must_use]
    pub fn tab(&self) -> BottomTab {
        self.tab
    }

    /// Gives the keyboard focus to `node`'s row of the Nodes list on the next draw, as Tab to that
    /// row does (`editor.logic_goto_node { focus: true }`, ADR-10939). Returns false when `doc` has
    /// no such node.
    pub fn focus_nodes_row(&mut self, doc: &LogicGraphDoc, node: NodeId) -> bool {
        let Some(row) = doc.nodes.keys().position(|id| *id == node) else {
            return false;
        };
        self.keys.list.focus(row);
        self.keys_node = Some(node);
        true
    }

    /// The node the canvas drew the keyboard focus ring around in the last frame: the node of the
    /// Nodes list's focused row (`None` while no row has the focus).
    #[must_use]
    pub fn focus_ring_node(&self) -> Option<NodeId> {
        self.ring_applied
    }

    /// How many times the canvas was framed on a node (a Problems link, Go to, Enter in the Nodes
    /// list): each framing draws the canvas under a fresh id.
    #[must_use]
    pub fn frame_epoch(&self) -> u64 {
        self.frame_epoch
    }

    /// Whether the Nodes list's **Connect…** form is open.
    #[must_use]
    pub fn connect_open(&self) -> bool {
        self.keys.connect.is_some()
    }
}

/// The row (and accessible) name of node `id` in the Nodes list: its canvas title and its id, so
/// two nodes with one title (two `Always` conditions) still read apart.
#[must_use]
pub fn node_row_name(id: NodeId, kind: &LogicNodeKind) -> String {
    format!("{} (#{id})", node_title(kind))
}

/// The node a **Connect…** target names: a row name ([`node_row_name`]), an id (`#3` or `3`), or a
/// canvas title only one node has (case-insensitive). `None` when nothing or more than one node
/// matches.
#[must_use]
pub fn find_node(doc: &LogicGraphDoc, text: &str) -> Option<NodeId> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some((&id, _)) = doc
        .nodes
        .iter()
        .find(|(id, n)| node_row_name(**id, &n.kind) == text)
    {
        return Some(id);
    }
    if let Ok(id) = text.trim_start_matches('#').parse::<NodeId>() {
        return doc.nodes.contains_key(&id).then_some(id);
    }
    let lower = text.to_lowercase();
    let mut titled = doc
        .nodes
        .iter()
        .filter(|(_, n)| node_title(&n.kind).to_lowercase() == lower)
        .map(|(id, _)| *id);
    match (titled.next(), titled.next()) {
        (Some(id), None) => Some(id),
        _ => None,
    }
}

/// The palette entries the Nodes list offers after node `from` (what its output may feed), as
/// `"Group: label"`, filtered by `filter` with the canvas search's scorer.
#[must_use]
pub fn kinds_after(
    doc: &LogicGraphDoc,
    tasks: &[String],
    from: NodeId,
    filter: &str,
) -> Vec<(String, LogicOp)> {
    let wire = Some(WireFrom::Output(from));
    let entries = if filter.trim().is_empty() {
        palette(tasks)
            .into_iter()
            .filter(|(group, _, _)| accepts(doc, group, wire))
            .collect()
    } else {
        palette_search(doc, tasks, filter, wire)
    };
    entries
        .into_iter()
        .map(|(group, label, op)| (format!("{group}: {label}"), op))
        .collect()
}

/// Each node a rule reaches: its rule name and, for an action, its index in the chain.
#[must_use]
pub fn node_owners(doc: &LogicGraphDoc) -> NodeOwners {
    let mut out = BTreeMap::new();
    for chain in doc.chains() {
        let Some(rule) = doc.rule_name(chain.event) else {
            continue;
        };
        out.insert(chain.event, (rule.to_string(), None));
        for id in &chain.conditions {
            out.insert(*id, (rule.to_string(), None));
        }
        for (i, id) in chain.actions.iter().enumerate() {
            out.insert(*id, (rule.to_string(), Some(i)));
        }
    }
    out
}

/// A change the panel asks for while drawing.
#[derive(Debug, Clone, PartialEq)]
pub enum PanelEdit {
    /// Structural ops as one undo step (`label`, merge key, ops).
    Ops(String, Option<String>, Vec<LogicOp>),
    /// Select a node (or clear).
    Select(Option<NodeId>),
    /// Toggle one node in the graph selection.
    ToggleNode(NodeId),
    /// Replace the graph selection with the nodes inside the drag rectangle.
    SelectNodes(BTreeSet<NodeId>),
    /// Watch a play-world graph (entity bits).
    Watch(Option<u64>),
    /// Pause, resume or step the watched graph (applied by the next pump).
    Control(super::LiveControl),
    /// Save the graph.
    Save,
    /// Open a file.
    Open(String),
    /// Start a new graph.
    New(String),
    /// Change a breakpoint (ADR-8021).
    Breakpoint(BreakpointKind, String, BreakpointChange),
    /// Select a node and frame it on the canvas.
    GoToNode(NodeId),
    /// A Variables list change (one undo step).
    Variable(VariableEdit),
    /// Place a variable read or assignment at a canvas point.
    VariableNode(VarScope, String, bool, [f32; 2]),
    /// Promote an action data input to a local.
    PromoteInput(NodeId, String),
    /// Use a transient starter event, optionally wired to a node.
    Starter(usize, Option<NodeId>),
    /// Use a hint with a newly chosen palette node in one command.
    StarterAdd(usize, LogicOp, [f32; 2]),
    /// Pin an entry to the Watch list.
    WatchAdd(WatchItem),
    /// Unpin a Watch list entry.
    WatchRemove(WatchItem),
    /// Turn the Watch list's Live refresh on or off.
    WatchLive(bool),
    /// Where the debugger looks for running graphs (view state, not undoable).
    DebugTarget(super::remote::DebugTarget),
    /// Evaluate an expression against the paused graph.
    Evaluate(String),
    /// Find usages of an event, key or parameter across the project (P-183).
    FindUsages(super::usages::UsageQuery),
    /// Open row `n` of the last Find usages answer.
    OpenUsage(usize),
    /// Rescan the binding catalog (the game code's tasks, the project's events; ADR-13127).
    RescanBindings,
    /// Something dropped on the canvas: on a node or at a canvas position (`editor.logic_drop`).
    Drop(super::drop::DropSource, Option<NodeId>, [f32; 2]),
    /// Write a handler stub named `.1` in the game code, point action `.0` at it and open the code
    /// editor there (COD-03, ADR-13127).
    NewHandler(NodeId, String),
}

/// The pin color of a node kind (events amber, conditions sky, actions green; Okabe-Ito hues).
#[must_use]
pub fn kind_color(kind: &LogicNodeKind) -> egui::Color32 {
    match kind {
        LogicNodeKind::Event { .. } => egui::Color32::from_rgb(230, 159, 0),
        LogicNodeKind::Condition { .. } => egui::Color32::from_rgb(86, 180, 233),
        LogicNodeKind::Action { .. } => egui::Color32::from_rgb(0, 158, 115),
    }
}

/// The header color of a rule's live activity.
#[must_use]
pub fn activity_color(activity: RuleActivity) -> egui::Color32 {
    match activity {
        RuleActivity::Fired => egui::Color32::from_rgb(40, 120, 70),
        RuleActivity::Matched => egui::Color32::from_rgb(120, 110, 40),
        RuleActivity::Rejected => egui::Color32::from_rgb(90, 90, 100),
        RuleActivity::Failed => egui::Color32::from_rgb(150, 50, 45),
    }
}

/// A short label for a node: the rule and event, the condition, or the task.
#[must_use]
pub fn node_title(kind: &LogicNodeKind) -> String {
    match kind {
        LogicNodeKind::Event { rule, event, .. } => format!("{rule}: {}", event_label(event)),
        LogicNodeKind::Condition { condition } => {
            let mode = match CondMode::of(condition) {
                CondMode::All => "all",
                CondMode::Any => "any",
                CondMode::Not => "not",
                CondMode::Leaf => "if",
            };
            format!("{mode} {}", short_ron(condition))
        }
        LogicNodeKind::Action { task, .. } => task.clone(),
    }
}

fn event_label(event: &LogicEvent) -> String {
    match event {
        LogicEvent::Start => "Start".into(),
        LogicEvent::Timer {
            every_ticks,
            jitter_ticks,
        } => format!("Timer {every_ticks}+{jitter_ticks}"),
        LogicEvent::BlackboardChanged { key } => format!("Changed {key}"),
        LogicEvent::EntityEvent(name) => format!("Event {name}"),
        LogicEvent::OnSequenceMarker { marker, .. } => format!("Marker {marker}"),
        LogicEvent::OnNetMessage { message } => format!("Net {message}"),
        LogicEvent::InputAction { action } => format!("Input {action}"),
    }
}

fn short_ron<T: serde::Serialize>(value: &T) -> String {
    let text = ron::to_string(value).unwrap_or_default();
    if text.chars().count() > 40 {
        let cut: String = text.chars().take(38).collect();
        format!("{cut}…")
    } else {
        text
    }
}

/// The canvas of a document: one snarl node per document node at its position, one wire per
/// document wire (output 0 → input 0).
#[must_use]
pub fn build_snarl(doc: &LogicGraphDoc) -> Snarl<NodeId> {
    let mut snarl = Snarl::new();
    let mut map = BTreeMap::new();
    for (id, node) in &doc.nodes {
        map.insert(*id, snarl.insert_node(egui::pos2(node.pos[0], node.pos[1]), *id));
    }
    for (from, to) in &doc.wires {
        if let (Some(&a), Some(&b)) = (map.get(from), map.get(to)) {
            snarl.connect(OutPinId { node: a, output: 0 }, InPinId { node: b, input: 0 });
        }
    }
    snarl
}

/// Reads a canvas back into `doc`: positions and wires come from the canvas, everything else from
/// `doc` (the inverse of [`build_snarl`]).
#[must_use]
pub fn doc_from_snarl(snarl: &Snarl<NodeId>, doc: &LogicGraphDoc) -> LogicGraphDoc {
    let mut out = doc.clone();
    for (_, pos, id) in snarl.nodes_pos_ids() {
        if let Some(node) = out.nodes.get_mut(id) {
            node.pos = [pos.x, pos.y];
        }
    }
    out.wires = snarl
        .wires()
        .filter_map(|(from, to)| Some((*snarl.get_node(from.node)?, *snarl.get_node(to.node)?)))
        .collect();
    out
}

/// The ops a canvas drag of a wire from `from` onto `to` makes: free both pins first (a pin takes
/// one wire; the new one replaces), then connect. Pin types are checked when the ops apply.
#[must_use]
pub fn connect_ops(doc: &LogicGraphDoc, from: NodeId, to: NodeId) -> Vec<LogicOp> {
    let mut ops = Vec::new();
    if let Some(&old) = doc.wires.get(&from) {
        ops.push(LogicOp::Disconnect { from, to: old });
    }
    if let Some(old) = doc.wire_into(to)
        && old != from
    {
        ops.push(LogicOp::Disconnect { from: old, to });
    }
    ops.push(LogicOp::Connect { from, to });
    ops
}

/// The palette: what "Add" offers, grouped events / conditions / actions.
#[must_use]
pub fn palette(tasks: &[String]) -> Vec<(&'static str, String, LogicOp)> {
    let event = |label: &str, event: LogicEvent| {
        (
            "Events",
            label.to_string(),
            LogicOp::AddEvent {
                rule: String::new(),
                event,
                priority: 0,
                cooldown_ticks: 0,
                id: None,
                at: None,
            },
        )
    };
    let cond = |label: &str, condition: Condition| {
        (
            "Conditions",
            label.to_string(),
            LogicOp::AddCondition {
                condition,
                id: None,
                at: None,
            },
        )
    };
    let mut out = vec![
        event("Start", LogicEvent::Start),
        event(
            "Timer",
            LogicEvent::Timer {
                every_ticks: 60,
                jitter_ticks: 0,
            },
        ),
        event(
            "Blackboard changed",
            LogicEvent::BlackboardChanged { key: "key".into() },
        ),
        event("Entity event", LogicEvent::EntityEvent("event".into())),
        // The sequencer and input arms (spec 102 § 13 P3, ADR-10294): `regia::logic_bridge` raises
        // them from a sequence the graph started and from a possessed or listening entity's input.
        event(
            "Sequence marker",
            LogicEvent::OnSequenceMarker {
                sequence: "sequence.seq.ron".into(),
                marker: "marker".into(),
            },
        ),
        event(
            "Input action",
            LogicEvent::InputAction {
                action: "action".into(),
            },
        ),
        event(
            "Net message",
            LogicEvent::OnNetMessage {
                message: "message".into(),
            },
        ),
    ];
    // The match session's events (GR-7.6): an entity event named `match.<kind>`, routed by
    // `regia::logic_bridge` to graphs on a `MatchEventListener` and on the entities involved.
    for kind in regia_framework::rules::MATCH_EVENT_KINDS {
        out.push(event(
            format!("Match: {kind}").as_str(),
            LogicEvent::EntityEvent(format!("match.{kind}")),
        ));
    }
    out.extend([
        cond("Always", Condition::Always),
        cond("Key", Condition::Key("key".into())),
        cond("Has", Condition::Has("key".into())),
        cond(
            "Compare",
            Condition::Compare {
                key: "key".into(),
                op: regia_ai::state_tree::CompareOp::Gt,
                value: 0.0,
            },
        ),
        cond(
            "Text",
            Condition::Text {
                key: "key".into(),
                value: String::new(),
            },
        ),
        cond("All", Condition::All(Vec::new())),
        cond("Any", Condition::Any(Vec::new())),
        cond("Not", Condition::Not(Box::new(Condition::Always))),
    ]);
    for task in tasks {
        out.push((
            "Actions",
            task.clone(),
            LogicOp::AddAction {
                task: task.clone(),
                // An integration action starts with its parameters (ADR-10294).
                set: regia_ai::logic::integration_action(task)
                    .map(regia_ai::logic::LogicActionTemplate::set)
                    .unwrap_or_default(),
                id: None,
                at: None,
            },
        ));
    }
    out
}

/// The pin a wire was dragged from when a search opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireFrom {
    /// The output of this node: the new node takes the wire on its input.
    Output(NodeId),
    /// The input of this node: the new node drives it from its output.
    Input(NodeId),
}

/// Whether a palette group can take a wire dragged from `from` (`None`: any group). Chains run
/// event → conditions → actions: an event's or a condition's output feeds a condition or an
/// action, an action's output only an action; a condition's input is fed by an event or a
/// condition, an action's by anything.
#[must_use]
pub fn accepts(doc: &LogicGraphDoc, group: &str, from: Option<WireFrom>) -> bool {
    let kind = |id: NodeId| doc.nodes.get(&id).map(|n| &n.kind);
    match from {
        None => true,
        Some(WireFrom::Output(id)) => match kind(id) {
            Some(LogicNodeKind::Action { .. }) => group == "Actions",
            Some(_) => group != "Events",
            None => false,
        },
        Some(WireFrom::Input(id)) => match kind(id) {
            Some(LogicNodeKind::Condition { .. }) => group != "Actions",
            Some(LogicNodeKind::Action { .. }) => true,
            _ => false,
        },
    }
}

/// The palette entries matching `query` (fuzzy: the canvas search's scorer, over "group label"),
/// best first and ties in palette order, filtered to the groups that can take a wire dragged
/// from `from`.
#[must_use]
pub fn palette_search(
    doc: &LogicGraphDoc,
    tasks: &[String],
    query: &str,
    from: Option<WireFrom>,
) -> Vec<(&'static str, String, LogicOp)> {
    crate::graph_kit::search::rank(
        palette(tasks),
        query,
        |(group, _, _)| accepts(doc, group, from),
        |(group, label, _)| vec![label.clone(), format!("{group} {label}")],
    )
}

/// The ops that add palette entry `op` at `at`, wired to the pin a wire was dragged from (one undo
/// step): from an output the new node takes the wire on its input (the output's old wire goes), into
/// an input the new node drives it (the input's old wire goes).
#[must_use]
pub fn add_wired_ops(
    doc: &LogicGraphDoc,
    op: &LogicOp,
    at: [f32; 2],
    from: Option<WireFrom>,
) -> Vec<LogicOp> {
    let id = doc.next_id;
    let mut ops = Vec::new();
    match from {
        Some(WireFrom::Output(from)) => {
            if let Some(&old) = doc.wires.get(&from) {
                ops.push(LogicOp::Disconnect { from, to: old });
            }
            ops.push(placed(doc, op, at));
            ops.push(LogicOp::Connect { from, to: id });
        }
        Some(WireFrom::Input(to)) => {
            if let Some(old) = doc.wire_into(to) {
                ops.push(LogicOp::Disconnect { from: old, to });
            }
            ops.push(placed(doc, op, at));
            ops.push(LogicOp::Connect { from: id, to });
        }
        None => ops.push(placed(doc, op, at)),
    }
    ops
}

/// The ops that splice palette entry `op` into the wire `from → to` at `at` (one undo step).
///
/// The new node takes `from`'s wire on its input and drives `to` from its output. `from`'s old
/// wire is removed in the same batch. The new node's id is the document's `next_id`, the same
/// id [`add_wired_ops`] captures.
#[must_use]
pub fn splice_ops(doc: &LogicGraphDoc, op: &LogicOp, at: [f32; 2], from: NodeId, to: NodeId) -> Vec<LogicOp> {
    let id = doc.next_id;
    vec![
        LogicOp::Disconnect { from, to },
        placed(doc, op, at),
        LogicOp::Connect { from, to: id },
        LogicOp::Connect { from: id, to },
    ]
}

/// A palette op placed at `at`; a new event gets a free rule name.
fn placed(doc: &LogicGraphDoc, op: &LogicOp, at: [f32; 2]) -> LogicOp {
    let mut op = op.clone();
    match &mut op {
        LogicOp::AddEvent { rule, at: a, .. } => {
            let mut n = doc.rules.len() + 1;
            while doc.find_rule(&format!("rule_{n}")).is_some() {
                n += 1;
            }
            *rule = format!("rule_{n}");
            *a = Some(at);
        }
        LogicOp::AddCondition { at: a, .. } | LogicOp::AddAction { at: a, .. } => *a = Some(at),
        _ => {}
    }
    op
}

/// What the panel reads from task docs (spec 143 § 4.3): each palette task's doc and each rule
/// head's sentence.
#[derive(Default)]
struct PanelDocs {
    tasks: BTreeMap<String, regia_ai::TaskDoc>,
    sentences: BTreeMap<NodeId, String>,
}

struct Viewer<'a> {
    doc: &'a LogicGraphDoc,
    tasks: &'a [String],
    sentences: &'a BTreeMap<NodeId, String>,
    errors: &'a BTreeMap<NodeId, String>,
    live: Option<&'a LiveView>,
    owners: &'a NodeOwners,
    selected: Option<NodeId>,
    picked: &'a BTreeSet<NodeId>,
    transform: egui::emath::TSTransform,
    edits: &'a mut Vec<PanelEdit>,
    /// The open graph's rule and event breakpoints (empty while it has no path).
    breakpoints: &'a super::breakpoints::GraphBreakpoints,
    /// The watched graph's scope snapshot (hover values).
    snapshot: Option<&'a ScopeSnapshot>,
    /// Pulsing wires.
    pulse: &'a super::watch::Pulse,
    /// The pulse color (theme token `accents.active`).
    pulse_color: egui::Color32,
    hint_fill: egui::Color32,
    hint_color: egui::Color32,
    hints: [bool; 2],
    /// Whether debugger edits may be taken this pass (once per frame).
    fresh: bool,
    /// The search text of a dropped wire's menu.
    wire_search: &'a mut String,
    /// The node whose Nodes-list row has the keyboard focus: its canvas node gets the focus ring
    /// (KI-ED-078).
    focused: Option<NodeId>,
    /// The focus ring's color (`canvas_keys::focus_color`).
    focus_color: egui::Color32,
    /// Set to the node whose frame got the ring.
    ring_applied: &'a mut Option<NodeId>,
    /// Where the canvas drew nodes and pins this pass (the wire hover test).
    geometry: &'a mut PinGeometry,
    /// Which `scene.resolve_entity` nodes resolve in the edit world.
    resolve: &'a super::drop::ResolveCache,
    /// Records each pin's center for the connect feedback.
    pins: &'a crate::graph_kit::overlay::SharedPins,
    /// SpaceMouse View2D motion for this frame's canvas pass.
    spacemouse: Option<crate::spacemouse_panes::CanvasMotion>,
}

/// Where the canvas drew each node and pin row this pass, in the canvas layer's coordinates, and
/// the pointer there: the wire hover test reads it after the canvas is drawn (the canvas widget
/// reports no hovered wire).
#[derive(Debug, Clone, Default)]
pub struct PinGeometry {
    /// The canvas layer and its transform from screen coordinates.
    layer: Option<(egui::LayerId, egui::emath::TSTransform)>,
    /// The pointer in the canvas layer.
    pointer: Option<egui::Pos2>,
    /// Each node's frame.
    nodes: BTreeMap<NodeId, egui::Rect>,
    /// Each node's in pin row (vertical center).
    inputs: BTreeMap<NodeId, f32>,
    /// Each node's out pin row (vertical center).
    outputs: BTreeMap<NodeId, f32>,
}

/// How far from a wire (canvas points at zoom 1) the pointer still hovers it.
pub const WIRE_HOVER_DISTANCE: f32 = 6.0;

impl PinGeometry {
    /// Starts a canvas pass.
    fn begin(&mut self) {
        self.layer = None;
        self.pointer = None;
        self.nodes.clear();
        self.inputs.clear();
        self.outputs.clear();
    }

    /// Records the canvas layer and the pointer in it (from any node callback's `ui`).
    fn note_layer(&mut self, ui: &egui::Ui) {
        if self.layer.is_some() {
            return;
        }
        let layer = ui.layer_id();
        let from_global = ui.ctx().layer_transform_from_global(layer).unwrap_or_default();
        self.layer = Some((layer, from_global));
        self.pointer = ui.ctx().pointer_hover_pos().map(|p| from_global * p);
    }

    /// The node under the pointer, if any.
    #[must_use]
    pub fn node_at_pointer(&self) -> Option<NodeId> {
        let pointer = self.pointer?;
        self.nodes
            .iter()
            .find(|(_, r)| r.contains(pointer))
            .map(|(id, _)| *id)
    }

    /// The wire under the pointer: `(from, to)` of `wires`, nearest first, within
    /// [`WIRE_HOVER_DISTANCE`] (scaled with the zoom) of the Bézier the canvas draws.
    /// `None` while the pointer is over a node.
    #[must_use]
    pub fn hovered_wire(&self, wires: &BTreeMap<NodeId, NodeId>) -> Option<(NodeId, NodeId)> {
        let pointer = self.pointer?;
        if self.nodes.values().any(|r| r.contains(pointer)) {
            return None;
        }
        let scale = self
            .layer
            .map_or(1.0, |(_, t)| if t.scaling > 0.0 { 1.0 / t.scaling } else { 1.0 });
        let reach = WIRE_HOVER_DISTANCE * scale.max(1.0);
        let mut best: Option<(f32, (NodeId, NodeId))> = None;
        for (&from, &to) in wires {
            let (Some(a), Some(b), Some(ya), Some(yb)) = (
                self.nodes.get(&from),
                self.nodes.get(&to),
                self.outputs.get(&from),
                self.inputs.get(&to),
            ) else {
                continue;
            };
            let start = egui::pos2(a.right(), *ya);
            let end = egui::pos2(b.left(), *yb);
            let d = crate::graph_kit::bezier5::distance(pointer, start, end);
            if d <= reach && best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, (from, to)));
            }
        }
        best.map(|(_, wire)| wire)
    }
}

/// The document wire under `at` (graph space), using the pins the canvas recorded this frame.
fn logic_wire_under(
    doc: &LogicGraphDoc,
    pins: &crate::graph_kit::overlay::SharedPins,
    snarl: &Snarl<NodeId>,
    at: egui::Pos2,
) -> Option<(NodeId, NodeId)> {
    use crate::graph_kit::overlay::PinKey;
    let recorded = crate::graph_kit::overlay::lock(pins).pins();
    let sids: BTreeMap<NodeId, egui_snarl::NodeId> =
        snarl.nodes_pos_ids().map(|(sid, _, id)| (*id, sid)).collect();
    let wires = doc.wires.iter().filter_map(|(&from, &to)| {
        let out = PinKey::Out(OutPinId {
            node: *sids.get(&from)?,
            output: 0,
        });
        let inp = PinKey::In(InPinId {
            node: *sids.get(&to)?,
            input: 0,
        });
        let a = crate::graph_kit::interaction::recorded_pos(&recorded, out)?;
        let b = crate::graph_kit::interaction::recorded_pos(&recorded, inp)?;
        Some(((from, to), a, b))
    });
    crate::graph_kit::interaction::wire_under(at, wires)
}

/// The live connect feedback over the canvas just drawn and the pin modifiers (LOG-08, LOG-09):
/// rings on the pins a dragged wire may land on and the reason a hovered pin refuses it; Alt +
/// click on a pin breaks its wire; a Command drag that picked a wire up and was released off a
/// pin removes it (on a pin the canvas's connect frees the old wire in the same step). Returns
/// whether picked-up wires were released (the canvas then rebuilds from the document).
fn wire_feedback(
    ctx: &egui::Context,
    doc: &LogicGraphDoc,
    revision: u64,
    snarl: &Snarl<NodeId>,
    to_global: egui::emath::TSTransform,
    state: &mut PanelState,
    edits: &mut Vec<PanelEdit>,
) -> bool {
    use crate::graph_kit::connect_feedback::PointerRead;
    use crate::graph_kit::overlay::PinKey;
    let pins = crate::graph_kit::overlay::lock(&state.pins).pins();
    let read = PointerRead::read(ctx);
    let ids: BTreeMap<egui_snarl::NodeId, NodeId> =
        snarl.nodes_pos_ids().map(|(sid, _, id)| (sid, *id)).collect();
    let sids: BTreeMap<NodeId, egui_snarl::NodeId> = ids.iter().map(|(sid, id)| (*id, *sid)).collect();
    let out_pin = |id: NodeId| {
        sids.get(&id)
            .map(|&node| PinKey::Out(OutPinId { node, output: 0 }))
    };
    let in_pin = |id: NodeId| sids.get(&id).map(|&node| PinKey::In(InPinId { node, input: 0 }));
    let remotes = |pin: PinKey| -> Vec<PinKey> {
        match pin {
            PinKey::In(p) => ids.get(&p.node).and_then(|&b| doc.wire_into(b)).and_then(out_pin),
            PinKey::Out(p) => ids
                .get(&p.node)
                .and_then(|b| doc.wires.get(b))
                .and_then(|&b| in_pin(b)),
        }
        .into_iter()
        .collect()
    };
    let verdict = |out: OutPinId, inp: InPinId| match (ids.get(&out.node), ids.get(&inp.node)) {
        (Some(&a), Some(&b)) => super::wires::connect_verdict(doc, a, b),
        _ => Ok(()),
    };
    if let Some(stroke) = crate::graph_kit::interaction::take_released_stroke(
        ctx,
        egui::Id::new("logic-wire-cut"),
        &read,
        to_global,
        &pins,
        remotes,
    ) {
        let ends = doc.wires.iter().filter_map(|(&from, &to)| {
            let out = out_pin(from)?;
            let inp = in_pin(to)?;
            let a = crate::graph_kit::interaction::recorded_pos(&pins, out)?;
            let b = crate::graph_kit::interaction::recorded_pos(&pins, inp)?;
            Some(((from, to), a, b))
        });
        let cut = crate::graph_kit::interaction::plan_cut(&stroke, ends);
        if !cut.is_empty() {
            let ops = cut
                .into_iter()
                .map(|(from, to)| LogicOp::Disconnect { from, to })
                .collect();
            edits.push(PanelEdit::Ops("cut wires".into(), None, ops));
        }
    }
    let mut relinked = false;
    if let Some(relink) =
        crate::graph_kit::interaction::take_released_relink(ctx, egui::Id::new("logic-wire-cut"), &read)
        && let Some((_old, (out, inp))) = crate::graph_kit::interaction::relink_pair(&relink)
        && let (Some(&from), Some(&to)) = (ids.get(&out.node), ids.get(&inp.node))
    {
        // Snarl's connect is its own undo. A relink replaces it with one disconnect-and-connect.
        edits.retain(|edit| !matches!(edit, PanelEdit::Ops(label, ..) if label == "connect"));
        let ops = connect_ops(doc, from, to);
        if !ops.is_empty() {
            edits.push(PanelEdit::Ops("relink wire".into(), None, ops));
            relinked = true;
        }
    }
    state
        .feedback
        .update(&read, to_global, revision, &pins, remotes, verdict);
    state.feedback.paint(ctx, to_global, &pins);
    if let Some(pin) = state.feedback.take_break(&read, to_global, &pins) {
        let (node, side) = match pin {
            PinKey::In(p) => (ids.get(&p.node), super::watch::PinSide::In),
            PinKey::Out(p) => (ids.get(&p.node), super::watch::PinSide::Out),
        };
        if let Some(&node) = node {
            let ops = super::wires::break_ops(doc, node, side);
            if !ops.is_empty() {
                edits.push(PanelEdit::Ops("break wires".into(), None, ops));
            }
        }
    }
    if relinked {
        return true;
    }
    let Some((yank, _)) = state.feedback.take_yank_release(&read, to_global, &pins) else {
        return false;
    };
    let connected = edits
        .iter()
        .any(|e| matches!(e, PanelEdit::Ops(label, ..) if label == "connect"));
    if !connected {
        let ops: Vec<LogicOp> = yank
            .wires()
            .into_iter()
            .filter_map(|(out, inp)| {
                let (from, to) = (*ids.get(&out.node)?, *ids.get(&inp.node)?);
                (doc.wires.get(&from) == Some(&to)).then_some(LogicOp::Disconnect { from, to })
            })
            .collect();
        if !ops.is_empty() {
            edits.push(PanelEdit::Ops("pick up wire".into(), None, ops));
        }
    }
    true
}

/// The tooltip of the wire under the pointer while a graph is watched: what the wire carries (its
/// source's out pin value).
fn wire_hover_ui(ctx: &egui::Context, editor: &LogicEditor, geometry: &PinGeometry) {
    let (live, snapshot) = (editor.live.as_ref(), editor.watches.snapshot.as_ref());
    if live.is_none() && snapshot.is_none() {
        return;
    }
    let Some((from, to)) = geometry.hovered_wire(&editor.doc.wires) else {
        return;
    };
    let Some(value) = super::watch::wire_value(&editor.doc, live, snapshot, from, to) else {
        return;
    };
    let Some(at) = ctx.pointer_hover_pos() else {
        return;
    };
    egui::Area::new(egui::Id::new(("logic-wire-hover", from, to)))
        .order(egui::Order::Tooltip)
        .fixed_pos(at + egui::vec2(14.0, 14.0))
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.label(format!("#{from} → #{to}"));
                pin_value_ui(ui, &value);
            });
        });
}

/// A pin or wire value's lines (the canvas tooltips and the Live section's Pin values).
fn pin_value_ui(ui: &mut egui::Ui, value: &super::watch::PinValue) {
    for line in value.lines() {
        ui.label(line);
    }
}

/// `a` mixed toward `b` by `t` (0..=1), per channel.
fn mix(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    egui::Color32::from_rgba_unmultiplied(
        ch(a.r(), b.r()),
        ch(a.g(), b.g()),
        ch(a.b(), b.b()),
        ch(a.a(), b.a()),
    )
}

impl Viewer<'_> {
    /// Pushes a debugger edit (breakpoints, watches): once per frame, see `PanelState::debug_frame`.
    fn debug_edit(&mut self, edit: PanelEdit) {
        if self.fresh {
            self.edits.push(edit);
        }
    }

    /// The wire color of a pin on the wire `from → to`: pulsing toward the theme's active accent.
    fn pulse_pin(&self, pin: PinInfo, from: NodeId, to: NodeId, base: egui::Color32) -> PinInfo {
        let strength = self.pulse.strength(from, to);
        if strength > 0.0 {
            let mut pin = pin;
            pin.wire_color = Some(mix(base, self.pulse_color, strength));
            pin
        } else {
            pin
        }
    }

    /// The menu of a dropped wire (or of a search started from a pin): a search box and the
    /// entries that can take the wire; picking one adds it wired (one undo step).
    fn wired_search_menu(&mut self, pos: egui::Pos2, ui: &mut egui::Ui, from: WireFrom) {
        ui.label(tr!("ed-logic-graph-editor-add-and-connect", "Add and connect"));
        // The toolkit's search list: the field takes the focus when the menu opens, so Tab
        // reaches the hits (review 3616 L5).
        let list = crate::graph_kit::search::SearchList {
            hint: "Search",
            spoken: "Search nodes to connect",
            max_hits: usize::MAX,
            max_height: 240.0,
            empty: None,
            width: None,
        };
        let (doc, tasks) = (self.doc, self.tasks);
        let hits = |query: &str| palette_search(doc, tasks, query, Some(from));
        let label = |(group, label, _): &(&'static str, String, LogicOp)| format!("{group}: {label}");
        if let Some((_, _, op)) = list.show(ui, self.wire_search, hits, label) {
            if let WireFrom::Output(id) = from
                && let Some(index) = self.hint_index(id)
            {
                self.edits.push(PanelEdit::StarterAdd(index, op, [pos.x, pos.y]));
                ui.close();
                return;
            }
            self.edits.push(PanelEdit::Ops(
                "add and connect".into(),
                None,
                add_wired_ops(self.doc, &op, [pos.x, pos.y], Some(from)),
            ));
            ui.close();
        }
    }

    fn hint_index(&self, id: NodeId) -> Option<usize> {
        super::starters::IDS
            .iter()
            .position(|hint| *hint == id)
            .filter(|index| self.hints[*index])
    }

    fn kind(&self, id: NodeId) -> Option<&LogicNodeKind> {
        self.doc.nodes.get(&id).map(|n| &n.kind)
    }

    /// A pin label's tooltip: the pin's value on the watched graph (only while one is watched).
    fn pin_hover(&self, label: egui::Response, id: NodeId, side: super::watch::PinSide) {
        if self.live.is_none() && self.snapshot.is_none() {
            return;
        }
        let (doc, live, snapshot) = (self.doc, self.live, self.snapshot);
        label.on_hover_ui(|ui| {
            if let Some(value) = super::watch::pin_value(doc, live, snapshot, id, side) {
                pin_value_ui(ui, &value);
            }
        });
    }

    /// The rule a node belongs to, for live coloring.
    fn rule_of(&self, id: NodeId) -> Option<(&str, Option<usize>)> {
        self.owners
            .get(&id)
            .map(|(rule, action)| (rule.as_str(), *action))
    }
}

impl SnarlViewer<NodeId> for Viewer<'_> {
    fn title(&mut self, node: &NodeId) -> String {
        self.kind(*node).map_or_else(|| "?".into(), node_title)
    }

    fn final_node_rect(
        &mut self,
        node: egui_snarl::NodeId,
        rect: egui::Rect,
        ui: &mut egui::Ui,
        snarl: &mut Snarl<NodeId>,
    ) {
        if let Some(id) = snarl.get_node(node).copied() {
            self.geometry.note_layer(ui);
            self.geometry.nodes.insert(id, rect);
        }
    }

    fn node_frame(
        &mut self,
        default: egui::Frame,
        node: egui_snarl::NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        snarl: &Snarl<NodeId>,
    ) -> egui::Frame {
        if snarl
            .get_node(node)
            .is_some_and(|id| self.hint_index(*id).is_some())
        {
            return default.fill(self.hint_fill);
        }
        // The keyboard focus ring of the Nodes list's focused row, on its canvas node.
        match snarl.get_node(node) {
            Some(id) if self.focused == Some(*id) => {
                *self.ring_applied = Some(*id);
                default.stroke(egui::Stroke::new(
                    crate::canvas_keys::FOCUS_RING_WIDTH,
                    self.focus_color,
                ))
            }
            _ => default,
        }
    }

    fn header_frame(
        &mut self,
        default: egui::Frame,
        node: egui_snarl::NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        snarl: &Snarl<NodeId>,
    ) -> egui::Frame {
        let Some(id) = snarl.get_node(node).copied() else {
            return default;
        };
        let Some(live) = self.live else {
            return default;
        };
        let Some((rule, action)) = self.rule_of(id) else {
            return default;
        };
        let Some(activity) = live.activity.get(rule).copied() else {
            return default;
        };
        // An action node lights up only if the chain reached it.
        let reached = match action {
            Some(i) => live.actions_started.get(rule).is_some_and(|last| i <= *last),
            None => true,
        };
        if reached {
            default.fill(activity_color(activity))
        } else {
            default
        }
    }

    fn show_header(
        &mut self,
        node: egui_snarl::NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<NodeId>,
    ) {
        let Some(id) = snarl.get_node(node).copied() else {
            return;
        };
        let mut title = self.title(&id);
        if let Some(index) = self.hint_index(id) {
            ui.weak(super::starters::label(index));
            if ui
                .button(tr!("ed-logic-graph-editor-starter-use", "Use event"))
                .clicked()
                && self.fresh
            {
                self.edits.push(PanelEdit::Starter(index, None));
            }
            return;
        }
        let resolved = self.resolve.get(id);
        if let Some(Some(name)) = resolved {
            // An entity reference shows the entity's name (LOG-07).
            title = name.to_string();
        }
        // The gutter dot of a rule head: a rule breakpoint (filled), disabled (ring), none (dim).
        if let Some(LogicNodeKind::Event { rule, .. }) = self.kind(id) {
            let rule = rule.clone();
            let bp = self.breakpoints.get(BreakpointKind::Rule, &rule).cloned();
            let (glyph, spoken) = match &bp {
                Some(b) if b.enabled => ("●", format!("Remove the breakpoint on rule {rule}")),
                Some(_) => ("◌", format!("Remove the disabled breakpoint on rule {rule}")),
                None => ("○", format!("Set a breakpoint on rule {rule}")),
            };
            if crate::a11y_audit::glyph_button(ui, glyph, &spoken).clicked() {
                let change = if bp.is_some() {
                    BreakpointChange::Remove
                } else {
                    BreakpointChange::Enable(true)
                };
                self.debug_edit(PanelEdit::Breakpoint(BreakpointKind::Rule, rule, change));
            }
        }
        let header = ui.selectable_label(
            self.selected == Some(id) || self.picked.contains(&id),
            format!("{title}  #{id}"),
        );
        // A rule head reads as its sentence (spec 143 § 4.3).
        let header = match self.sentences.get(&id) {
            Some(sentence) => header.on_hover_text(sentence.replace("**", "").replace('`', "")),
            None => header,
        };
        // A condition's live value while hovered (read from the paused or Live snapshot).
        let header = match (self.snapshot, self.kind(id)) {
            (Some(snapshot), Some(LogicNodeKind::Condition { .. })) => {
                let doc = self.doc;
                header.on_hover_ui(|ui| {
                    ui.label(super::watch::hover_value(Some(snapshot), doc, id).unwrap_or_default());
                })
            }
            _ => header,
        };
        if header.clicked() {
            self.edits.push(if ui.input(|input| input.modifiers.shift) {
                PanelEdit::ToggleNode(id)
            } else {
                PanelEdit::Select(Some(id))
            });
        }
        if let Some(err) = self.errors.get(&id) {
            // Spoken as the error, in the theme's error color (graph_kit::badges).
            crate::graph_kit::badges::badge(ui, crate::graph_kit::badges::Severity::Error, err);
        }
        if let Some(None) = resolved {
            let guid = super::drop::resolve_guid(self.doc, id).unwrap_or_default();
            let message = tr!(
                "ed-logic-graph-editor-entity-unresolved",
                "No entity with GUID { $guid } in the open scene; the action fails until one exists.",
                guid = guid
            );
            crate::graph_kit::badges::badge(ui, crate::graph_kit::badges::Severity::Warning, &message);
        }
    }

    fn current_transform(&mut self, to_global: &mut egui::emath::TSTransform, _snarl: &mut Snarl<NodeId>) {
        if let Some(motion) = self.spacemouse.take() {
            motion.apply_transform(to_global);
        }
        self.transform = *to_global;
    }

    fn inputs(&mut self, node: &NodeId) -> usize {
        match self.kind(*node) {
            Some(LogicNodeKind::Event { .. }) | None => 0,
            Some(_) => 1,
        }
    }

    fn has_body(&mut self, node: &NodeId) -> bool {
        matches!(self.kind(*node),Some(LogicNodeKind::Action {set,..}) if !set.is_empty())
    }

    fn show_body(
        &mut self,
        node: egui_snarl::NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<NodeId>,
    ) {
        let _span = tracing::trace_span!(target: "regia_editor", "logic_action_inputs").entered();
        let Some(id) = snarl.get_node(node).copied() else {
            return;
        };
        let Some(LogicNodeKind::Action { set, .. }) = self.kind(id) else {
            return;
        };
        let keys: Vec<_> = set
            .keys()
            .take(regia_ai::logic::MAX_SET_ENTRIES)
            .cloned()
            .collect();
        for key in keys {
            ui.horizontal(|ui| {
                let name = tr!(
                    "ed-logic-graph-editor-promote-input",
                    "Promote input { $name }",
                    name = key
                );
                let input = ui.button(tr!(
                    "ed-logic-graph-editor-data-input",
                    "Input: { $name }",
                    name = key
                ));
                input.context_menu(|ui| {
                    if ui.button(&name).clicked() && self.fresh {
                        self.edits.push(PanelEdit::PromoteInput(id, key.clone()));
                        ui.close();
                    }
                });
                if ui.button(name).clicked() && self.fresh {
                    self.edits.push(PanelEdit::PromoteInput(id, key.clone()));
                }
            });
        }
    }

    fn outputs(&mut self, node: &NodeId) -> usize {
        usize::from(self.kind(*node).is_some())
    }

    fn show_input(
        &mut self,
        pin: &InPin,
        ui: &mut egui::Ui,
        snarl: &mut Snarl<NodeId>,
    ) -> impl egui_snarl::ui::SnarlPin + 'static {
        let id = snarl.get_node(pin.id.node).copied().unwrap_or(0);
        let label = ui.label(tr!("ed-logic-graph-editor-in", "in"));
        self.geometry.inputs.insert(id, label.rect.center().y);
        self.pin_hover(label, id, super::watch::PinSide::In);
        let color = self.kind(id).map_or(egui::Color32::GRAY, kind_color);
        let info = PinInfo::circle().with_fill(color);
        let info = match self.doc.wire_into(id) {
            Some(from) => self.pulse_pin(info, from, id, color),
            None => info,
        };
        crate::graph_kit::overlay::RecordedPin::new(
            info,
            crate::graph_kit::overlay::PinKey::In(pin.id),
            self.pins.clone(),
        )
    }

    fn show_output(
        &mut self,
        pin: &OutPin,
        ui: &mut egui::Ui,
        snarl: &mut Snarl<NodeId>,
    ) -> impl egui_snarl::ui::SnarlPin + 'static {
        let id = snarl.get_node(pin.id.node).copied().unwrap_or(0);
        let label = ui.label(tr!("ed-logic-graph-editor-then", "then"));
        self.geometry.outputs.insert(id, label.rect.center().y);
        self.pin_hover(label, id, super::watch::PinSide::Out);
        let color = if self.hint_index(id).is_some() {
            self.hint_color
        } else {
            self.kind(id).map_or(egui::Color32::GRAY, kind_color)
        };
        let info = PinInfo::triangle().with_fill(color);
        let info = match self.doc.wires.get(&id) {
            Some(&to) => self.pulse_pin(info, id, to, color),
            None => info,
        };
        crate::graph_kit::overlay::RecordedPin::new(
            info,
            crate::graph_kit::overlay::PinKey::Out(pin.id),
            self.pins.clone(),
        )
    }

    fn connect(&mut self, from: &OutPin, to: &InPin, snarl: &mut Snarl<NodeId>) {
        // The document is the source of truth: the canvas is rebuilt from it after the edit, so a
        // refused wire (pin type) never shows.
        if let (Some(a), Some(b)) = (
            snarl.get_node(from.id.node).copied(),
            snarl.get_node(to.id.node).copied(),
        ) {
            if let Some(index) = self.hint_index(a) {
                self.edits.push(PanelEdit::Starter(index, Some(b)));
                return;
            }
            self.edits.push(PanelEdit::Ops(
                "connect".into(),
                None,
                connect_ops(self.doc, a, b),
            ));
        }
    }

    fn disconnect(&mut self, from: &OutPin, to: &InPin, snarl: &mut Snarl<NodeId>) {
        if let (Some(a), Some(b)) = (
            snarl.get_node(from.id.node).copied(),
            snarl.get_node(to.id.node).copied(),
        ) {
            self.edits.push(PanelEdit::Ops(
                "disconnect".into(),
                None,
                vec![LogicOp::Disconnect { from: a, to: b }],
            ));
        }
    }

    fn drop_outputs(&mut self, pin: &OutPin, snarl: &mut Snarl<NodeId>) {
        if let Some(a) = snarl.get_node(pin.id.node).copied()
            && let Some(&b) = self.doc.wires.get(&a)
        {
            self.edits.push(PanelEdit::Ops(
                "disconnect".into(),
                None,
                vec![LogicOp::Disconnect { from: a, to: b }],
            ));
        }
    }

    fn drop_inputs(&mut self, pin: &InPin, snarl: &mut Snarl<NodeId>) {
        if let Some(b) = snarl.get_node(pin.id.node).copied()
            && let Some(a) = self.doc.wire_into(b)
        {
            self.edits.push(PanelEdit::Ops(
                "disconnect".into(),
                None,
                vec![LogicOp::Disconnect { from: a, to: b }],
            ));
        }
    }

    fn has_graph_menu(&mut self, _pos: egui::Pos2, _snarl: &mut Snarl<NodeId>) -> bool {
        true
    }

    fn show_graph_menu(&mut self, pos: egui::Pos2, ui: &mut egui::Ui, snarl: &mut Snarl<NodeId>) {
        ui.label(tr!("ed-logic-graph-editor-add-node", "Add node"));
        let under = logic_wire_under(self.doc, self.pins, snarl, pos);
        let mut by_group: BTreeMap<&str, Vec<(String, LogicOp)>> = BTreeMap::new();
        for (group, label, op) in palette(self.tasks) {
            by_group.entry(group).or_default().push((label, op));
        }
        for (group, items) in by_group {
            ui.menu_button(group, |ui| {
                for (label, op) in items {
                    if ui.button(label).clicked() {
                        if group != "Events"
                            && let Some((from, to)) = under
                        {
                            let ops = splice_ops(self.doc, &op, [pos.x, pos.y], from, to);
                            self.edits.push(PanelEdit::Ops("splice node".into(), None, ops));
                        } else {
                            let op = placed(self.doc, &op, [pos.x, pos.y]);
                            self.edits.push(PanelEdit::Ops("add node".into(), None, vec![op]));
                        }
                        ui.close();
                    }
                }
            });
        }
    }

    fn has_dropped_wire_menu(&mut self, _src_pins: AnyPins, _snarl: &mut Snarl<NodeId>) -> bool {
        true
    }

    fn show_dropped_wire_menu(
        &mut self,
        pos: egui::Pos2,
        ui: &mut egui::Ui,
        src_pins: AnyPins,
        snarl: &mut Snarl<NodeId>,
    ) {
        // A wire dropped on empty canvas: a search over the palette filtered to what that pin may
        // connect to; choosing one adds it and wires it (one undo step).
        let from = match src_pins {
            AnyPins::Out(pins) => pins
                .first()
                .and_then(|p| snarl.get_node(p.node))
                .map(|id| WireFrom::Output(*id)),
            AnyPins::In(pins) => pins
                .first()
                .and_then(|p| snarl.get_node(p.node))
                .map(|id| WireFrom::Input(*id)),
        };
        if let Some(from) = from {
            self.wired_search_menu(pos, ui, from);
        }
    }

    fn has_node_menu(&mut self, node: &NodeId) -> bool {
        self.hint_index(*node).is_none()
    }

    fn show_node_menu(
        &mut self,
        node: egui_snarl::NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<NodeId>,
    ) {
        let Some(id) = snarl.get_node(node).copied() else {
            return;
        };
        match self.kind(id).cloned() {
            Some(LogicNodeKind::Event { rule, event, .. }) => {
                let has_rule_bp = self.breakpoints.get(BreakpointKind::Rule, &rule).is_some();
                let rule_bp_label = if has_rule_bp {
                    "Remove rule breakpoint (F9)"
                } else {
                    "Break when this rule fires (F9)"
                };
                if ui.button(rule_bp_label).clicked() {
                    let change = if has_rule_bp {
                        BreakpointChange::Remove
                    } else {
                        BreakpointChange::Enable(true)
                    };
                    self.debug_edit(PanelEdit::Breakpoint(BreakpointKind::Rule, rule, change));
                    ui.close();
                }
                if let Some(name) = super::breakpoints::event_breakpoint_name(&event) {
                    let has = self.breakpoints.get(BreakpointKind::Event, &name).is_some();
                    let event_bp_label = if has {
                        format!("Remove event breakpoint on {name}")
                    } else {
                        format!("Break when {name} arrives")
                    };
                    if ui.button(event_bp_label).clicked() {
                        let change = if has {
                            BreakpointChange::Remove
                        } else {
                            BreakpointChange::Enable(true)
                        };
                        self.debug_edit(PanelEdit::Breakpoint(BreakpointKind::Event, name, change));
                        ui.close();
                    }
                }
            }
            Some(LogicNodeKind::Condition { .. })
                if ui
                    .button(tr!(
                        "ed-logic-graph-editor-watch-this-condition",
                        "Watch this condition"
                    ))
                    .clicked() =>
            {
                self.debug_edit(PanelEdit::WatchAdd(WatchItem::Condition(id)));
                ui.close();
            }
            _ => {}
        }
        // Find usages of each event and key the node names (P-183).
        for query in super::usages::queries_for_node(self.doc, id) {
            if ui.button(query.label()).clicked() {
                self.edits.push(PanelEdit::FindUsages(query));
                ui.close();
            }
        }
        if ui.button(tr!("ed-logic-graph-editor-delete", "Delete")).clicked() {
            self.edits.push(PanelEdit::Ops(
                "delete node".into(),
                None,
                vec![LogicOp::RemoveNode { node: id }],
            ));
            ui.close();
        }
    }
}

/// The issues as the panel lists them: `(code, severity, node, message)`.
#[must_use]
pub fn issue_rows(issues: &[LogicIssue]) -> Vec<(&'static str, &'static str, Option<NodeId>, String)> {
    issues
        .iter()
        .map(|i| {
            (
                i.code,
                if i.severity == LogicSeverity::Error {
                    "error"
                } else {
                    "warning"
                },
                i.node,
                i.message.clone(),
            )
        })
        .collect()
}

/// Draws the panel against `world` and applies its edits.
#[tracing::instrument(target = "regia_editor", skip_all, name = "editor.logic_graph_panel")]
pub fn logic_graph_panel(ui: &mut egui::Ui, world: &mut World) {
    crate::spacemouse_panes::PaneNav::publish(ui.ctx(), world);
    let tab_action = tabs::toolbar::<LogicEditor>(ui, world);
    let (edits, clipboard_action) = draw(ui, world);
    let dragging = ui.input(|i| i.pointer.any_down());
    apply(world, edits, dragging);
    let result = if let Some(action) = tab_action {
        tabs::run::<LogicEditor>(world, action).map(|_| ())
    } else if let Some(action) = clipboard_action {
        clip::perform::<LogicEditor>(ui.ctx(), world, action)
    } else {
        Ok(())
    };
    if let Err(err) = result {
        world.resource_mut::<LogicEditor>().toast = err;
    }
}

/// Applies panel edits after a frame (also what the tests drive). A refused op leaves the document
/// and shows the reason in the toast.
pub fn apply(world: &mut World, edits: Vec<PanelEdit>, _dragging: bool) {
    for e in edits {
        match e {
            PanelEdit::Ops(label, merge, ops) => {
                if let Err(err) = super::edit(world, &label, merge, &ops) {
                    world.get_resource_or_insert_with(LogicEditor::default).toast =
                        format!("{label}: {} ({})", err.error.message, err.error.code);
                }
            }
            PanelEdit::StarterAdd(index, op, at) => {
                if let Err((code, message)) =
                    super::starters::use_hint_with_node(world, index, None, Some((op, at)))
                {
                    world.resource_mut::<LogicEditor>().toast = format!("{message} ({code})");
                }
            }
            PanelEdit::Starter(index, to) => {
                if let Err((code, message)) = super::starters::use_hint(world, index, to) {
                    world.resource_mut::<LogicEditor>().toast = format!("{message} ({code})");
                }
            }
            PanelEdit::VariableNode(scope, name, write, at) => {
                if let Err((code, message)) =
                    crate::graph_kit::authoring::variable_node(world, scope, &name, write, at)
                {
                    world.resource_mut::<LogicEditor>().toast = format!("{message} ({code})");
                }
            }
            PanelEdit::PromoteInput(node, input) => {
                if let Err((code, message)) =
                    crate::graph_kit::authoring::promote_input(world, node, &input, None)
                {
                    world.resource_mut::<LogicEditor>().toast = format!("{message} ({code})");
                }
            }
            PanelEdit::Drop(source, node, at) => {
                if let Err((code, message)) = super::drop::drop_onto(world, &source, node, at) {
                    world.get_resource_or_insert_with(LogicEditor::default).toast = tr!(
                        "ed-logic-graph-editor-drop-refused",
                        "Drop refused: { $message } ({ $code })",
                        message = message,
                        code = code
                    );
                }
            }
            PanelEdit::Select(node) => {
                world
                    .get_resource_or_insert_with(LogicEditor::default)
                    .select(node.into_iter().collect());
            }
            PanelEdit::ToggleNode(node) => {
                let mut editor = world.get_resource_or_insert_with(LogicEditor::default);
                let mut picked = editor.selected();
                clip::toggle(&mut picked, node);
                editor.select(picked);
            }
            PanelEdit::SelectNodes(nodes) => world.resource_mut::<LogicEditor>().select(nodes),
            PanelEdit::Watch(bits) => world.get_resource_or_insert_with(LogicEditor::default).watch = bits,
            PanelEdit::Control(control) => {
                world
                    .get_resource_or_insert_with(LogicEditor::default)
                    .pending_control = Some(control);
            }
            PanelEdit::Save => {
                if let Err(e) = super::save(world, None) {
                    world.get_resource_or_insert_with(LogicEditor::default).toast =
                        format!("not saved: {} ({})", e.message, e.code);
                }
            }
            PanelEdit::Open(path) => {
                let resolved = crate::state_tree_editor::resolve_path(world, &path);
                let mut editor = world.get_resource_or_insert_with(LogicEditor::default);
                if let Err(e) = editor.open(&resolved) {
                    editor.toast = e;
                }
            }
            PanelEdit::New(path) => {
                let resolved =
                    (!path.is_empty()).then(|| crate::state_tree_editor::resolve_path(world, &path));
                world
                    .get_resource_or_insert_with(LogicEditor::default)
                    .new_graph(resolved);
            }
            PanelEdit::Breakpoint(kind, name, change) => {
                // `set_breakpoint` writes its own toast, refusals included.
                let _ = super::set_breakpoint(world, kind, &name, change);
            }
            PanelEdit::GoToNode(node) => {
                if let Err((code, message)) = super::problems::go_to_node(world, node) {
                    world.get_resource_or_insert_with(LogicEditor::default).toast =
                        format!("{message} ({code})");
                }
            }
            PanelEdit::Variable(change) => {
                let toast = match super::variables::apply(world, &change) {
                    Ok(()) => change.label(),
                    Err((code, message)) => format!("{}: {message} ({code})", change.label()),
                };
                world.get_resource_or_insert_with(LogicEditor::default).toast = toast;
            }
            PanelEdit::WatchAdd(item) => {
                let mut editor = world.get_resource_or_insert_with(LogicEditor::default);
                let editor = &mut *editor;
                match editor.watches.add(item) {
                    Ok(()) => editor.watches.recompute(&editor.doc),
                    Err(e) => editor.toast = e,
                }
            }
            PanelEdit::WatchRemove(item) => {
                let mut editor = world.get_resource_or_insert_with(LogicEditor::default);
                let editor = &mut *editor;
                editor.watches.remove(&item);
                editor.watches.recompute(&editor.doc);
            }
            PanelEdit::WatchLive(on) => {
                world
                    .get_resource_or_insert_with(LogicEditor::default)
                    .watches
                    .live = on;
            }
            PanelEdit::DebugTarget(target) => {
                world
                    .get_resource_or_insert_with(LogicEditor::default)
                    .remote
                    .target = target;
            }
            PanelEdit::Evaluate(text) => {
                let mut editor = world.get_resource_or_insert_with(LogicEditor::default);
                let result = super::watch::evaluate(editor.watches.snapshot.as_ref(), &text);
                editor.watches.evaluation = Some((text, result));
            }
            PanelEdit::FindUsages(query) => {
                super::usages::find(world, &query);
            }
            PanelEdit::OpenUsage(index) => {
                if let Err((code, message)) = super::usages::open_usage(world, index) {
                    world.get_resource_or_insert_with(LogicEditor::default).toast =
                        format!("{message} ({code})");
                }
            }
            PanelEdit::RescanBindings => {
                super::bindings::refresh(world);
                let tasks = world
                    .get_resource::<super::bindings::LogicBindingCatalog>()
                    .map_or(0, |c| c.tasks.len());
                world.get_resource_or_insert_with(LogicEditor::default).toast = tr!(
                    "ed-logic-graph-editor-binding-rescanned",
                    "Rescanned: { $n ->\n    [one] { $n } task\n   *[other] { $n } tasks\n} known",
                    n = tasks
                );
            }
            PanelEdit::NewHandler(node, name) => {
                let request = super::handlers::HandlerRequest {
                    node,
                    name,
                    open: true,
                    dry_run: false,
                };
                let toast = match super::handlers::new_handler(world, &request) {
                    Ok(out) => tr!(
                        "ed-logic-graph-editor-binding-handler-written",
                        "Handler { $task } written to { $path }:{ $line }",
                        task = out.task,
                        path = out.path.display(),
                        line = out.line
                    ),
                    Err((code, message)) => format!("{message} ({code})"),
                };
                world.get_resource_or_insert_with(LogicEditor::default).toast = toast;
            }
        }
    }
}

/// Whether F9 is meant for this panel: the shell records which panel's tab has keyboard focus
/// (`FocusedPanel`), and F9 acts only while that is the Logic Graph panel (KI-ED-076, ADR-10208),
/// so a key pressed in the Outliner or the Console next to a visible graph toggles nothing. A
/// world without a shell (no `FocusedPanel`: a headless panel host) has no other panel to defer to.
fn panel_has_keyboard_focus(world: &World) -> bool {
    world
        .get_resource::<crate::editor_keymap::FocusedPanel>()
        .is_none_or(|focused| focused.0 == Some(crate::shell::Panel::LogicGraph))
}

/// Whether the panel reads its built-in F9 now (ADR-10217 (2)): the user did not rebind
/// `logic.toggle_breakpoint` (the palette's dispatcher runs a user binding), no text field has the
/// keyboard (a focused button does not count), and the Logic Graph tab has keyboard focus or the
/// pointer is over the panel. So F9 pressed while the play viewport (or any other panel) has focus
/// reaches only the game.
fn f9_gate(ui: &egui::Ui, world: &World) -> bool {
    if crate::command_palette::user_bound(world, TOGGLE_BREAKPOINT_COMMAND) || ui.ctx().text_edit_focused() {
        return false;
    }
    // A shell's other focused panel keeps F9 unless the pointer is over the graph (KI-ED-076).
    panel_has_keyboard_focus(world) || pointer_over_panel(ui)
}

/// The pointer is over the panel's rect, on a layer of the panel's order: the node canvas draws
/// on its own sublayer (so `Ui::ui_contains_pointer` is false over it), while a window floating
/// above the panel is on a higher order and keeps the pointer.
fn pointer_over_panel(ui: &egui::Ui) -> bool {
    let ctx = ui.ctx();
    ctx.pointer_hover_pos().is_some_and(|pos| {
        ui.max_rect().contains(pos)
            && ctx
                .layer_id_at(pos)
                .is_none_or(|layer| layer.order == ui.layer_id().order)
    })
}

/// The command id of the Logic Graph's F9 (`editor.command { run }`, the keymap, the palette).
pub const TOGGLE_BREAKPOINT_COMMAND: &str = "logic.toggle_breakpoint";

/// The `logic.toggle_breakpoint` command (F9 in the Logic Graph, ADR-10217 (2)): toggles the
/// breakpoint of the selected node's rule in the open graph and returns the status line.
pub fn toggle_selected_rule_breakpoint(world: &mut World) -> String {
    let root = crate::agent_ext::agent_root(world);
    let Some(mut editor) = world.remove_resource::<LogicEditor>() else {
        return "No logic graph is open".to_owned();
    };
    editor.breakpoints.ensure_loaded(&root);
    let key = super::breakpoint_key(&editor, &root);
    let edit = editor
        .is_open()
        .then(|| f9_edit(&editor, key.as_deref()))
        .flatten();
    world.insert_resource(editor);
    let Some(PanelEdit::Breakpoint(kind, rule, change)) = edit else {
        return "Select a node of a rule in the Logic Graph first".to_owned();
    };
    match super::set_breakpoint(world, kind, &rule, change) {
        Ok(true) => format!("Breakpoint on rule {rule}"),
        Ok(false) => format!("Breakpoint on rule {rule} removed"),
        Err(err) => format!("{} ({})", err.message, err.code),
    }
}

/// F9 on the panel: toggles the breakpoint of the selected node's rule.
fn f9_edit(editor: &LogicEditor, key: Option<&str>) -> Option<PanelEdit> {
    let rule = super::breakpoints::rule_of_node(&editor.doc, editor.selected?)?;
    let has = key.is_some_and(|key| {
        editor
            .breakpoints
            .file
            .graphs
            .get(key)
            .is_some_and(|g| g.get(BreakpointKind::Rule, &rule).is_some())
    });
    let change = if has {
        BreakpointChange::Remove
    } else {
        BreakpointChange::Enable(true)
    };
    Some(PanelEdit::Breakpoint(BreakpointKind::Rule, rule, change))
}

fn draw(ui: &mut egui::Ui, world: &mut World) -> (Vec<PanelEdit>, Option<clip::Action>) {
    let mut edits = Vec::new();
    let mut clipboard = None;
    // The catalog is built once (then on Rescan), not per frame.
    super::bindings::ensure(world);
    let catalog_revision = super::catalog_revision(world);
    let tasks = super::palette_tasks(world);
    let revision = world.get_resource::<LogicEditor>().map_or(0, |e| e.revision);
    let cached = world
        .get_resource::<LogicEditor>()
        .and_then(|e| e.ui.issues.clone())
        .filter(|(rev, _)| *rev == revision);
    let issues = match cached {
        Some((_, issues)) => issues,
        None => std::sync::Arc::new(super::diagnose(world)),
    };
    let root = crate::agent_ext::agent_root(world);
    let tokens = crate::theme::tokens(world).clone();
    let usage_answer = world
        .get_resource::<super::usages::LogicUsages>()
        .and_then(|u| u.last.clone());
    let mut editor = world.remove_resource::<LogicEditor>().unwrap_or_default();
    editor.breakpoints.ensure_loaded(&root);
    let key = super::breakpoint_key(&editor, &root);
    let bps = key
        .as_deref()
        .map(|k| editor.breakpoints.of(k))
        .unwrap_or_default();
    let mut state = std::mem::take(&mut editor.ui);
    // Debugger edits once per frame (egui may run this panel twice in one frame).
    let frame = ui.ctx().cumulative_frame_nr();
    let fresh = state.debug_frame != Some(frame);
    state.issues = Some((revision, issues.clone()));
    // Entity references re-resolve on each edit and once a second (a renamed or deleted entity).
    let now = ui.input(|input| input.time);
    let force = (now - state.resolve_at).abs() >= 1.0;
    if force {
        state.resolve_at = now;
    }
    state.resolve.refresh(world, &editor.doc, revision, force);
    let owners = match &state.owners {
        Some((rev, owners)) if *rev == revision => owners.clone(),
        _ => {
            let owners = std::sync::Arc::new(node_owners(&editor.doc));
            state.owners = Some((revision, owners.clone()));
            owners
        }
    };
    let docs = match &state.docs {
        Some((revs, docs)) if *revs == (revision, catalog_revision) => docs.clone(),
        _ => {
            let docs = std::sync::Arc::new(PanelDocs {
                tasks: super::palette_docs(world, &tasks),
                sentences: editor
                    .doc
                    .chains()
                    .iter()
                    .filter_map(|c| Some((c.event, super::rule_sentence(world, &editor.doc, c.event)?)))
                    .collect(),
            });
            state.docs = Some(((revision, catalog_revision), docs.clone()));
            docs
        }
    };
    let view = match &state.bindings {
        Some((revs, view)) if *revs == (revision, catalog_revision) => view.clone(),
        _ => {
            let catalog = world.get_resource::<super::bindings::LogicBindingCatalog>();
            let view = std::sync::Arc::new(binding_ui::BindingView {
                events: super::bindings::event_names(catalog, &editor.doc),
                variables: super::bindings::variables(&editor.doc),
                handlers: catalog.is_some_and(|c| c.game_crate.is_some()),
            });
            state.bindings = Some(((revision, catalog_revision), view.clone()));
            view
        }
    };
    toolbar(ui, &editor, &mut state, &mut edits);
    if editor.is_open()
        && fresh
        && f9_gate(ui, world)
        && ui.ctx().input_mut(|i| {
            i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::NONE, egui::Key::F9))
        })
        && let Some(edit) = f9_edit(&editor, key.as_deref())
    {
        edits.push(edit);
    }
    if editor.is_open() {
        ui.horizontal(|ui| {
            for index in 0..2 {
                if super::starters::visible(&editor, index)
                    && ui.button(super::starters::label(index)).clicked()
                    && fresh
                {
                    edits.push(PanelEdit::Starter(index, None));
                }
            }
        });
        clipboard = clip::toolbar(ui, editor.selected.is_some(), true, state.clipboard_at);
        let errors: BTreeMap<NodeId, String> = issues
            .iter()
            .filter_map(|i| i.node.map(|n| (n, format!("{}: {}", i.code, i.message))))
            .collect();
        egui::Panel::left("logic-palette")
            .resizable(true)
            .default_size(170.0)
            .show(ui, |ui| {
                palette_ui(ui, &editor.doc, &tasks, &docs.tasks, &mut state, &mut edits)
            });
        egui::Panel::left("logic-nodes")
            .resizable(true)
            .default_size(200.0)
            .show(ui, |ui| {
                let toast = nodes_ui(ui, &editor.doc, editor.selected, &tasks, &mut state, &mut edits);
                if let Some(toast) = toast {
                    editor.toast = toast;
                }
            });
        egui::Panel::right("logic-inspector")
            .resizable(true)
            .default_size(280.0)
            .show(ui, |ui| {
                inspector_ui(ui, &editor, &tasks, &docs, &view, &mut state, &mut edits)
            });
        egui::Panel::bottom("logic-bottom")
            .resizable(true)
            .default_size(150.0)
            .show(ui, |ui| {
                let tabs_ui = |ui: &mut egui::Ui, state: &mut PanelState, edits: &mut Vec<PanelEdit>| {
                    ui.horizontal(|ui| {
                        for (tab, label) in BottomTab::ALL {
                            if ui.selectable_label(state.tab == tab, label).clicked() {
                                state.tab = tab;
                            }
                        }
                    });
                    match state.tab {
                        BottomTab::Issues => issues_ui(ui, &issues, edits),
                        BottomTab::Breakpoints => {
                            breakpoints_ui(ui, &editor, &bps, key.is_some(), edits);
                        }
                        BottomTab::Variables => variables_ui(ui, &editor, state, edits),
                        BottomTab::Watch => watch_ui(ui, &editor, state, edits),
                        BottomTab::Usages => {
                            super::usages::usages_tab(ui, usage_answer.as_ref(), &root, edits);
                        }
                    }
                };
                // `Ui::columns` gives each column (width - spacing) / 2, which is negative when the
                // bottom panel is squeezed to nothing between the side panels; egui asserts on a
                // negative width, so a panel narrower than the spacing stacks the two halves.
                if ui.available_width() > ui.spacing().item_spacing.x {
                    ui.columns(2, |cols| {
                        tabs_ui(&mut cols[0], &mut state, &mut edits);
                        live_ui(&mut cols[1], &editor, &mut state, &mut edits);
                    });
                } else {
                    tabs_ui(ui, &mut state, &mut edits);
                    live_ui(ui, &editor, &mut state, &mut edits);
                }
            });
        let canvas_doc = match &state.canvas_doc {
            Some((revision, hints, doc))
                if *revision == editor.revision && *hints == editor.starter_hints =>
            {
                doc.clone()
            }
            _ => {
                let _span = tracing::trace_span!(target:"regia_editor", "logic_canvas_hints").entered();
                let doc = std::sync::Arc::new(super::starters::canvas_doc(&editor));
                state.canvas_doc = Some((editor.revision, editor.starter_hints, doc.clone()));
                doc
            }
        };
        if state.snarl_rev != Some(editor.revision) || state.snarl.is_none() {
            state.snarl = Some(build_snarl(&canvas_doc));
            state.snarl_rev = Some(editor.revision);
        }
        if let Some(mut snarl) = state.snarl.take() {
            if !editor.pulse.wires.is_empty() {
                ui.ctx().request_repaint();
            }
            // A Problems link or Go to: draw that node alone once under a fresh canvas id, so
            // egui-snarl's first-frame fit centers the view on it (`graph_kit::canvas::show`). The
            // canvas itself has no keyboard route yet (its CANVAS_ALLOW row, FU-5).
            let framed = state.frame.take().and_then(|node| {
                let (sid, _, _) = snarl.nodes_pos_ids().find(|(_, _, id)| **id == node)?;
                state.frame_epoch += 1;
                Some(sid)
            });
            {
                let mut wire_search = std::mem::take(&mut state.wire_search);
                state.ring = state
                    .keys
                    .list
                    .focused()
                    .and_then(|row| editor.doc.nodes.keys().nth(row).copied());
                state.ring_applied = None;
                // The viewer borrows `edits` and `state`. End that borrow before connect feedback.
                let (response, to_global, widget) = {
                    let mut viewer = Viewer {
                        doc: &canvas_doc,
                        tasks: &tasks,
                        sentences: &docs.sentences,
                        errors: &errors,
                        live: editor.live.as_ref(),
                        owners: &owners,
                        selected: editor.selected,
                        picked: &state.clipboard_selection,
                        transform: Default::default(),
                        edits: &mut edits,
                        breakpoints: &bps,
                        snapshot: editor.watches.snapshot.as_ref(),
                        pulse: &editor.pulse,
                        pulse_color: tokens.accents.active,
                        hint_fill: tokens.shade,
                        hint_color: tokens.muted,
                        hints: [
                            super::starters::visible(&editor, 0),
                            super::starters::visible(&editor, 1),
                        ],
                        fresh,
                        wire_search: &mut wire_search,
                        focused: state.ring,
                        focus_color: crate::canvas_keys::focus_color(ui.ctx()),
                        ring_applied: &mut state.ring_applied,
                        geometry: &mut state.geometry,
                        resolve: &state.resolve,
                        pins: &state.pins,
                        spacemouse: crate::spacemouse_panes::CanvasMotion::for_graph_canvas(
                            ui,
                            egui::Id::new("regia_editor.logic_canvas"),
                        ),
                    };
                    viewer.geometry.begin();
                    crate::graph_kit::overlay::lock(&state.pins).clear();
                    let style = SnarlStyle {
                        collapsible: Some(false),
                        ..SnarlStyle::new()
                    };
                    let salt = ("logic-canvas", editor.session, state.frame_epoch);
                    let name = tr!(
                        "ed-logic-graph-editor-clipboard-logic-canvas",
                        "Logic graph canvas, { $count } nodes",
                        count = editor.doc.nodes.len()
                    );
                    let widget = SnarlWidget::new().id_salt(salt).style(style);
                    let response =
                        crate::graph_kit::canvas::show(ui, &widget, &mut snarl, &mut viewer, framed, &name);
                    let to_global = viewer.transform;
                    if fresh
                        && egui::DragAndDrop::has_payload_of_type::<VariableDrag>(ui.ctx())
                        && let Some(pointer) = ui.ctx().input(|i| i.pointer.interact_pos())
                    {
                        let local = to_global.inverse() * pointer;
                        if !viewer.geometry.nodes.values().any(|r| r.contains(local))
                            && let Some(payload) = response.dnd_release_payload::<VariableDrag>()
                        {
                            viewer.edits.push(PanelEdit::VariableNode(
                                payload.scope,
                                payload.name.clone(),
                                ui.input(|i| i.modifiers.shift),
                                [local.x, local.y],
                            ));
                        }
                    }
                    (response, to_global, widget)
                };
                if wire_feedback(
                    ui.ctx(),
                    &editor.doc,
                    editor.revision,
                    &snarl,
                    to_global,
                    &mut state,
                    &mut edits,
                ) {
                    // The canvas dropped picked-up wires itself: rebuild it from the document.
                    state.snarl_rev = None;
                }
                if let Some(at) = clip::cursor(&response, to_global) {
                    state.clipboard_at = at;
                }
                // An Outliner entity or a Content Browser asset released on the canvas (LOG-07).
                if let Some(payload) = response.dnd_release_payload::<crate::dnd::EntityDrag>() {
                    edits.push(PanelEdit::Drop(
                        super::drop::DropSource::Entity(payload.entity),
                        None,
                        state.clipboard_at,
                    ));
                } else if let Some(payload) = response.dnd_release_payload::<crate::dnd::ContentDrag>() {
                    edits.push(PanelEdit::Drop(
                        super::drop::DropSource::Asset(payload.path.clone()),
                        state.geometry.node_at_pointer(),
                        state.clipboard_at,
                    ));
                }
                if framed.is_none()
                    && let Some(nodes) =
                        clip::snarl_box(ui, &widget, &snarl, |id| Some(*id), &mut state.clipboard_box)
                {
                    edits.push(PanelEdit::SelectNodes(nodes));
                }
                clipboard = clipboard.or_else(|| clip::shortcut(&response, state.clipboard_at));
                state.wire_search = wire_search;
                wire_hover_ui(ui.ctx(), &editor, &state.geometry);
            }
            // Dragged nodes: one coalesced move step per node.
            for (_, pos, id) in snarl.nodes_pos_ids() {
                if let Some(n) = editor.doc.nodes.get(id)
                    && ((n.pos[0] - pos.x).abs() > 0.5 || (n.pos[1] - pos.y).abs() > 0.5)
                {
                    edits.push(PanelEdit::Ops(
                        "move node".into(),
                        Some(format!("move:{id}")),
                        vec![LogicOp::MoveNode {
                            node: *id,
                            at: [pos.x, pos.y],
                        }],
                    ));
                }
            }
            state.snarl = Some(snarl);
        }
    } else {
        ui.weak(tr!(
            "ed-logic-graph-editor-open-a-logic-ron-or",
            "Open a .logic.ron (or start a new graph) to edit it here."
        ));
    }
    let debug_edit = edits.iter().any(|e| {
        matches!(
            e,
            PanelEdit::Breakpoint(..)
                | PanelEdit::WatchAdd(_)
                | PanelEdit::WatchRemove(_)
                | PanelEdit::Evaluate(_)
                | PanelEdit::WatchLive(_)
                | PanelEdit::Variable(_)
                | PanelEdit::FindUsages(_)
                | PanelEdit::OpenUsage(_)
                | PanelEdit::RescanBindings
                | PanelEdit::NewHandler(..)
                | PanelEdit::Starter(..)
                | PanelEdit::StarterAdd(..)
                | PanelEdit::VariableNode(..)
                | PanelEdit::PromoteInput(..)
        )
    });
    if !fresh {
        // The second pass of a frame: its debugger edits were taken in the first.
        edits.retain(|e| {
            !matches!(
                e,
                PanelEdit::Breakpoint(..)
                    | PanelEdit::WatchAdd(_)
                    | PanelEdit::WatchRemove(_)
                    | PanelEdit::Evaluate(_)
                    | PanelEdit::WatchLive(_)
                    | PanelEdit::Variable(_)
                    | PanelEdit::FindUsages(_)
                    | PanelEdit::OpenUsage(_)
                    | PanelEdit::RescanBindings
                    | PanelEdit::NewHandler(..)
                    | PanelEdit::Starter(..)
                    | PanelEdit::StarterAdd(..)
                    | PanelEdit::VariableNode(..)
                    | PanelEdit::PromoteInput(..)
            )
        });
    } else if debug_edit {
        state.debug_frame = Some(frame);
    }
    editor.ui = state;
    world.insert_resource(editor);
    (edits, clipboard)
}

/// The Nodes list beside the canvas: the canvas's keyboard route (FU-5, ADR-8628; the pattern of
/// the material graph's list, `canvas_keys::graph_keys_ui`). Up/Down move between nodes, Enter
/// selects one and frames it, Alt+arrow moves it (one undo step per press), Ctrl+Shift+A adds a
/// node its output feeds, Ctrl+Shift+C starts a wire to a node typed by name (Enter completes it,
/// Escape cancels), Delete removes it. Each edit is the op `editor.logic_edit` takes. Returns a
/// toast for a refused gesture (a wire target that names no node).
fn nodes_ui(
    ui: &mut egui::Ui,
    doc: &LogicGraphDoc,
    selected: Option<NodeId>,
    tasks: &[String],
    state: &mut PanelState,
    edits: &mut Vec<PanelEdit>,
) -> Option<String> {
    use crate::canvas_keys::{GraphAction, GraphRows, graph_keys_ui};
    let ids: Vec<NodeId> = doc.nodes.keys().copied().collect();
    let names: Vec<String> = doc
        .nodes
        .iter()
        .map(|(id, n)| node_row_name(*id, &n.kind))
        .collect();
    // The focus follows its node when rows move (a node added or removed before it).
    if let Some(at) = state.keys_node.and_then(|n| ids.iter().position(|m| *m == n)) {
        state.keys.list.retarget(Some(at));
    }
    let name = |i: usize| names.get(i).cloned().unwrap_or_default();
    let kinds = |row: usize, filter: &str| -> Vec<String> {
        ids.get(row)
            .map(|&from| {
                kinds_after(doc, tasks, from, filter)
                    .into_iter()
                    .map(|(label, _)| label)
                    .collect()
            })
            .unwrap_or_default()
    };
    let rows = GraphRows {
        len: ids.len(),
        name: &name,
        selected: selected.and_then(|s| ids.iter().position(|id| *id == s)),
        kinds: &kinds,
        named_outputs: false,
        read_only: false,
        // One wire pin each way: the target node is the whole form.
        input_pins: false,
        deletable: true,
        heading: "Nodes",
        noun: "node",
    };
    let actions = graph_keys_ui(ui, "logic-nodes", &mut state.keys, &rows);
    state.keys_node = state.keys.list.current.and_then(|i| ids.get(i).copied());
    // egui may run the panel twice in one frame: a key press makes its edit once.
    if actions.is_empty() || !crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("logic-nodes-edit")) {
        return None;
    }
    let mut toast = None;
    for action in actions {
        let node = |row: usize| ids.get(row).copied();
        match action {
            GraphAction::Activate(row) => {
                if let Some(id) = node(row) {
                    edits.push(if ui.input(|input| input.modifiers.shift) {
                        PanelEdit::ToggleNode(id)
                    } else {
                        PanelEdit::Select(Some(id))
                    });
                    state.frame = Some(id);
                }
            }
            GraphAction::Delete(row) => {
                if let Some(id) = node(row) {
                    edits.push(PanelEdit::Ops(
                        "delete node".into(),
                        None,
                        vec![LogicOp::RemoveNode { node: id }],
                    ));
                    if selected == Some(id) {
                        edits.push(PanelEdit::Select(None));
                    }
                }
            }
            GraphAction::Nudge(row, delta) => {
                if let Some((id, n)) = node(row).and_then(|id| doc.nodes.get(&id).map(|n| (id, n))) {
                    // No merge key: each key press is its own undo step.
                    edits.push(PanelEdit::Ops(
                        "move node".into(),
                        None,
                        vec![LogicOp::MoveNode {
                            node: id,
                            at: [n.pos[0] + delta[0], n.pos[1] + delta[1]],
                        }],
                    ));
                }
            }
            GraphAction::AddAfter(row, kind) => {
                let Some((from, n)) = node(row).and_then(|id| doc.nodes.get(&id).map(|n| (id, n))) else {
                    continue;
                };
                let Some((label, op)) = kinds_after(doc, tasks, from, "")
                    .into_iter()
                    .find(|(label, _)| *label == kind)
                else {
                    continue;
                };
                let at = [n.pos[0] + regia_ai::logic_edit::COLUMN_WIDTH, n.pos[1]];
                edits.push(PanelEdit::Ops(
                    format!("add {label}"),
                    None,
                    add_wired_ops(doc, &op, at, Some(WireFrom::Output(from))),
                ));
            }
            GraphAction::Connect(row, form) => {
                let Some(from) = node(row) else {
                    continue;
                };
                match find_node(doc, &form.target) {
                    Some(to) => {
                        edits.push(PanelEdit::Ops("connect".into(), None, connect_ops(doc, from, to)))
                    }
                    None => {
                        toast = Some(format!(
                            "connect: no single node is named `{}` (type its row name or #id)",
                            form.target.trim()
                        ));
                    }
                }
            }
        }
    }
    toast
}

fn toolbar(ui: &mut egui::Ui, editor: &LogicEditor, state: &mut PanelState, edits: &mut Vec<PanelEdit>) {
    ui.horizontal(|ui| {
        ui.menu_button(tr!("ed-logic-graph-editor-new", "New…"), |ui| {
            ui.label(tr!("ed-logic-graph-editor-path-logic-ron", "Path (.logic.ron)"));
            ui.add(crate::controls::floor_text_line(ui, &mut state.new_path));
            if ui.button(tr!("ed-logic-graph-editor-create", "Create")).clicked() {
                edits.push(PanelEdit::New(state.new_path.clone()));
                ui.close();
            }
        });
        ui.menu_button(tr!("ed-logic-graph-editor-open", "Open…"), |ui| {
            ui.label(tr!("ed-logic-graph-editor-path-logic-ron", "Path (.logic.ron)"));
            ui.add(crate::controls::floor_text_line(ui, &mut state.open_path));
            if ui.button(tr!("ed-logic-graph-editor-open-2", "Open")).clicked() && !state.open_path.is_empty()
            {
                edits.push(PanelEdit::Open(state.open_path.clone()));
                ui.close();
            }
        });
        let path = editor.path.as_ref().map_or_else(
            || tr!("ed-logic-graph-editor-unsaved-graph", "(unsaved graph)"),
            |p| p.display().to_string(),
        );
        ui.strong(path);
        if editor.dirty() && editor.is_open() {
            ui.weak(tr!("ed-logic-graph-editor-unsaved", "● unsaved"));
        }
        if editor.is_open() && ui.button(tr!("ed-logic-graph-editor-save", "Save")).clicked() {
            edits.push(PanelEdit::Save);
        }
    });
}

fn palette_ui(
    ui: &mut egui::Ui,
    doc: &LogicGraphDoc,
    tasks: &[String],
    docs: &BTreeMap<String, regia_ai::TaskDoc>,
    state: &mut PanelState,
    edits: &mut Vec<PanelEdit>,
) {
    ui.strong(tr!("ed-logic-graph-editor-palette", "Palette"));
    let field = ui.add(
        crate::controls::floor_singleline(ui, &mut state.search)
            .id_salt("logic-palette-search")
            .hint_text(tr!("ed-logic-graph-editor-search", "Search")),
    );
    let field = crate::a11y_audit::name(
        field,
        egui::WidgetType::TextEdit,
        &tr!("ed-logic-graph-editor-search-nodes", "Search nodes"),
    );
    let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let column_of = |group: &str| match group {
        "Events" => 0.0,
        "Conditions" => 1.0,
        _ => 2.0,
    };
    let place = |group: &str| {
        [
            column_of(group) * regia_ai::logic_edit::COLUMN_WIDTH,
            doc.rules.len() as f32 * regia_ai::logic_edit::ROW_HEIGHT,
        ]
    };
    let entries = if state.search.trim().is_empty() {
        palette(tasks)
    } else {
        palette_search(doc, tasks, &state.search, None)
    };
    // Enter in the search box adds the best match.
    if enter
        && !state.search.trim().is_empty()
        && let Some((group, label, op)) = entries.first()
    {
        edits.push(PanelEdit::Ops(
            format!("add {label}"),
            None,
            vec![placed(doc, op, place(group))],
        ));
        state.search.clear();
    }
    let searching = !state.search.trim().is_empty();
    egui::ScrollArea::vertical().show(ui, |ui| {
        let mut group_shown = "";
        for (group, label, op) in entries {
            // Without a search the actions are drawn below by category, with their labels.
            if !searching && group == "Actions" {
                continue;
            }
            if group != group_shown {
                ui.separator();
                ui.label(group);
                group_shown = group;
            }
            if ui.button(&label).clicked() {
                let column = match group {
                    "Events" => 0.0,
                    "Conditions" => 1.0,
                    _ => 2.0,
                };
                let at = [
                    column * regia_ai::logic_edit::COLUMN_WIDTH,
                    doc.rules.len() as f32 * regia_ai::logic_edit::ROW_HEIGHT,
                ];
                edits.push(PanelEdit::Ops(
                    format!("add {label}"),
                    None,
                    vec![placed(doc, &op, at)],
                ));
            }
        }
        if !searching {
            action_groups_ui(ui, doc, tasks, docs, edits);
        }
    });
}

/// The palette's actions by task-doc category (undocumented tasks under "Other"), each button
/// showing the doc's label with the summary and path as its tooltip.
fn action_groups_ui(
    ui: &mut egui::Ui,
    doc: &LogicGraphDoc,
    tasks: &[String],
    docs: &BTreeMap<String, regia_ai::TaskDoc>,
    edits: &mut Vec<PanelEdit>,
) {
    for (category, entries) in super::palette_groups(tasks, docs) {
        ui.separator();
        ui.label(&category);
        for (task, label) in entries {
            let tip = match docs.get(&task) {
                Some(d) if !d.summary.is_empty() => format!("{}\n{task}", d.summary),
                _ => task.clone(),
            };
            if ui.button(&label).on_hover_text(tip).clicked() {
                let at = [
                    2.0 * regia_ai::logic_edit::COLUMN_WIDTH,
                    doc.rules.len() as f32 * regia_ai::logic_edit::ROW_HEIGHT,
                ];
                let op = new_action_op(&task, docs.get(&task));
                edits.push(PanelEdit::Ops(
                    format!("add {label}"),
                    None,
                    vec![placed(doc, &op, at)],
                ));
            }
        }
    }
}

/// An `AddAction` for `task` whose parameters start at the doc's defaults.
fn new_action_op(task: &str, doc: Option<&regia_ai::TaskDoc>) -> LogicOp {
    let set = doc
        .map(|d| {
            d.params
                .iter()
                .filter_map(|p| Some((p.key.clone(), Binding::Literal(p.default.clone()?))))
                .collect()
        })
        .unwrap_or_default();
    LogicOp::AddAction {
        task: task.to_string(),
        set,
        id: None,
        at: None,
    }
}

/// A RON text field: edits a draft and returns the parsed value when Enter is pressed.
fn ron_field<T: serde::Serialize + serde::de::DeserializeOwned>(
    ui: &mut egui::Ui,
    state: &mut PanelState,
    node: NodeId,
    field: &str,
    value: &T,
) -> Option<T> {
    let key = (node, field.to_string());
    let draft = state
        .drafts
        .entry(key.clone())
        .or_insert_with(|| ron::to_string(value).unwrap_or_default());
    let response = ui.add(crate::controls::floor_text_line(ui, draft));
    let response = crate::a11y_audit::name(
        response,
        egui::WidgetType::TextEdit,
        &tr!("ed-logic-graph-editor-ron", "{ $field } (RON)", field = field),
    );
    let parsed = ron::from_str::<T>(draft);
    if parsed.is_err() {
        let kib_status_color_1 = crate::theme::tone(
            ui.ctx(),
            crate::theme::Tone::Error,
            egui::Color32::from_rgb(230, 80, 70),
        );
        ui.colored_label(
            kib_status_color_1,
            crate::controls::status_line(
                crate::theme::Tone::Error,
                tr!("ed-logic-graph-editor-not-valid-ron", "not valid RON"),
            ),
        );
    }
    if response.lost_focus() {
        let out = parsed.ok();
        state.drafts.remove(&key);
        return out;
    }
    None
}

/// Whether a documented parameter of `kind` is edited by [`typed_param_ui`].
fn typed_kind(kind: regia_ai::ParamKind) -> bool {
    use regia_ai::ParamKind as K;
    matches!(kind, K::Int | K::Number | K::Bool | K::Text)
}

/// The binding editor's kind for a documented parameter the scanned code does not know.
fn doc_param_kind(doc: Option<&regia_ai::TaskDoc>, key: &str) -> super::bindings::ParamKind {
    use super::bindings::ParamKind as B;
    use regia_ai::ParamKind as K;
    match doc.and_then(|d| d.param_doc(key)).map(|p| p.kind) {
        Some(K::Entity) => B::Entity,
        Some(K::Asset) => B::Asset,
        Some(K::Key) => B::Key,
        _ => B::Any,
    }
}

/// A typed field for a documented number, text or on/off parameter showing `current` (its
/// literal, or the doc default when unset); returns the new literal when it changes.
fn typed_param_ui(ui: &mut egui::Ui, p: &regia_ai::ParamDoc, current: Option<&Literal>) -> Option<Literal> {
    use regia_ai::ParamKind as K;
    if !typed_kind(p.kind) {
        return None;
    }
    ui.horizontal(|ui| {
        ui.label(&p.key).on_hover_text(&p.help);
        match p.kind {
            K::Int => {
                let mut v = match current {
                    Some(Literal::Int(v)) => *v,
                    Some(Literal::Float(v)) => *v as i64,
                    _ => 0,
                };
                let r = ui.add(egui::DragValue::new(&mut v));
                crate::a11y_audit::named_drag_value(r, &p.key, v as f64)
                    .on_hover_text(&p.help)
                    .changed()
                    .then_some(Literal::Int(v))
            }
            K::Number => {
                let mut v = match current {
                    Some(Literal::Float(v)) => *v,
                    Some(Literal::Int(v)) => *v as f32,
                    _ => 0.0,
                };
                let r = ui.add(egui::DragValue::new(&mut v).speed(0.1));
                crate::a11y_audit::named_drag_value(r, &p.key, f64::from(v))
                    .on_hover_text(&p.help)
                    .changed()
                    .then_some(Literal::Float(v))
            }
            K::Bool => {
                let mut v = matches!(current, Some(Literal::Bool(true)));
                ui.checkbox(&mut v, "")
                    .on_hover_text(&p.help)
                    .changed()
                    .then_some(Literal::Bool(v))
            }
            _ => {
                let mut v = match current {
                    Some(Literal::String(v)) => v.clone(),
                    _ => String::new(),
                };
                let r = ui.add(crate::controls::floor_text_line(ui, &mut v));
                crate::a11y_audit::name(r, egui::WidgetType::TextEdit, &p.key)
                    .on_hover_text(&p.help)
                    .changed()
                    .then_some(Literal::String(v))
            }
        }
    })
    .inner
}

fn inspector_ui(
    ui: &mut egui::Ui,
    editor: &LogicEditor,
    tasks: &[String],
    docs: &PanelDocs,
    view: &binding_ui::BindingView,
    state: &mut PanelState,
    edits: &mut Vec<PanelEdit>,
) {
    ui.strong(tr!("ed-logic-graph-editor-inspector", "Inspector"));
    let Some(id) = editor.selected else {
        ui.weak(tr!("ed-logic-graph-editor-select-a-node", "Select a node."));
        return;
    };
    let Some(node) = editor.doc.nodes.get(&id) else {
        return;
    };
    // Find usages of what the node names (the keyboard path of its context menu, P-183).
    super::usages::inspector_row(ui, &editor.doc, id, edits);
    let ops = |label: &str, op: LogicOp| {
        PanelEdit::Ops(label.to_string(), Some(format!("inspect:{id}:{label}")), vec![op])
    };
    match &node.kind {
        LogicNodeKind::Event {
            rule,
            event,
            priority,
            cooldown_ticks,
        } => {
            if let Some(sentence) = docs.sentences.get(&id) {
                ui.label(sentence.replace("**", "").replace('`', ""));
            }
            ui.label(tr!("ed-logic-graph-editor-rule-name", "Rule name"));
            let mut name = rule.clone();
            let field = ui.add(crate::controls::floor_text_line(ui, &mut name));
            if crate::a11y_audit::name(
                field,
                egui::WidgetType::TextEdit,
                &tr!("ed-logic-graph-editor-rule-name", "Rule name"),
            )
            .changed()
            {
                edits.push(ops(
                    "rename rule",
                    LogicOp::SetEvent {
                        node: id,
                        rule: Some(name),
                        event: None,
                        priority: None,
                        cooldown_ticks: None,
                    },
                ));
            }
            ui.label(tr!("ed-logic-graph-editor-binding-event", "Event"));
            let picked = binding_ui::event_editor(ui, state, id, event, view);
            let typed = egui::CollapsingHeader::new(tr!(
                "ed-logic-graph-editor-binding-advanced-event-as-ron",
                "Advanced: event as RON"
            ))
            .id_salt(("logic-event-ron", id))
            .show(ui, |ui| ron_field(ui, state, id, "event", event))
            .body_returned
            .flatten();
            if let Some(event) = picked.or(typed) {
                edits.push(ops(
                    "set event",
                    LogicOp::SetEvent {
                        node: id,
                        rule: None,
                        event: Some(event),
                        priority: None,
                        cooldown_ticks: None,
                    },
                ));
            }
            let mut p = *priority;
            let field = ui.add(egui::DragValue::new(&mut p).prefix("priority "));
            if crate::a11y_audit::named_drag_value(
                field,
                &tr!("ed-logic-graph-editor-priority", "Priority"),
                f64::from(p),
            )
            .changed()
            {
                edits.push(ops(
                    "set priority",
                    LogicOp::SetEvent {
                        node: id,
                        rule: None,
                        event: None,
                        priority: Some(p),
                        cooldown_ticks: None,
                    },
                ));
            }
            let mut c = *cooldown_ticks;
            let field = ui.add(egui::DragValue::new(&mut c).prefix("cooldown ticks "));
            if crate::a11y_audit::named_drag_value(
                field,
                &tr!("ed-logic-graph-editor-cooldown-ticks", "Cooldown ticks"),
                f64::from(c),
            )
            .changed()
            {
                edits.push(ops(
                    "set cooldown",
                    LogicOp::SetEvent {
                        node: id,
                        rule: None,
                        event: None,
                        priority: None,
                        cooldown_ticks: Some(c),
                    },
                ));
            }
        }
        LogicNodeKind::Condition { condition } => {
            ui.horizontal(|ui| {
                let current = CondMode::of(condition);
                for (mode, label) in [
                    (CondMode::Leaf, "leaf"),
                    (CondMode::All, "all"),
                    (CondMode::Any, "any"),
                    (CondMode::Not, "not"),
                ] {
                    if ui.selectable_label(current == mode, label).clicked() && current != mode {
                        edits.push(PanelEdit::Ops(
                            format!("condition mode {label}"),
                            None,
                            vec![LogicOp::SetConditionMode { node: id, mode }],
                        ));
                    }
                }
            });
            if let Some(c) = condition_ui::condition_editor(ui, state, id, "", condition) {
                edits.push(PanelEdit::Ops(
                    "set condition".into(),
                    None,
                    vec![LogicOp::SetCondition {
                        node: id,
                        condition: c,
                    }],
                ));
            }
            egui::CollapsingHeader::new(tr!(
                "ed-logic-graph-editor-advanced-condition-as-ron",
                "Advanced: condition as RON"
            ))
            .id_salt(("logic-cond-ron", id))
            .show(ui, |ui| {
                if let Some(c) = ron_field(ui, state, id, "condition", condition) {
                    edits.push(PanelEdit::Ops(
                        "set condition".into(),
                        None,
                        vec![LogicOp::SetCondition {
                            node: id,
                            condition: c,
                        }],
                    ));
                }
            });
        }
        LogicNodeKind::Action { task, set } => {
            let combo = egui::ComboBox::from_id_salt(("logic-task", id))
                .selected_text(task.as_str())
                .show_ui(ui, |ui| {
                    for t in tasks {
                        if ui.selectable_label(t == task, t).clicked() && t != task {
                            edits.push(PanelEdit::Ops(
                                "set task".into(),
                                None,
                                vec![LogicOp::SetTask {
                                    node: id,
                                    task: t.clone(),
                                }],
                            ));
                        }
                    }
                });
            crate::a11y_audit::name(
                combo.response,
                egui::WidgetType::ComboBox,
                &tr!("ed-logic-graph-editor-task", "Task"),
            );
            ui.horizontal(|ui| {
                if ui
                    .button(tr!("ed-logic-graph-editor-binding-rescan-code", "Rescan code"))
                    .clicked()
                {
                    edits.push(PanelEdit::RescanBindings);
                }
                if view.handlers {
                    let field = ui.add(crate::controls::floor_text_line(ui, &mut state.handler_name));
                    crate::a11y_audit::name(
                        field,
                        egui::WidgetType::TextEdit,
                        &tr!(
                            "ed-logic-graph-editor-binding-handler-name",
                            "New handler type name"
                        ),
                    );
                    if ui
                        .button(tr!("ed-logic-graph-editor-binding-new-handler", "New handler"))
                        .clicked()
                        && !state.handler_name.trim().is_empty()
                    {
                        let name = std::mem::take(&mut state.handler_name).trim().to_string();
                        edits.push(PanelEdit::NewHandler(id, name));
                    }
                }
            });
            let params = super::bindings::task_params(task);
            let task_doc = docs.tasks.get(task);
            if let Some(d) = task_doc.filter(|d| !d.summary.is_empty()) {
                ui.weak(&d.summary);
            }
            let set_binding = |key: &str, b: Binding| {
                PanelEdit::Ops(
                    "set parameter".into(),
                    Some(format!("inspect:{id}:set:{key}")),
                    vec![LogicOp::SetBinding {
                        node: id,
                        key: key.to_string(),
                        value: Some(b),
                    }],
                )
            };
            ui.label(tr!("ed-logic-graph-editor-binding-parameters", "Parameters"));
            // Documented number, text and on/off parameters get a typed field (spec 143 § 4.3).
            let mut typed = BTreeSet::new();
            for p in task_doc.map_or(&[][..], |d| d.params.as_slice()) {
                let current = match set.get(&p.key) {
                    Some(Binding::Literal(l)) => Some(l),
                    None => p.default.as_ref(),
                    Some(_) => continue,
                };
                if let Some(value) = typed_param_ui(ui, p, current) {
                    edits.push(set_binding(&p.key, Binding::Literal(value)));
                }
                if typed_kind(p.kind) {
                    typed.insert(p.key.as_str());
                }
            }
            for (key, binding) in set {
                if typed.contains(key.as_str()) {
                    continue;
                }
                ui.horizontal(|ui| {
                    ui.label(key);
                    if ui
                        .button(tr!(
                            "ed-logic-graph-editor-promote-input",
                            "Promote input { $name }",
                            name = key
                        ))
                        .clicked()
                    {
                        edits.push(PanelEdit::PromoteInput(id, key.clone()));
                    }
                    let kind = params
                        .iter()
                        .find(|p| p.name == key)
                        .map_or_else(|| doc_param_kind(task_doc, key), |p| p.kind);
                    if let Some(b) = binding_ui::binding_editor(ui, state, id, key, binding, kind, view) {
                        edits.push(set_binding(key, b));
                    }
                    if ui.add(crate::controls::floor_button(ui, "\u{1f5d9}")).clicked() {
                        edits.push(PanelEdit::Ops(
                            "remove parameter".into(),
                            None,
                            vec![LogicOp::SetBinding {
                                node: id,
                                key: key.clone(),
                                value: None,
                            }],
                        ));
                    }
                });
            }
            let missing: Vec<_> = params.iter().filter(|p| !set.contains_key(p.name)).collect();
            // Documented entity, asset and key parameters the scanned code does not know.
            let doc_missing: Vec<_> = task_doc
                .map_or(&[][..], |d| d.params.as_slice())
                .iter()
                .filter(|p| {
                    !typed_kind(p.kind)
                        && !set.contains_key(&p.key)
                        && !params.iter().any(|q| q.name == p.key)
                })
                .collect();
            for p in doc_missing {
                let label = tr!(
                    "ed-logic-graph-editor-add-documented-param",
                    "+ { $name } ({ $kind })",
                    name = p.key.as_str(),
                    kind = p.kind.name()
                );
                if ui
                    .add(crate::controls::floor_button(ui, label))
                    .on_hover_text(&p.help)
                    .clicked()
                {
                    let kind = doc_param_kind(task_doc, &p.key);
                    edits.push(PanelEdit::Ops(
                        "add parameter".into(),
                        None,
                        vec![LogicOp::SetBinding {
                            node: id,
                            key: p.key.clone(),
                            value: Some(binding_ui::default_binding(kind, &view.variables)),
                        }],
                    ));
                }
            }
            if !missing.is_empty() {
                let combo = egui::ComboBox::from_id_salt(("logic-add-param", id))
                    .selected_text(tr!(
                        "ed-logic-graph-editor-binding-add-known-parameter",
                        "Add a parameter of this task"
                    ))
                    .show_ui(ui, |ui| {
                        for p in &missing {
                            let label = if p.required {
                                tr!(
                                    "ed-logic-graph-editor-binding-param-required",
                                    "{ $name } ({ $kind }, required)",
                                    name = p.name,
                                    kind = p.kind.name()
                                )
                            } else {
                                tr!(
                                    "ed-logic-graph-editor-binding-param-optional",
                                    "{ $name } ({ $kind })",
                                    name = p.name,
                                    kind = p.kind.name()
                                )
                            };
                            if ui.selectable_label(false, label).clicked() {
                                edits.push(PanelEdit::Ops(
                                    "add parameter".into(),
                                    None,
                                    vec![LogicOp::SetBinding {
                                        node: id,
                                        key: p.name.to_string(),
                                        value: Some(binding_ui::default_binding(p.kind, &view.variables)),
                                    }],
                                ));
                            }
                        }
                    });
                crate::a11y_audit::name(
                    combo.response,
                    egui::WidgetType::ComboBox,
                    &tr!(
                        "ed-logic-graph-editor-binding-add-known-parameter",
                        "Add a parameter of this task"
                    ),
                );
            }
            egui::CollapsingHeader::new(tr!(
                "ed-logic-graph-editor-binding-advanced-parameters-as-ron",
                "Advanced: parameters as RON"
            ))
            .id_salt(("logic-params-ron", id))
            .show(ui, |ui| {
                for (key, binding) in set {
                    ui.horizontal(|ui| {
                        ui.label(key);
                        if let Some(b) = ron_field::<Binding>(ui, state, id, &format!("set:{key}"), binding) {
                            edits.push(set_binding(key, b));
                        }
                    });
                }
            });
            ui.horizontal(|ui| {
                let field = ui.add(crate::controls::floor_text_line(ui, &mut state.new_key));
                crate::a11y_audit::name(
                    field,
                    egui::WidgetType::TextEdit,
                    &tr!("ed-logic-graph-editor-new-parameter-name", "New parameter name"),
                );
                if ui
                    .button(tr!("ed-logic-graph-editor-add-parameter", "Add parameter"))
                    .clicked()
                    && !state.new_key.is_empty()
                {
                    edits.push(PanelEdit::Ops(
                        "add parameter".into(),
                        None,
                        vec![LogicOp::SetBinding {
                            node: id,
                            key: std::mem::take(&mut state.new_key),
                            value: Some(Binding::Literal(Literal::String(String::new()))),
                        }],
                    ));
                }
            });
        }
    }
    if ui
        .button(tr!("ed-logic-graph-editor-delete-node", "Delete node"))
        .clicked()
    {
        edits.push(PanelEdit::Ops(
            "delete node".into(),
            None,
            vec![LogicOp::RemoveNode { node: id }],
        ));
    }
}

fn issues_ui(ui: &mut egui::Ui, issues: &[LogicIssue], edits: &mut Vec<PanelEdit>) {
    ui.strong(tr!(
        "ed-logic-graph-editor-issues",
        "Issues ({ $len })",
        len = issues.len()
    ));
    egui::ScrollArea::vertical()
        .id_salt("logic-issues")
        .show(ui, |ui| {
            for (code, severity, node, message) in issue_rows(issues) {
                let color = if severity == "error" {
                    egui::Color32::from_rgb(230, 80, 70)
                } else {
                    egui::Color32::from_rgb(240, 180, 60)
                };
                let text = match node {
                    Some(n) => format!("{code} #{n}: {message}"),
                    None => format!("{code}: {message}"),
                };
                let row =
                    egui::Label::new(egui::RichText::new(text).color(color)).sense(egui::Sense::click());
                if ui.add(row).clicked()
                    && let Some(n) = node
                {
                    edits.push(PanelEdit::Select(Some(n)));
                }
            }
        });
}

/// The debug target picker (play-in-editor, the launched game, or whichever runs) and the
/// launched game's connection state.
fn debug_target_ui(ui: &mut egui::Ui, editor: &LogicEditor, edits: &mut Vec<PanelEdit>) {
    use super::remote::DebugTarget;
    let label = |t: DebugTarget| match t {
        DebugTarget::Auto => tr!(
            "ed-logic-graph-editor-debug-target-auto",
            "Play-in-editor or launched game"
        ),
        DebugTarget::Play => tr!("ed-logic-graph-editor-debug-target-play", "Play-in-editor"),
        DebugTarget::Launch => tr!("ed-logic-graph-editor-debug-target-launch", "Launched game"),
    };
    let remote = &editor.remote;
    let combo = egui::ComboBox::from_id_salt("logic-debug-target")
        .selected_text(label(remote.target))
        .show_ui(ui, |ui| {
            for target in DebugTarget::ALL {
                if ui
                    .selectable_label(remote.target == target, label(target))
                    .clicked()
                {
                    edits.push(PanelEdit::DebugTarget(target));
                }
            }
        });
    crate::a11y_audit::name(
        combo.response,
        egui::WidgetType::ComboBox,
        &tr!("ed-logic-graph-editor-debug-target", "Debug target"),
    );
    if let Some(dir) = &remote.dir {
        if remote.connected {
            ui.weak(tr!(
                "ed-logic-graph-editor-debug-attached",
                "Attached to the launched game ({ $graphs } graphs)",
                graphs = remote.graphs.len()
            ))
            .on_hover_text(dir.display().to_string());
        } else {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).accents.alert,
                tr!(
                    "ed-logic-graph-editor-debug-connecting",
                    "Connecting to the launched game: { $error }",
                    error = remote.error.clone().unwrap_or_default()
                ),
            )
            .on_hover_text(dir.display().to_string());
        }
    }
}

/// The selected node's pin values on the watched graph: the canvas hover tooltips' text, reachable
/// from the keyboard (select the node in the Nodes list).
fn selected_pins_ui(ui: &mut egui::Ui, editor: &LogicEditor) {
    let Some(id) = editor.selected else {
        return;
    };
    let (live, snapshot) = (editor.live.as_ref(), editor.watches.snapshot.as_ref());
    let values: Vec<_> = [super::watch::PinSide::In, super::watch::PinSide::Out]
        .into_iter()
        .filter_map(|side| super::watch::pin_value(&editor.doc, live, snapshot, id, side))
        .collect();
    if values.is_empty() {
        return;
    }
    egui::CollapsingHeader::new(tr!(
        "ed-logic-graph-editor-pin-values",
        "Pin values of #{ $node }",
        node = id
    ))
    .id_salt("logic-pin-values")
    .show(ui, |ui| {
        for value in &values {
            pin_value_ui(ui, value);
            ui.separator();
        }
    });
}

fn live_ui(ui: &mut egui::Ui, editor: &LogicEditor, state: &mut PanelState, edits: &mut Vec<PanelEdit>) {
    ui.strong(tr!("ed-logic-graph-editor-live", "Live"));
    debug_target_ui(ui, editor, edits);
    if editor.agents.is_empty() {
        ui.weak(tr!(
            "ed-logic-graph-editor-play-the-game-to-see",
            "Play the game to see running graphs."
        ));
        return;
    }
    let combo = egui::ComboBox::from_id_salt("logic-watch")
        .selected_text(
            editor
                .live
                .as_ref()
                .map_or_else(|| "—".into(), |l| format!("entity {}", l.entity)),
        )
        .show_ui(ui, |ui| {
            for bits in &editor.agents {
                if ui
                    .selectable_label(
                        editor.watch == Some(*bits),
                        tr!("ed-logic-graph-editor-entity", "entity { $bits }", bits = bits),
                    )
                    .clicked()
                {
                    edits.push(PanelEdit::Watch(Some(*bits)));
                }
            }
        });
    crate::a11y_audit::name(
        combo.response,
        egui::WidgetType::ComboBox,
        &tr!("ed-logic-graph-editor-watched-graph", "Watched graph"),
    );
    if let Some(reload) = &editor.reload {
        ui.weak(tr!("ed-logic-graph-editor-save-queued-kept-restarted-rejected", "save { $save }: { $queued } queued, { $kept } kept, { $restarted } restarted, { $rejected } rejected", save = reload.save, queued = reload.queued, kept = reload.kept, restarted = reload.restarted, rejected = reload.rejected));
    }
    let Some(live) = &editor.live else {
        return;
    };
    ui.horizontal(|ui| {
        use super::LiveControl;
        if live.running {
            if ui.button(tr!("ed-logic-graph-editor-pause", "Pause")).clicked() {
                edits.push(PanelEdit::Control(LiveControl::Pause));
            }
        } else if ui.button(tr!("ed-logic-graph-editor-resume", "Resume")).clicked() {
            edits.push(PanelEdit::Control(LiveControl::Resume));
        }
        if ui
            .button(tr!("ed-logic-graph-editor-step", "Step"))
            .on_hover_text(tr!(
                "ed-logic-graph-editor-run-one-tick-then-pause",
                "Run one tick, then pause"
            ))
            .clicked()
        {
            edits.push(PanelEdit::Control(LiveControl::Step));
        }
        // The runtime stops between ticks only (ADR-8021): the finest step past one tick runs to
        // the next tick in which a rule fires.
        if ui
            .button(tr!(
                "ed-logic-graph-editor-step-to-next-fired-rule",
                "Step to next fired rule"
            ))
            .on_hover_text(tr!(
                "ed-logic-graph-editor-run-until-a-rule-fires",
                "Run until a rule fires, then pause at the end of that tick"
            ))
            .clicked()
        {
            edits.push(PanelEdit::Control(LiveControl::StepToFire));
        }
    });
    if !editor.breakpoints.hits.is_empty() {
        ui.colored_label(
            crate::theme::ui_tokens(ui.ctx()).accents.alert,
            tr!(
                "ed-logic-graph-editor-paused-at",
                "Paused at { $n }",
                n = editor.breakpoints.hits.join(", ")
            ),
        );
    }
    evaluate_ui(ui, editor, state, edits);
    selected_pins_ui(ui, editor);
    ui.label(tr!(
        "ed-logic-graph-editor-tick",
        "{ $n } · tick { $ticks }{ $n2 }",
        n = if live.running { "running" } else { "paused" },
        ticks = live.ticks,
        n2 = if live.matches_document {
            ""
        } else {
            " · differs from the document"
        }
    ));
    egui::ScrollArea::vertical().id_salt("logic-live").show(ui, |ui| {
        for (rule, activity) in &live.activity {
            ui.colored_label(activity_color(*activity), format!("{rule}: {}", activity.name()));
        }
        egui::Grid::new("logic-vars").striped(true).show(ui, |ui| {
            for (scope, vars) in [
                ("local/", &live.locals),
                ("entity", &live.entity_vars),
                ("world/", &live.world_vars),
            ] {
                for (k, v) in vars {
                    ui.weak(scope);
                    ui.label(k);
                    ui.label(v);
                    ui.end_row();
                }
            }
        });
    });
}

/// The evaluate box (while the watched graph is paused): a condition in the graph's syntax (RON,
/// as the inspector's Condition field takes it) over the paused instance's variables.
fn evaluate_ui(ui: &mut egui::Ui, editor: &LogicEditor, state: &mut PanelState, edits: &mut Vec<PanelEdit>) {
    let paused = editor.watches.snapshot.as_ref().is_some_and(|s| s.paused);
    if !paused {
        return;
    }
    ui.horizontal(|ui| {
        let field = ui.add(
            crate::controls::floor_singleline(ui, &mut state.eval_draft)
                .id_salt("logic-evaluate")
                .hint_text(tr!(
                    "ed-logic-graph-editor-compare-key-local-n-op",
                    "Compare(key: \"local/n\", op: Gt, value: 0.0)"
                )),
        );
        let field = crate::a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-logic-graph-editor-evaluate-expression", "Evaluate expression"),
        );
        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if (ui
            .button(tr!("ed-logic-graph-editor-evaluate", "Evaluate"))
            .clicked()
            || enter)
            && !state.eval_draft.trim().is_empty()
        {
            edits.push(PanelEdit::Evaluate(state.eval_draft.clone()));
        }
    });
    if let Some((text, result)) = &editor.watches.evaluation {
        let tokens = crate::theme::ui_tokens(ui.ctx());
        match result {
            Ok(value) => ui.label(format!("{text} = {value}")),
            Err(e) => ui.colored_label(tokens.error, e.as_str()),
        };
    }
}

/// The Breakpoints list: each rule and event breakpoint of the open graph with Enable, Go to and
/// Remove (every control a focusable widget).
fn breakpoints_ui(
    ui: &mut egui::Ui,
    editor: &LogicEditor,
    bps: &super::breakpoints::GraphBreakpoints,
    has_path: bool,
    edits: &mut Vec<PanelEdit>,
) {
    if !has_path {
        ui.weak(tr!(
            "ed-logic-graph-editor-save-the-graph-to-set",
            "Save the graph to set breakpoints (they belong to its file)."
        ));
        return;
    }
    if let Some(error) = &editor.breakpoints.error {
        ui.colored_label(crate::theme::ui_tokens(ui.ctx()).warn, error);
    }
    if bps.rules.is_empty() && bps.events.is_empty() {
        ui.weak(tr!(
            "ed-logic-graph-editor-no-breakpoints-click-a-rule",
            "No breakpoints: click a rule's dot, press F9 on a selected node, or use an event's menu."
        ));
        return;
    }
    egui::ScrollArea::vertical().id_salt("logic-breakpoints").show(ui, |ui| {
        for kind in [BreakpointKind::Rule, BreakpointKind::Event] {
            for bp in bps.list(kind) {
                ui.horizontal(|ui| {
                    let mut on = bp.enabled;
                    let spoken = format!("Enable the breakpoint on {} {}", kind.name(), bp.name);
                    if crate::a11y_audit::bare_checkbox(ui, &mut on, &spoken).changed() {
                        edits.push(PanelEdit::Breakpoint(kind, bp.name.clone(), BreakpointChange::Enable(on)));
                    }
                    ui.label(format!("{} {}", kind.name(), bp.name));
                    let target = match kind {
                        BreakpointKind::Rule => editor.doc.find_rule(&bp.name),
                        BreakpointKind::Event => editor.doc.rules.iter().copied().find(|id| {
                            matches!(
                                editor.doc.nodes.get(id).map(|n| &n.kind),
                                Some(LogicNodeKind::Event { event, .. })
                                    if super::breakpoints::event_breakpoint_name(event).as_deref() == Some(bp.name.as_str())
                            )
                        }),
                    };
                    if let Some(node) = target
                        && ui
                            .button(tr!("ed-logic-graph-editor-go-to", "Go to"))
                            .on_hover_text(tr!("ed-logic-graph-editor-select-and-frame-node", "Select and frame node #{ $node }", node = node))
                            .clicked()
                    {
                        edits.push(PanelEdit::GoToNode(node));
                    }
                    let spoken = format!("Remove the breakpoint on {} {}", kind.name(), bp.name);
                    if crate::a11y_audit::glyph_button(ui, "✕", &spoken).clicked() {
                        edits.push(PanelEdit::Breakpoint(kind, bp.name.clone(), BreakpointChange::Remove));
                    }
                });
            }
        }
    });
}

/// A draft text field of the Variables list: returns the text when Enter is pressed in it.
fn var_field(
    ui: &mut egui::Ui,
    state: &mut PanelState,
    key: &str,
    initial: &str,
    spoken: &str,
) -> Option<String> {
    let draft = state
        .var_drafts
        .entry(key.to_string())
        .or_insert_with(|| initial.to_string());
    let field = ui.add(
        crate::controls::floor_singleline(ui, draft)
            .id_salt(("logic-var", key))
            .desired_width(90.0),
    );
    let field = crate::a11y_audit::name(field, egui::WidgetType::TextEdit, spoken);
    if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        return state.var_drafts.remove(key);
    }
    None
}

/// A literal as the Variables list edits it (the text a default field shows).
fn literal_text(value: &Literal) -> String {
    match value {
        Literal::Bool(b) => b.to_string(),
        Literal::Int(i) => i.to_string(),
        Literal::Float(f) => f.to_string(),
        Literal::String(s) => s.clone(),
    }
}

/// The Variables list: locals (rename, type, default, remove), world boards (rename, remove), typed
/// world variables `board/key` and entity variables (v2: rename, type, default, remove) and the
/// untyped entity keys the graph uses (rename), then fields to declare a local, a board, an entity
/// variable or a world variable. Each change is one undo step.
fn variables_ui(ui: &mut egui::Ui, editor: &LogicEditor, state: &mut PanelState, edits: &mut Vec<PanelEdit>) {
    let _span = tracing::trace_span!(target: "regia_editor", "logic_variable_list").entered();
    let rows = match &state.variable_rows {
        Some((revision, rows)) if *revision == editor.revision => rows.clone(),
        _ => {
            let _span = tracing::trace_span!(target:"regia_editor", "logic_variable_rows").entered();
            let rows = std::sync::Arc::new(super::variables::rows(&editor.doc));
            state.variable_rows = Some((editor.revision, rows.clone()));
            rows
        }
    };
    state.variable_row = state.variable_row.min(rows.len().saturating_sub(1));
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                state.variable_row > 0,
                egui::Button::new(tr!(
                    "ed-logic-graph-editor-variable-previous",
                    "Previous variable"
                )),
            )
            .clicked()
        {
            state.variable_row -= 1;
            state.variable_focus = Some(state.variable_row);
        }
        if ui
            .add_enabled(
                state.variable_row + 1 < rows.len(),
                egui::Button::new(tr!("ed-logic-graph-editor-variable-next", "Next variable")),
            )
            .clicked()
        {
            state.variable_row += 1;
            state.variable_focus = Some(state.variable_row);
        }
    });
    let row_height = ui.spacing().interact_size.y;
    let creation_height = 4.0 * row_height + 6.0 * ui.spacing().item_spacing.y;
    let mut area = egui::ScrollArea::vertical()
        .id_salt("logic-variables")
        .max_height((ui.available_height() - creation_height).max(row_height));
    if let Some(row) = state.variable_focus {
        area = area.vertical_scroll_offset(row as f32 * (row_height + ui.spacing().item_spacing.y));
    }
    area.show_rows(ui, ui.spacing().interact_size.y, rows.len(), |ui, range| {
        egui::Grid::new("logic-variables-grid")
            .striped(true)
            .show(ui, |ui| {
                for (offset, row) in rows[range.clone()].iter().enumerate() {
                    let index = range.start + offset;
                    let scope = row.scope;
                    if scope != VarScope::World || row.name.contains('/') {
                        let label = tr!(
                            "ed-logic-graph-editor-variable-read",
                            "Read { $name }",
                            name = row.name
                        );
                        let source = ui.dnd_drag_source(
                            egui::Id::new(("logic-variable-drag", scope.name(), &row.name)),
                            VariableDrag {
                                scope,
                                name: row.name.clone(),
                            },
                            |ui| ui.button(label),
                        );
                        if state.variable_focus == Some(index) {
                            source.inner.request_focus();
                            state.variable_focus = None;
                        }
                        if source.inner.clicked() {
                            state.variable_row = index;
                            edits.push(PanelEdit::VariableNode(
                                scope,
                                row.name.clone(),
                                false,
                                state.clipboard_at,
                            ));
                        }
                        if ui
                            .button(tr!(
                                "ed-logic-graph-editor-variable-write",
                                "Write { $name }",
                                name = row.name
                            ))
                            .clicked()
                        {
                            edits.push(PanelEdit::VariableNode(
                                scope,
                                row.name.clone(),
                                true,
                                state.clipboard_at,
                            ));
                        }
                    } else {
                        ui.label("");
                        ui.label("");
                    }
                    ui.weak(scope.name());
                    let key = format!("{}:{}", scope.name(), row.name);
                    if let Some(to) = var_field(
                        ui,
                        state,
                        &format!("name:{key}"),
                        &row.name,
                        &format!("Rename {} variable {}", scope.name(), row.name),
                    ) && to != row.name
                    {
                        edits.push(PanelEdit::Variable(VariableEdit::Rename {
                            scope,
                            from: row.name.clone(),
                            to,
                        }));
                    }
                    match &row.default {
                        Some(default) => {
                            let current = VarType::of(default);
                            let combo = egui::ComboBox::from_id_salt(("logic-var-type", &key))
                                .selected_text(current.name())
                                .show_ui(ui, |ui| {
                                    for ty in VarType::ALL {
                                        if ui.selectable_label(ty == current, ty.name()).clicked()
                                            && ty != current
                                        {
                                            edits.push(PanelEdit::Variable(VariableEdit::Set {
                                                scope,
                                                name: row.name.clone(),
                                                ty: Some(ty),
                                                default: None,
                                            }));
                                        }
                                    }
                                });
                            crate::a11y_audit::name(
                                combo.response,
                                egui::WidgetType::ComboBox,
                                &tr!(
                                    "ed-logic-graph-editor-type-of",
                                    "Type of { $name }",
                                    name = row.name
                                ),
                            );
                            if let Some(text) = var_field(
                                ui,
                                state,
                                &format!("default:{key}"),
                                &literal_text(default),
                                &format!("Default of {}", row.name),
                            ) {
                                let value = current.convert(&Literal::String(text));
                                edits.push(PanelEdit::Variable(VariableEdit::Set {
                                    scope,
                                    name: row.name.clone(),
                                    ty: Some(current),
                                    default: Some(value),
                                }));
                            }
                        }
                        None => {
                            ui.weak(match scope {
                                VarScope::World => "board",
                                _ => "entity key",
                            });
                            ui.label("");
                        }
                    }
                    ui.weak(tr!(
                        "ed-logic-graph-editor-uses",
                        "{ $uses } uses",
                        uses = row.uses
                    ));
                    // A used entity key has nothing to remove; a declared one (v2) does.
                    if (scope != VarScope::Entity || row.default.is_some())
                        && crate::a11y_audit::glyph_button(
                            ui,
                            "✕",
                            &tr!(
                                "ed-logic-graph-editor-remove-variable",
                                "Remove { $name } variable { $name2 }",
                                name = scope.name(),
                                name2 = row.name
                            ),
                        )
                        .clicked()
                    {
                        edits.push(PanelEdit::Variable(VariableEdit::Remove {
                            scope,
                            name: row.name.clone(),
                        }));
                    }
                    ui.end_row();
                }
            });
    });
    ui.separator();
    ui.horizontal(|ui| {
        let ty = state.new_local_type.unwrap_or(VarType::Int);
        if let Some(name) = var_field(ui, state, "new_local", "", "New local name")
            && !name.is_empty()
        {
            edits.push(PanelEdit::Variable(VariableEdit::Set {
                scope: VarScope::Local,
                name,
                ty: Some(ty),
                default: None,
            }));
        }
        let combo = egui::ComboBox::from_id_salt("logic-new-local-type")
            .selected_text(ty.name())
            .show_ui(ui, |ui| {
                for t in VarType::ALL {
                    if ui.selectable_label(t == ty, t.name()).clicked() {
                        state.new_local_type = Some(t);
                    }
                }
            });
        crate::a11y_audit::name(
            combo.response,
            egui::WidgetType::ComboBox,
            &tr!("ed-logic-graph-editor-new-local-type", "New local type"),
        );
        ui.weak(tr!("ed-logic-graph-editor-local", "local"));
    });
    ui.horizontal(|ui| {
        if let Some(name) = var_field(ui, state, "new_board", "", "New world board name")
            && !name.is_empty()
        {
            edits.push(PanelEdit::Variable(VariableEdit::Set {
                scope: VarScope::World,
                name,
                ty: None,
                default: None,
            }));
        }
        ui.weak(tr!("ed-logic-graph-editor-world-board", "world board"));
    });
    // `.logic.ron` v2 (ADR-8900): typed entity and world variables, with the type the
    // local type menu shows.
    ui.horizontal(|ui| {
        let ty = state.new_local_type.unwrap_or(VarType::Int);
        if let Some(name) = var_field(ui, state, "new_entity_var", "", "New entity variable name")
            && !name.is_empty()
        {
            edits.push(PanelEdit::Variable(VariableEdit::Set {
                scope: VarScope::Entity,
                name,
                ty: Some(ty),
                default: None,
            }));
        }
        ui.weak(tr!(
            "ed-logic-graph-editor-entity-variable",
            "entity variable ({ $name })",
            name = ty.name()
        ));
    });
    ui.horizontal(|ui| {
        let ty = state.new_local_type.unwrap_or(VarType::Int);
        if let Some(name) = var_field(ui, state, "new_world_var", "", "New world variable, board/key")
            && !name.is_empty()
        {
            edits.push(PanelEdit::Variable(VariableEdit::Set {
                scope: VarScope::World,
                name,
                ty: Some(ty),
                default: None,
            }));
        }
        ui.weak(tr!(
            "ed-logic-graph-editor-world-variable-board-key",
            "world variable board/key ({ $name })",
            name = ty.name()
        ));
    });
}

/// The Watch list: pinned variables and condition results with their values at the snapshot, the
/// Live toggle and a field to pin a key.
fn watch_ui(ui: &mut egui::Ui, editor: &LogicEditor, state: &mut PanelState, edits: &mut Vec<PanelEdit>) {
    let watches = &editor.watches;
    ui.horizontal(|ui| {
        let mut live = watches.live;
        if ui
            .checkbox(&mut live, tr!("ed-logic-graph-editor-live", "Live"))
            .on_hover_text(tr!(
                "ed-logic-graph-editor-refresh-every-frame-while-playing",
                "Refresh every frame while playing (off: only when the graph pauses)"
            ))
            .changed()
        {
            edits.push(PanelEdit::WatchLive(live));
        }
        match &watches.snapshot {
            Some(s) => ui.weak(tr!(
                "ed-logic-graph-editor-tick-2",
                "tick { $ticks }{ $n }",
                ticks = s.ticks,
                n = if s.paused { ", paused" } else { "" }
            )),
            None => ui.weak(tr!("ed-logic-graph-editor-no-values-yet", "no values yet")),
        };
    });
    ui.horizontal(|ui| {
        let field = ui.add(
            crate::controls::floor_singleline(ui, &mut state.watch_draft)
                .id_salt("logic-watch-add")
                .hint_text(tr!("ed-logic-graph-editor-local-n", "local/n")),
        );
        let field = crate::a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-logic-graph-editor-watch-a-variable", "Watch a variable"),
        );
        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if (ui.button(tr!("ed-logic-graph-editor-watch", "Watch")).clicked() || enter)
            && !state.watch_draft.trim().is_empty()
        {
            edits.push(PanelEdit::WatchAdd(WatchItem::Key(
                state.watch_draft.trim().to_string(),
            )));
            state.watch_draft.clear();
        }
    });
    let tokens = crate::theme::ui_tokens(ui.ctx());
    egui::Grid::new("logic-watch-grid").striped(true).show(ui, |ui| {
        for (i, item) in watches.items.iter().enumerate() {
            let label = item.label(&editor.doc);
            ui.label(&label);
            match watches.values.get(i) {
                Some(Ok(v)) => ui.label(v),
                Some(Err(e)) => ui.colored_label(tokens.warn, e),
                None => ui.weak("—"),
            };
            if crate::a11y_audit::glyph_button(
                ui,
                "✕",
                &tr!(
                    "ed-logic-graph-editor-stop-watching",
                    "Stop watching { $label }",
                    label = label
                ),
            )
            .clicked()
            {
                edits.push(PanelEdit::WatchRemove(item.clone()));
            }
            ui.end_row();
        }
    });
}

#[derive(Clone)]
struct VariableDrag {
    scope: VarScope,
    name: String,
}

#[cfg(test)]
mod authoring_tests {
    use super::*;
    use crate::canvas_keys::test_input::raw;
    use crate::command::{UndoStack, undo_world};

    fn frame(
        ctx: &egui::Context,
        world: &mut World,
        mut events: Vec<egui::Event>,
        shift: bool,
    ) -> egui::accesskit::TreeUpdate {
        ctx.enable_accesskit();
        let modifiers = egui::Modifiers {
            shift,
            ..egui::Modifiers::NONE
        };
        for event in &mut events {
            if let egui::Event::PointerButton { modifiers: held, .. } = event {
                *held = modifiers;
            }
        }
        events.insert(0, egui::Event::ModifiersChanged(modifiers));
        let input = raw([1800.0, 1100.0], events);
        let mut out = ctx.run_ui(input, |ui| logic_graph_panel(ui, world));
        out.textures_delta.clear();
        out.platform_output
            .accesskit_update
            .expect("accessibility enabled")
    }

    fn button(update: &egui::accesskit::TreeUpdate, name: &str) -> egui::Pos2 {
        let bounds = update
            .nodes
            .iter()
            .find_map(|(_, n)| {
                (n.role() == egui::accesskit::Role::Button && n.label() == Some(name))
                    .then(|| n.bounds())
                    .flatten()
            })
            .unwrap_or_else(|| panic!("no button {name}"));
        egui::pos2(
            ((bounds.x0 + bounds.x1) * 0.5) as f32,
            ((bounds.y0 + bounds.y1) * 0.5) as f32,
        )
    }

    #[test]
    fn log12_variables_drag_from_list_to_empty_canvas_reads_or_writes() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        let mut editor = LogicEditor::default();
        editor.new_graph(None);
        editor.ui.show_tab(BottomTab::Variables);
        world.insert_resource(editor);
        super::super::variables::apply(
            &mut world,
            &VariableEdit::Set {
                scope: VarScope::Local,
                name: "count".into(),
                ty: Some(VarType::Int),
                default: Some(Literal::Int(9)),
            },
        )
        .expect("declare");
        let ctx = egui::Context::default();
        frame(&ctx, &mut world, vec![], false);
        for write in [false, true] {
            let update = frame(&ctx, &mut world, vec![], false);
            let from = button(&update, "Read count");
            let geometry = &world.resource::<LogicEditor>().ui.geometry;
            let transform = geometry.layer.expect("canvas layer").1;
            let to = [
                egui::pos2(950.0, 250.0),
                egui::pos2(950.0, 500.0),
                egui::pos2(1250.0, 400.0),
            ]
            .into_iter()
            .find(|p| {
                !geometry
                    .nodes
                    .values()
                    .any(|r| r.expand(20.0).contains(transform * *p))
            })
            .expect("empty canvas point");
            let expected = transform * to;
            let depth = world.resource::<UndoStack>().undo_depth();
            let pointer = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(&ctx, &mut world, vec![egui::Event::PointerMoved(from)], false);
            frame(&ctx, &mut world, vec![pointer(from, true)], false);
            frame(
                &ctx,
                &mut world,
                vec![egui::Event::PointerMoved(from + egui::vec2(20.0, 0.0))],
                false,
            );
            assert!(
                egui::DragAndDrop::has_payload_of_type::<VariableDrag>(&ctx),
                "variable drag payload"
            );
            frame(&ctx, &mut world, vec![egui::Event::PointerMoved(to)], write);
            frame(&ctx, &mut world, vec![pointer(to, false)], write);
            let e = world.resource::<LogicEditor>();
            assert_eq!(e.doc.nodes.len(), 1, "drop makes one node: {}", e.toast);
            let node = e.doc.nodes.values().next().expect("placed");
            assert!((node.pos[0] - expected.x).abs() < 0.01 && (node.pos[1] - expected.y).abs() < 0.01);
            if write {
                assert!(
                    matches!(&node.kind,LogicNodeKind::Action {task,set} if task=="logic::SetBlackboard" && set["value"]==Binding::Literal(Literal::Int(9)))
                );
            } else {
                assert_eq!(
                    node.kind,
                    LogicNodeKind::Condition {
                        condition: Condition::Has("local/count".into())
                    }
                );
            }
            assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
            assert!(undo_world(&mut world));
            assert!(world.resource::<LogicEditor>().doc.nodes.is_empty());
        }
    }

    #[test]
    fn log13_hint_canvas_and_palette_connection_share_one_undo_command() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        let mut editor = LogicEditor::default();
        editor.new_graph(None);
        world.insert_resource(editor);
        let ctx = egui::Context::default();
        frame(&ctx, &mut world, vec![], false);
        assert_eq!(
            world.resource::<LogicEditor>().ui.geometry.nodes.len(),
            2,
            "both hints are drawn"
        );
        assert!(
            world.resource::<LogicEditor>().doc.nodes.is_empty(),
            "drawing hints does not edit"
        );
        let op = LogicOp::AddAction {
            task: "logic::SetBlackboard".into(),
            set: BTreeMap::new(),
            id: None,
            at: None,
        };
        apply(
            &mut world,
            vec![PanelEdit::StarterAdd(1, op, [240.0, 160.0])],
            false,
        );
        let e = world.resource::<LogicEditor>();
        assert_eq!(e.doc.nodes.len(), 2);
        assert_eq!(e.doc.wires.len(), 1);
        assert_eq!(
            e.doc.to_def().rules[0].event,
            LogicEvent::Timer {
                every_ticks: 1,
                jitter_ticks: 0
            }
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
        assert!(undo_world(&mut world));
        assert!(world.resource::<LogicEditor>().doc.nodes.is_empty());
        frame(&ctx, &mut world, vec![], false);
        assert_eq!(
            world.resource::<LogicEditor>().ui.geometry.nodes.len(),
            2,
            "undo restores the hints"
        );
    }

    #[test]
    fn log12_keyboard_navigation_reaches_virtualized_variable_rows() {
        use crate::canvas_keys::test_input::{focused_name, frame as keys_frame, key, tab_to};
        fn list(ui: &mut egui::Ui, world: &mut World) {
            let mut editor = world.remove_resource::<LogicEditor>().expect("editor");
            let mut state = std::mem::take(&mut editor.ui);
            let mut edits = Vec::new();
            variables_ui(ui, &editor, &mut state, &mut edits);
            editor.ui = state;
            world.insert_resource(editor);
            apply(world, edits, false);
        }
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        let mut editor = LogicEditor::default();
        editor.new_graph(None);
        editor.doc.locals = (0..32)
            .map(|i| regia_ai::logic::LocalDef {
                name: format!("v{i:02}"),
                default: Literal::Int(i),
            })
            .collect();
        world.insert_resource(editor);
        let ctx = egui::Context::default();
        let size = [900.0, 280.0];
        keys_frame(&ctx, size, vec![], |ui| list(ui, &mut world));
        for index in 1..32 {
            tab_to(&ctx, size, "Next variable", true, 80, |ui| list(ui, &mut world));
            keys_frame(
                &ctx,
                size,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                |ui| list(ui, &mut world),
            );
            let tree = keys_frame(&ctx, size, vec![], |ui| list(ui, &mut world));
            assert_eq!(focused_name(&tree), Some(format!("Read v{index:02}")));
        }
        keys_frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            |ui| list(ui, &mut world),
        );
        let e = world.resource::<LogicEditor>();
        assert_eq!(e.doc.nodes.len(), 1);
        assert_eq!(
            e.doc.nodes.values().next().expect("read").kind,
            LogicNodeKind::Condition {
                condition: Condition::Has("local/v31".into())
            }
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    }

    #[test]
    fn log13_authored_high_ids_are_not_rendered_as_hints() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        let mut editor = LogicEditor::default();
        editor.new_graph(None);
        world.insert_resource(editor);
        super::super::edit(
            &mut world,
            "fixture",
            None,
            &[LogicOp::AddCondition {
                condition: Condition::Always,
                id: Some(NodeId::MAX),
                at: Some([240.0, 0.0]),
            }],
        )
        .expect("authored high id");
        let ctx = egui::Context::default();
        let tree = frame(&ctx, &mut world, vec![], false);
        let labels = crate::canvas_keys::test_input::labels_of(&tree, egui::accesskit::Role::Button);
        assert_eq!(
            labels.iter().filter(|name| name.as_str() == "Use event").count(),
            1,
            "{labels:?}"
        );
        assert!(
            world
                .resource::<LogicEditor>()
                .doc
                .nodes
                .contains_key(&NodeId::MAX)
        );
    }
}

#[cfg(test)]
mod kib_editor_graph_interaction_hover {
    use super::*;

    /// Output at (200, 100), input at (0, 100). The drawn quintic folds off that row
    /// to about (108, 120). The old run of 18 stays on y = 100, so the fold is a miss
    /// and the pin row is a false hit.
    #[test]
    fn kib_editor_graph_interaction_curved_wire_hover_hits_the_bulge() {
        let mut geometry = PinGeometry::default();
        geometry.nodes.insert(
            1,
            egui::Rect::from_min_max(egui::pos2(160.0, 90.0), egui::pos2(200.0, 110.0)),
        );
        geometry.nodes.insert(
            2,
            egui::Rect::from_min_max(egui::pos2(0.0, 90.0), egui::pos2(40.0, 110.0)),
        );
        geometry.outputs.insert(1, 100.0);
        geometry.inputs.insert(2, 100.0);
        let wires = BTreeMap::from([(1, 2)]);
        geometry.pointer = Some(egui::pos2(108.0, 120.0));
        assert_eq!(
            geometry.hovered_wire(&wires),
            Some((1, 2)),
            "the pointer sits on the curve the canvas draws"
        );
        geometry.pointer = Some(egui::pos2(100.0, 100.0));
        assert_eq!(
            geometry.hovered_wire(&wires),
            None,
            "the pin row is not the drawn wire"
        );
        geometry.pointer = Some(egui::pos2(-80.0, 100.0));
        assert_eq!(
            geometry.hovered_wire(&wires),
            None,
            "a point several points off the curve is not a hit"
        );
    }
}
