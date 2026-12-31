// SPDX-License-Identifier: MPL-2.0
//! Find usages for the animation, procedural, state tree and behavior tree graphs: which files of
//! one graph kind declare, read, write, run or call a named item, and at which node.
//!
//! A search reads every file of the graph kind under the project root (the shared project walk,
//! bounded and skipping hidden folders and `target`), so it runs only when asked (the panel's
//! Find button or `editor.graph_find_usages`), never per frame. Each hit names its node; opening a
//! hit opens the file in its editor, selects the node and pans the view to it:
//!
//! | graph | terms | node |
//! |---|---|---|
//! | `anim` (`.animgraph.ron`) | `param`: `declares`, `reads` | the editor's node id (import order) |
//! | `procgen` (`.pgraph.ron`) | `param`: `declares`, `binds`; `graph`: `calls` | the node id |
//! | `state_tree` (`.statetree.ron`) | `key`: `reads`, `writes`; `event`: `receives`; `task`: `runs` | the state name |
//! | `behavior_tree` (`.bt.ron`) | `key`: `reads`; `task`: `runs`; `state_tree`: `runs` | the node index |
//!
//! Blackboard keys match with and without the `entity/` prefix. A `graph` or `state_tree` name
//! matches a reference written relative to another folder when one path ends with the other.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ai::state_tree::{StateTreeDef, Trigger};
use regia_ai::tree::DefKind;
use regia_animation::AnimGraph;
use regia_animation::graph::IkTarget;
use regia_ecs::prelude::*;
use regia_procgen::{ProcGraph, SettingValue};
use serde_json::{Value, json};

use crate::anim::{AnimEditor, GraphModel, NodeKind};
use crate::logic_graph_editor::usages::{condition_keys, normalize_key, same_file};
use crate::shell::Panel;

/// A graph kind with a usage search.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GraphKind {
    /// Animation graphs.
    Anim,
    /// Procedural graphs.
    Procgen,
    /// State trees.
    StateTree,
    /// Behavior trees.
    BehaviorTree,
}

impl GraphKind {
    /// Every kind, in panel order.
    pub const ALL: [Self; 4] = [Self::Anim, Self::Procgen, Self::StateTree, Self::BehaviorTree];

    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Anim => "anim",
            Self::Procgen => "procgen",
            Self::StateTree => "state_tree",
            Self::BehaviorTree => "behavior_tree",
        }
    }

    /// The kind a protocol name names.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }

    /// The file suffixes searched.
    #[must_use]
    pub fn suffixes(self) -> &'static [&'static str] {
        match self {
            Self::Anim => &[".animgraph.ron"],
            Self::Procgen => &[".pgraph.ron"],
            Self::StateTree => &[".statetree.ron"],
            Self::BehaviorTree => &[".bt.ron"],
        }
    }

    /// The terms a search of this kind takes (the first is the panel's default).
    #[must_use]
    pub fn terms(self) -> &'static [&'static str] {
        match self {
            Self::Anim => &["param"],
            Self::Procgen => &["param", "graph"],
            Self::StateTree => &["key", "event", "task"],
            Self::BehaviorTree => &["key", "task", "state_tree"],
        }
    }

    fn panel(self) -> Panel {
        match self {
            Self::Anim => Panel::AnimGraph,
            Self::Procgen => Panel::ProcGraph,
            Self::StateTree => Panel::StateTreeEditor,
            Self::BehaviorTree => Panel::BehaviorTree,
        }
    }
}

/// What to search for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphQuery {
    /// Which graph files.
    pub graph: GraphKind,
    /// One of [`GraphKind::terms`].
    pub term: &'static str,
    /// The name searched.
    pub name: String,
}

/// One use of the searched item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphUsage {
    /// The file (absolute).
    pub path: PathBuf,
    /// The node (see the module table); `None` for a graph-level use.
    pub node: Option<String>,
    /// `declares`, `reads`, `writes`, `binds`, `calls`, `receives` or `runs`.
    pub how: &'static str,
    /// Where in the node (`blend alpha`, `enter condition`, a setting name, ...).
    pub detail: String,
}

impl GraphUsage {
    /// As protocol JSON (`index` is its place in the answer; `path` is project-relative when
    /// under `root`).
    #[must_use]
    pub fn to_json(&self, index: usize, root: &Path) -> Value {
        json!({
            "index": index,
            "path": shown(&self.path, root),
            "node": self.node,
            "how": self.how,
            "detail": self.detail,
        })
    }

    /// The list row text: `path  node  how (detail)`.
    #[must_use]
    pub fn row_text(&self, root: &Path) -> String {
        let node = self
            .node
            .as_deref()
            .map(|n| format!("  #{n}"))
            .unwrap_or_default();
        let detail = if self.detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.detail)
        };
        format!("{}{node}  {}{detail}", shown(&self.path, root), self.how)
    }
}

fn shown(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// A search's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphAnswer {
    /// The query.
    pub query: GraphQuery,
    /// The uses, by file then node.
    pub usages: Vec<GraphUsage>,
    /// Files of the kind read.
    pub files: usize,
}

/// The panel find bar's fields for one graph kind (view state).
#[derive(Clone, Debug, Default)]
pub struct FindBar {
    /// Index into [`GraphKind::terms`].
    pub term: usize,
    /// The name field.
    pub name: String,
}

/// The last answer of each graph kind and the panels' find bars (view state: off the undo stack).
#[derive(Resource, Default)]
pub struct GraphUsages {
    /// The last answer per graph kind.
    pub last: BTreeMap<GraphKind, GraphAnswer>,
    /// The find bar per graph kind.
    pub bars: BTreeMap<GraphKind, FindBar>,
    /// Searches run (each reads the kind's files once).
    pub searches: u64,
    /// Why the last open of a row failed, per graph kind (cleared by the next search or open).
    pub open_error: BTreeMap<GraphKind, String>,
    applied_frame: BTreeMap<GraphKind, u64>,
}

/// One use found in one file: `(term, name, how, node, detail)`.
type Fact = (&'static str, String, &'static str, Option<String>, String);

fn push_ik(out: &mut Vec<(String, String)>, target: &IkTarget, what: &str) {
    if let IkTarget::Param(p) = target {
        out.push((p.clone(), format!("{what} target")));
    }
}

fn push_opt(out: &mut Vec<(String, String)>, param: Option<&String>, what: &str) {
    if let Some(p) = param {
        out.push((p.clone(), what.to_string()));
    }
}

/// The parameters one animation editor node reads: `(parameter, where)`.
fn anim_node_reads(kind: &NodeKind) -> Vec<(String, String)> {
    let mut out = Vec::new();
    match kind {
        NodeKind::BlendSpace1D(n) => out.push((n.space.param.clone(), "blend space".into())),
        NodeKind::BlendSpace2D(n) => {
            out.push((n.space.param_x.clone(), "blend space x".into()));
            out.push((n.space.param_y.clone(), "blend space y".into()));
        }
        NodeKind::StateMachine(m) => {
            for transition in &m.transitions {
                for condition in &transition.conditions {
                    use regia_animation::state_machine::Condition as C;
                    if let C::Float { param, .. }
                    | C::Int { param, .. }
                    | C::Bool { param, .. }
                    | C::Trigger { param } = condition
                    {
                        out.push((param.clone(), format!("transition to {}", transition.to)));
                    }
                }
            }
        }
        NodeKind::Blend { alpha_param } => out.push((alpha_param.clone(), "blend alpha".into())),
        NodeKind::Additive { weight_param } => out.push((weight_param.clone(), "additive weight".into())),
        NodeKind::Layer { layers } => {
            for layer in layers {
                out.push((layer.weight_param.clone(), "layer weight".into()));
            }
        }
        NodeKind::TwoBoneIK(n) => {
            push_ik(&mut out, &n.target, "two-bone IK");
            push_opt(&mut out, n.pole.as_ref(), "two-bone IK pole");
            push_opt(&mut out, n.weight_param.as_ref(), "two-bone IK weight");
        }
        NodeKind::LookAt(n) => {
            push_ik(&mut out, &n.target, "look-at");
            push_opt(&mut out, n.weight_param.as_ref(), "look-at weight");
        }
        NodeKind::ChainIK(n) => {
            push_ik(&mut out, &n.target, "chain IK");
            push_opt(&mut out, n.pole.as_ref(), "chain IK pole");
            push_opt(&mut out, n.weight_param.as_ref(), "chain IK weight");
        }
        NodeKind::BodyAim(n) => {
            push_ik(&mut out, &n.target, "body aim");
            push_opt(&mut out, n.weight_param.as_ref(), "body aim weight");
        }
        NodeKind::StrideWarp(n) => {
            out.push((n.ground_speed_param.clone(), "stride warp ground speed".into()))
        }
        NodeKind::OrientationWarp(n) => {
            out.push((n.heading_param.clone(), "orientation warp heading".into()))
        }
        NodeKind::FullBodyIk(n) => {
            for e in &n.effectors {
                push_ik(&mut out, &e.target, "full-body IK effector");
                push_opt(&mut out, e.pole.as_ref(), "full-body IK effector pole");
                push_opt(&mut out, e.weight_param.as_ref(), "full-body IK effector weight");
            }
            push_opt(&mut out, n.weight_param.as_ref(), "full-body IK weight");
        }
        NodeKind::HandGrip(n) => {
            push_opt(&mut out, n.pole.as_ref(), "hand grip pole");
            push_opt(&mut out, n.weight_param.as_ref(), "hand grip weight");
        }
        NodeKind::Clip(_) | NodeKind::RootMotion { .. } | NodeKind::Slot { .. } => {}
    }
    out.retain(|(name, _)| !name.is_empty());
    out
}

/// The animation graph's uses, with nodes numbered as the editor numbers them on open.
fn anim_facts(text: &str) -> Vec<Fact> {
    let Ok(graph) = AnimGraph::from_ron_str(text) else {
        return Vec::new();
    };
    let model = GraphModel::from_graph(&graph, &BTreeMap::new());
    let mut out: Vec<Fact> = model
        .parameters
        .iter()
        .map(|p| ("param", p.0.clone(), "declares", None, "parameter".to_string()))
        .collect();
    for (id, node) in &model.nodes {
        for (name, what) in anim_node_reads(&node.kind) {
            out.push(("param", name, "reads", Some(id.to_string()), what));
        }
    }
    out
}

fn binds_in(value: &SettingValue, out: &mut Vec<String>) {
    if let Some(name) = value.as_bind() {
        out.push(name.to_string());
        return;
    }
    match value {
        SettingValue::Call(_, items) | SettingValue::Tuple(items) | SettingValue::List(items) => {
            for item in items {
                binds_in(item, out);
            }
        }
        SettingValue::Record(_, fields) => {
            for (_, item) in fields {
                binds_in(item, out);
            }
        }
        SettingValue::Map(entries) => {
            for (_, item) in entries {
                binds_in(item, out);
            }
        }
        _ => {}
    }
}

fn procgen_facts(text: &str) -> Vec<Fact> {
    let Ok(graph) = ProcGraph::from_ron(text) else {
        return Vec::new();
    };
    let mut out: Vec<Fact> = graph
        .params
        .iter()
        .map(|p| ("param", p.name.clone(), "declares", None, "parameter".to_string()))
        .collect();
    for (id, node) in &graph.nodes {
        for (setting, value) in &node.settings {
            let mut binds = Vec::new();
            binds_in(value, &mut binds);
            out.extend(
                binds
                    .into_iter()
                    .map(|name| ("param", name, "binds", Some(id.to_string()), setting.clone())),
            );
        }
        if regia_procgen::graph::CALL_NODES.contains(&node.ty.as_str())
            && let Some(target) = node.settings.get("graph").and_then(SettingValue::as_text)
            && !target.is_empty()
        {
            out.push((
                "graph",
                target.to_string(),
                "calls",
                Some(id.to_string()),
                node.ty.clone(),
            ));
        }
    }
    out
}

fn state_tree_facts(text: &str) -> Vec<Fact> {
    let Ok(def) = StateTreeDef::from_ron(text) else {
        return Vec::new();
    };
    let mut out: Vec<Fact> = def
        .ambient
        .iter()
        .map(|t| ("task", t.clone(), "runs", None, "ambient task".to_string()))
        .collect();
    if !def.state_key.is_empty() {
        out.push((
            "key",
            def.state_key.clone(),
            "writes",
            None,
            "active state name".into(),
        ));
    }
    for state in &def.states {
        let node = Some(state.name.clone());
        let mut keys = Vec::new();
        condition_keys(&state.enter, &mut keys);
        out.extend(
            keys.into_iter()
                .map(|k| ("key", k, "reads", node.clone(), "enter condition".into())),
        );
        for transition in &state.transitions {
            let what = format!("transition {:?}", transition.target);
            let mut keys = Vec::new();
            condition_keys(&transition.condition, &mut keys);
            out.extend(
                keys.into_iter()
                    .map(|k| ("key", k, "reads", node.clone(), what.clone())),
            );
            if let Trigger::Event(event) = &transition.trigger {
                out.push(("event", event.clone(), "receives", node.clone(), what.clone()));
            }
        }
        if let Some(utility) = &state.utility {
            out.push((
                "key",
                utility.key.clone(),
                "reads",
                node.clone(),
                "utility".into(),
            ));
        }
        for key in state.enter_set.keys() {
            out.push(("key", key.clone(), "writes", node.clone(), "on enter".into()));
        }
        for task in &state.tasks {
            out.push(("task", task.clone(), "runs", node.clone(), "state task".into()));
        }
    }
    out
}

fn behavior_tree_facts(text: &str) -> Vec<Fact> {
    let Ok(def) = regia_ai::bt_edit::parse_bt_ron(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (index, node) in def.nodes.iter().enumerate() {
        let at = Some(index.to_string());
        let named = |what: &str| {
            if node.name.is_empty() {
                what.to_string()
            } else {
                format!("{what} {}", node.name)
            }
        };
        match node.kind {
            DefKind::Condition => out.push(("key", node.key.clone(), "reads", at, named("condition"))),
            DefKind::Compare => {
                out.push(("key", node.key.clone(), "reads", at.clone(), named("compare")));
                if !node.rhs_key.is_empty() {
                    out.push((
                        "key",
                        node.rhs_key.clone(),
                        "reads",
                        at,
                        named("compare right side"),
                    ));
                }
            }
            DefKind::Leaf => out.push(("task", node.task.clone(), "runs", at, named("leaf"))),
            DefKind::Service => out.push(("task", node.task.clone(), "runs", at, named("service"))),
            DefKind::StateTree => {
                out.push(("state_tree", node.task.clone(), "runs", at, named("state tree")))
            }
            _ => {}
        }
    }
    out.retain(|f| !f.1.is_empty());
    out
}

fn facts(graph: GraphKind, text: &str) -> Vec<Fact> {
    match graph {
        GraphKind::Anim => anim_facts(text),
        GraphKind::Procgen => procgen_facts(text),
        GraphKind::StateTree => state_tree_facts(text),
        GraphKind::BehaviorTree => behavior_tree_facts(text),
    }
}

fn same_ref(a: &str, b: &str) -> bool {
    let a = a.replace('\\', "/");
    let b = b.replace('\\', "/");
    let a = a.trim_start_matches("./");
    let b = b.trim_start_matches("./");
    a == b || a.ends_with(&format!("/{b}")) || b.ends_with(&format!("/{a}"))
}

fn matches(term: &str, wanted: &str, found: &str) -> bool {
    match term {
        "key" => normalize_key(wanted) == normalize_key(found),
        "graph" | "state_tree" => same_ref(wanted, found),
        _ => wanted == found,
    }
}

/// Searches the project under `root` (no world: the search core and its tests).
#[must_use]
pub fn search(root: &Path, query: &GraphQuery) -> GraphAnswer {
    let _span = tracing::info_span!(target: "regia_editor", "graph_find_usages", graph = query.graph.name())
        .entered();
    let files = crate::matgraph_editor::usages::project_files(root, query.graph.suffixes());
    let mut usages = Vec::new();
    for path in &files {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for (term, name, how, node, detail) in facts(query.graph, &text) {
            if term == query.term && matches(term, &query.name, &name) {
                usages.push(GraphUsage {
                    path: path.clone(),
                    node,
                    how,
                    detail,
                });
            }
        }
    }
    usages.sort_by(|a, b| a.path.cmp(&b.path));
    GraphAnswer {
        query: query.clone(),
        usages,
        files: files.len(),
    }
}

/// Searches the open project and keeps the answer as the kind's last one (the panel lists it).
pub fn find(world: &mut World, query: &GraphQuery) -> GraphAnswer {
    let root = crate::agent_ext::agent_root(world);
    let answer = search(&root, query);
    let mut usages = world.get_resource_or_insert_with(GraphUsages::default);
    usages.searches += 1;
    usages.last.insert(query.graph, answer.clone());
    answer
}

/// Fills `graph`'s Find usages bar with `term` and `name` and runs the search (a per-item
/// **Find usages** button). `term` falls back to the kind's first term when it is not one of
/// [`GraphKind::terms`].
pub fn find_term(world: &mut World, graph: GraphKind, term: &str, name: &str) -> GraphAnswer {
    let terms = graph.terms();
    let index = terms.iter().position(|t| *t == term).unwrap_or(0);
    {
        let mut usages = world.get_resource_or_insert_with(GraphUsages::default);
        usages.bars.insert(
            graph,
            FindBar {
                term: index,
                name: name.to_string(),
            },
        );
        usages.open_error.remove(&graph);
    }
    find(
        world,
        &GraphQuery {
            graph,
            term: terms[index],
            name: name.to_string(),
        },
    )
}

/// Why an open refused: `(code, message)`.
pub type OpenRefusal = (&'static str, String);

fn unsaved(path: &Path) -> OpenRefusal {
    (
        "unsaved_changes",
        format!(
            "the open graph has unsaved changes: save it before opening {}",
            path.display()
        ),
    )
}

fn open_anim(world: &mut World, path: &Path, node: Option<&str>) -> Result<(), OpenRefusal> {
    let mut editor = world.get_resource_or_insert_with(AnimEditor::default);
    let open = editor.graph_path.as_deref().is_some_and(|p| same_file(p, path));
    if !open {
        if editor.graph_path.is_some() && editor.graph_dirty() {
            return Err(unsaved(path));
        }
        editor.open_graph(path).map_err(|e| ("open_failed", e))?;
    }
    let Some(node) = node else {
        return Ok(());
    };
    let id: crate::anim::NodeId = node
        .parse()
        .map_err(|_| ("unknown_node", format!("`{node}` is not a node id")))?;
    let scope = editor
        .docs
        .graph
        .node(id)
        .map(|n| n.scope.clone())
        .map_err(|e| ("unknown_node", e))?;
    editor.ui.scope = Some(scope);
    editor.ui.machine_view = None;
    editor.ui.selected_node = Some(id);
    editor.ui.frame_node = Some(id);
    Ok(())
}

fn open_procgen(world: &mut World, path: &Path, node: Option<&str>) -> Result<(), OpenRefusal> {
    crate::procgen::install_if_missing(world);
    let rel = crate::procgen::doc::project_relative(world, path);
    let doc = world.get_resource::<crate::procgen::doc::ProcGraphDoc>();
    // Both paths are project-relative: a suffix match would treat a same-named document in
    // another folder as the open one.
    let open = doc.is_some_and(|d| {
        d.path
            .as_deref()
            .is_some_and(|p| p.replace('\\', "/") == rel.replace('\\', "/"))
    });
    if !open {
        if doc.is_some_and(|d| d.path.is_some() && d.dirty()) {
            return Err(unsaved(path));
        }
        crate::procgen::doc::open(world, &rel).map_err(|e| ("open_failed", e.to_string()))?;
    }
    let Some(node) = node else {
        return Ok(());
    };
    let id: u32 = node
        .parse()
        .map_err(|_| ("unknown_node", format!("`{node}` is not a node id")))?;
    let mut doc = world.resource_mut::<crate::procgen::doc::ProcGraphDoc>();
    if !doc.graph.nodes.contains_key(&id) {
        return Err(("unknown_node", format!("no node {id} in {}", path.display())));
    }
    doc.selection = std::collections::BTreeSet::from([id]);
    crate::procgen::panel::request_frame(world, id);
    Ok(())
}

fn open_state_tree(world: &mut World, path: &Path, node: Option<&str>) -> Result<(), OpenRefusal> {
    let mut editor = world.get_resource_or_insert_with(crate::state_tree_editor::StEditor::default);
    let open = editor.path.as_deref().is_some_and(|p| same_file(p, path));
    if !open {
        if editor.has_unsaved_work() {
            return Err(unsaved(path));
        }
        editor.open(path).map_err(|e| ("open_failed", e))?;
    }
    if let Some(node) = node {
        if !editor.doc.states.iter().any(|s| s.name == node) {
            return Err(("unknown_node", format!("no state `{node}` in {}", path.display())));
        }
        editor.selected = Some(node.to_string());
        editor.ui.reveal = true;
    }
    Ok(())
}

fn open_behavior_tree(world: &mut World, path: &Path, node: Option<&str>) -> Result<(), OpenRefusal> {
    let mut editor = world.get_resource_or_insert_with(crate::bt_editor::BtEditor::default);
    let open = editor.path.as_deref().is_some_and(|p| same_file(p, path));
    if !open {
        if editor.has_unsaved_work() {
            return Err(unsaved(path));
        }
        editor.open(path).map_err(|e| ("open_failed", e))?;
    }
    if let Some(node) = node {
        let index: usize = node
            .parse()
            .ok()
            .filter(|i| *i < editor.doc.nodes.len())
            .ok_or_else(|| ("unknown_node", format!("no node {node} in {}", path.display())))?;
        editor.selected = Some(index);
        editor.ui.reveal = true;
    }
    Ok(())
}

/// Opens row `index` of `graph`'s last answer: the file in its editor (unless already open), the
/// node selected and the view panned to it, and the editor's panel shown. Returns the row.
///
/// # Errors
///
/// `no_search`, `usage_missing`, `unsaved_changes` (another file of the kind is open with unsaved
/// changes), `open_failed`, `unknown_node` (the file changed since the search).
pub fn open_hit(world: &mut World, graph: GraphKind, index: usize) -> Result<GraphUsage, OpenRefusal> {
    let usage = {
        let last = world
            .get_resource::<GraphUsages>()
            .and_then(|u| u.last.get(&graph))
            .ok_or((
                "no_search",
                format!("no {} usage search has run yet", graph.name()),
            ))?;
        last.usages.get(index).cloned().ok_or((
            "usage_missing",
            format!("the last answer has {} row(s); no row {index}", last.usages.len()),
        ))?
    };
    let node = usage.node.as_deref();
    match graph {
        GraphKind::Anim => open_anim(world, &usage.path, node)?,
        GraphKind::Procgen => open_procgen(world, &usage.path, node)?,
        GraphKind::StateTree => open_state_tree(world, &usage.path, node)?,
        GraphKind::BehaviorTree => open_behavior_tree(world, &usage.path, node)?,
    }
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(graph.panel()),
    );
    Ok(usage)
}

enum BarAction {
    Find(GraphQuery),
    Open(usize),
}

/// The panel's Find usages section for `graph`: a term picker, a name field, a Find button and
/// the last answer, one focusable row per use (Enter or a click opens it at its node).
pub fn find_bar(ui: &mut egui::Ui, world: &mut World, graph: GraphKind) {
    let root = crate::agent_ext::agent_root(world);
    let mut usages = world.get_resource_or_insert_with(GraphUsages::default);
    let mut actions = Vec::new();
    let terms = graph.terms();
    let bar = usages.bars.entry(graph).or_default();
    bar.term = bar.term.min(terms.len().saturating_sub(1));
    ui.horizontal_wrapped(|ui| {
        let label = ui.label(tr!("ed-graph-usages-find-usages-of", "Find usages of"));
        egui::ComboBox::from_id_salt(("graph-usages-term", graph.name()))
            .selected_text(terms[bar.term])
            .show_ui(ui, |ui| {
                for (i, term) in terms.iter().enumerate() {
                    ui.selectable_value(&mut bar.term, i, *term);
                }
            })
            .response
            .labelled_by(label.id);
        let field = ui
            .add(
                crate::controls::floor_singleline(ui, &mut bar.name)
                    .hint_text(tr!("ed-graph-usages-name", "name")),
            )
            .labelled_by(label.id);
        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let name = bar.name.trim();
        let find = ui
            .add_enabled(
                !name.is_empty(),
                egui::Button::new(tr!("ed-graph-usages-find", "Find")),
            )
            .clicked();
        if (find || enter) && !name.is_empty() {
            actions.push(BarAction::Find(GraphQuery {
                graph,
                term: terms[bar.term],
                name: name.to_string(),
            }));
        }
    });
    if let Some(answer) = usages.last.get(&graph) {
        ui.strong(tr!(
            "ed-graph-usages-count",
            "{ $len ->\n    [one] { $len } use\n   *[other] { $len } uses\n} of { $term } \"{ $name }\" in { $files ->\n    [one] { $files } file\n   *[other] { $files } files\n}",
            len = answer.usages.len(),
            term = answer.query.term,
            name = answer.query.name.clone(),
            files = answer.files
        ));
        if answer.usages.is_empty() {
            ui.weak(tr!("ed-graph-usages-none", "No file of this kind uses it."));
        }
        egui::ScrollArea::vertical()
            .id_salt(("graph-usages-rows", graph.name()))
            .max_height(ui.text_style_height(&egui::TextStyle::Body) * 8.0)
            .show(ui, |ui| {
                for (i, usage) in answer.usages.iter().enumerate() {
                    let response = ui
                        .add(egui::Button::new(usage.row_text(&root)).frame(false))
                        .on_hover_text(tr!("ed-graph-usages-open-hint", "Open it at the node"));
                    if response.clicked() {
                        actions.push(BarAction::Open(i));
                    }
                }
            });
    }
    if let Some(error) = usages.open_error.get(&graph) {
        ui.colored_label(crate::theme::ui_tokens(ui.ctx()).accents.error_text, error);
    }
    if actions.is_empty() {
        return;
    }
    // egui may run a panel twice in one frame: apply one pass's actions per frame.
    let frame = ui.ctx().cumulative_frame_nr();
    if usages.applied_frame.get(&graph) == Some(&frame) {
        return;
    }
    usages.applied_frame.insert(graph, frame);
    for action in actions {
        match action {
            BarAction::Find(query) => {
                find(world, &query);
                world
                    .get_resource_or_insert_with(GraphUsages::default)
                    .open_error
                    .remove(&graph);
            }
            BarAction::Open(index) => {
                let result = open_hit(world, graph, index);
                let mut usages = world.get_resource_or_insert_with(GraphUsages::default);
                match result {
                    Ok(_) => usages.open_error.remove(&graph),
                    Err((_, message)) => usages.open_error.insert(graph, message),
                };
            }
        }
    }
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn refused(code: &str, message: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

const PARAMS: [ParamSchema; 4] = [
    ParamSchema {
        name: "graph",
        kind: "string",
        required: true,
        description: "Which graph files: `anim`, `procgen`, `state_tree` or `behavior_tree`.",
    },
    ParamSchema {
        name: "term",
        kind: "string",
        required: false,
        description: "What the name is: anim `param`; procgen `param` or `graph` (a called graph path); state_tree \
                      `key`, `event` or `task`; behavior_tree `key`, `task` or `state_tree` (a path). Default: the \
                      graph's first term.",
    },
    ParamSchema {
        name: "name",
        kind: "string",
        required: true,
        description: "The name searched (keys match with and without `entity/`; paths match when one ends with the other).",
    },
    ParamSchema {
        name: "open",
        kind: "number",
        required: false,
        description: "Open this row (`index`) of the answer, as a click on it: the file opens in its editor, the \
                      node is selected and the view pans to it.",
    },
];

/// `editor.graph_find_usages`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.graph_find_usages",
            tool: "graph_find_usages",
            description: "Find usages in animation, procedural, state tree or behavior tree graphs: which files of the \
                          kind declare, read, write, bind, call, receive or run a name, and at which node. What the \
                          graph panels' Find usages section does; the answer fills it. `open` follows a row: the file \
                          opens in its editor at the node.",
            params: &PARAMS,
            result: "{ graph, term, name, usages: [{ index, path, node, how, detail }], files, opened? }",
            mutating: false,
            permission: Permission::Read,
        },
        find_usages_method as Handler,
    )]
}

fn find_usages_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let graph = match params.get("graph") {
        Some(Value::String(s)) => GraphKind::parse(s).ok_or_else(|| {
            refused(
                "graph_usage_invalid",
                format!("unknown graph kind `{s}`"),
                "pass anim, procgen, state_tree or behavior_tree",
            )
        })?,
        _ => {
            return Err(refused(
                "graph_usage_invalid",
                "`graph` is required",
                "pass anim, procgen, state_tree or behavior_tree",
            ));
        }
    };
    let term = match params.get("term") {
        None | Some(Value::Null) => graph.terms()[0],
        Some(Value::String(s)) => graph.terms().iter().copied().find(|t| t == s).ok_or_else(|| {
            refused(
                "graph_usage_invalid",
                format!("`{s}` is not a {} term", graph.name()),
                &format!("pass one of {}", graph.terms().join(", ")),
            )
        })?,
        Some(_) => {
            return Err(refused(
                "graph_usage_invalid",
                "`term` must be a string",
                "pass a term name",
            ));
        }
    };
    let name = match params.get("name") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            return Err(refused(
                "graph_usage_invalid",
                "`name` must be a non-empty string",
                "pass the name to search",
            ));
        }
    };
    let open = match params.get("open") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or_else(|| {
            refused(
                "graph_usage_invalid",
                "`open` must be a row index",
                "take `index` from usages of this answer",
            )
        })?),
    };
    let query = GraphQuery { graph, term, name };
    let answer = find(world, &query);
    let root = crate::agent_ext::agent_root(world);
    let mut out = json!({
        "graph": graph.name(),
        "term": term,
        "name": query.name,
        "usages": answer.usages.iter().enumerate().map(|(i, u)| u.to_json(i, &root)).collect::<Vec<_>>(),
        "files": answer.files,
    });
    if let Some(index) = open {
        let usage = open_hit(world, graph, index).map_err(|(code, message)| {
            refused(
                code,
                message,
                "take `index` from usages of this answer; save the open graph before opening another",
            )
        })?;
        out["opened"] = json!({ "path": shown(&usage.path, &root), "node": usage.node });
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
