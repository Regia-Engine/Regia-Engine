// SPDX-License-Identifier: MPL-2.0
//! The open animation graph's problems in the editor-wide Problems panel (ADR-10217 (6), the anim
//! part of P-185): what Save would refuse or drop, one row each, linked to the node it is on.
//!
//! The rows come from the graph's own checks, the ones Save runs (`GraphModel::compile_blamed`,
//! then the asset graph's `validate`), so the panel and Save cannot disagree:
//!
//! - `compile_error` (error): no output node, an unconnected input, a node reached twice, a state
//!   machine without states or a state without an output; compiling stops at the first one, so
//!   there is at most one such row. Its node is the node the error is on.
//! - `validation_error` (error): the compiled graph fails validation (an undeclared parameter, a
//!   transition to a missing state); not tied to one node.
//! - `unreachable_node` (warning): a node no path from the output reaches; Save leaves it out.
//!
//! The rows are computed once per document revision (`AnimEditor::revision`) and graph file, and
//! shared by every frame that asks, so a frame with the panel open costs one comparison.

use std::path::PathBuf;
use std::sync::Arc;

use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::AnimEditor;
use super::model::NodeId;

/// One animation graph row of the Problems panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimProblemRow {
    /// The graph file (`(unsaved graph)` before its first save).
    pub path: String,
    /// The node the problem is on (`None`: the whole graph).
    pub node: Option<NodeId>,
    /// `error` or `warning`.
    pub severity: &'static str,
    /// `compile_error`, `validation_error` or `unreachable_node`.
    pub code: &'static str,
    /// What is wrong.
    pub message: String,
}

impl AnimProblemRow {
    /// The row as the Problems panel shows it.
    #[must_use]
    pub fn line(&self) -> String {
        match self.node {
            Some(n) => format!(
                "{} {} {} node {n}: {}",
                self.severity, self.code, self.path, self.message
            ),
            None => format!("{} {} {}: {}", self.severity, self.code, self.path, self.message),
        }
    }

    /// As protocol JSON (`index` is its place in the list).
    #[must_use]
    pub fn to_json(&self, index: usize) -> Value {
        json!({
            "index": index,
            "path": self.path,
            "node": self.node,
            "severity": self.severity,
            "code": self.code,
            "message": self.message,
        })
    }
}

/// The rows of the last revision asked for (a world resource the first [`rows`] call inserts).
#[derive(Resource, Default)]
pub struct AnimProblemsCache {
    key: Option<(u64, Option<PathBuf>)>,
    rows: Arc<Vec<AnimProblemRow>>,
    /// How many times the rows were computed (tests read it to prove the cache).
    pub computed: u64,
}

/// The problems of a graph saved at `path` (`None`: never saved).
#[must_use]
pub fn graph_rows(graph: &super::model::GraphModel, path: Option<&std::path::Path>) -> Vec<AnimProblemRow> {
    let path = path.map_or_else(|| "(unsaved graph)".to_string(), |p| p.display().to_string());
    let row = |node, severity, code, message| AnimProblemRow {
        path: path.clone(),
        node,
        severity,
        code,
        message,
    };
    match graph.compile_blamed() {
        Err((message, node)) => vec![row(node, "error", "compile_error", message)],
        Ok(compiled) => {
            let mut out = Vec::new();
            if let Err(err) = compiled.graph.validate() {
                out.push(row(None, "error", "validation_error", err.to_string()));
            }
            for id in &compiled.unreachable {
                let label = graph.node(*id).map_or("node", |n| n.kind.label());
                out.push(row(
                    Some(*id),
                    "warning",
                    "unreachable_node",
                    format!("{label} is not connected to the output; Save leaves it out"),
                ));
            }
            out
        }
    }
}

/// Whether an animation graph is open: it has a file, at least one node, or edits since the
/// empty default (an edited graph that was never saved, KI-ED-072).
fn graph_open(editor: &AnimEditor) -> bool {
    editor.graph_path.is_some()
        || !editor.docs.graph.nodes.is_empty()
        || editor.docs.graph != super::model::GraphModel::default()
}

/// The open graph's problems as Problems rows (empty with no graph open), once per revision.
pub fn rows(world: &mut World) -> Arc<Vec<AnimProblemRow>> {
    let Some(editor) = world.get_resource::<AnimEditor>().filter(|e| graph_open(e)) else {
        return Arc::default();
    };
    let key = (editor.revision, editor.graph_path.clone());
    if let Some(cache) = world.get_resource::<AnimProblemsCache>()
        && cache.key.as_ref() == Some(&key)
    {
        return cache.rows.clone();
    }
    let _span = tracing::info_span!(target: "regia_editor", "anim_graph_problems").entered();
    let rows = Arc::new(graph_rows(&editor.docs.graph, editor.graph_path.as_deref()));
    let mut cache = world.get_resource_or_insert_with(AnimProblemsCache::default);
    cache.key = Some(key);
    cache.rows = rows.clone();
    cache.computed += 1;
    rows
}

/// The rows as `editor.problems_panel` answers them (`anim_graph`).
pub fn rows_json(world: &mut World) -> Value {
    json!(
        rows(world)
            .iter()
            .enumerate()
            .map(|(i, r)| r.to_json(i))
            .collect::<Vec<_>>()
    )
}

/// Follows a Problems link: shows the node's canvas (the root or its state's sub-graph), selects
/// the node and brings the Anim Graph panel forward. A row without a node only brings the panel
/// forward.
///
/// # Errors
///
/// `anim_problem_missing` (no row `index`), `unknown_node` (the node is gone).
pub fn open_problem(world: &mut World, index: usize) -> Result<AnimProblemRow, (&'static str, String)> {
    let rows = rows(world);
    let row = rows.get(index).cloned().ok_or_else(|| {
        (
            "anim_problem_missing",
            format!(
                "there is no animation graph problem {index} ({} listed)",
                rows.len()
            ),
        )
    })?;
    if let Some(node) = row.node {
        let mut editor = world
            .get_resource_mut::<AnimEditor>()
            .ok_or(("anim_problem_missing", "no animation graph is open".to_string()))?;
        let scope = editor
            .docs
            .graph
            .node(node)
            .map(|n| n.scope.clone())
            .map_err(|_| ("unknown_node", format!("node {node} is no longer in the graph")))?;
        editor.ui.scope = Some(scope);
        editor.ui.machine_view = None;
        editor.ui.selected_node = Some(node);
        editor.toast = format!("node {node}");
    }
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::AnimGraph),
    );
    Ok(row)
}

/// The animation graph section of the Problems panel (drawn under the logic graph's; nothing with
/// no graph open or no problem). A row is a focusable button: Enter or a click opens its node.
pub fn problems_section(ui: &mut egui::Ui, world: &mut World) {
    let rows = rows(world);
    if rows.is_empty() {
        return;
    }
    let tokens = crate::theme::tokens(world).clone();
    ui.separator();
    ui.strong(tr!(
        "ed-anim-animation-graph",
        "Animation graph ({ $len })",
        len = rows.len()
    ));
    let mut picked = None;
    for (index, row) in rows.iter().enumerate() {
        let color = if row.severity == "error" {
            tokens.error
        } else {
            tokens.warn
        };
        let response = ui.add(egui::Button::new(egui::RichText::new(row.line()).color(color)).frame(false));
        let response = match row.node {
            Some(_) => response.on_hover_text(tr!(
                "ed-anim-open-the-graph-at-this",
                "Open the graph at this node"
            )),
            None => response.on_hover_text(tr!(
                "ed-anim-open-the-anim-graph-panel",
                "Open the Anim Graph panel"
            )),
        };
        if response.clicked() {
            picked = Some(index);
        }
    }
    // One link per frame (egui may run the panel twice in a frame).
    if let Some(index) = picked
        && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("anim-problems-open"))
        && let Err((code, message)) = open_problem(world, index)
    {
        world.get_resource_or_insert_with(AnimEditor::default).toast = format!("{message} ({code})");
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{Value, json};

    use super::super::model::Scope;
    use super::*;
    use crate::canvas_keys::test_input::{frame, key, tab_to};

    const SIZE: [f32; 2] = [1400.0, 2000.0];

    /// The real agent dispatcher: requests go through `AgentInbox` and one app update.
    struct Dispatch {
        app: crate::engine::app::App,
        sender: crossbeam_channel::Sender<regia_agent::server::Inbound>,
    }

    impl Dispatch {
        fn new(root: &Path) -> Self {
            let mut app = crate::engine::app::App::new();
            app.add_plugins(crate::engine::app::MinimalPlugins);
            app.insert_resource(regia_agent::AgentSettings {
                project_dir: Some(root.to_path_buf()),
            });
            app.add_plugins(regia_agent::AgentPlugin);
            crate::agent_ext::install(app.world_mut());
            app.finish_plugins();
            let (sender, inbox) = crossbeam_channel::unbounded();
            app.insert_resource(regia_agent::AgentInbox(inbox));
            Self { app, sender }
        }

        fn call(&mut self, method: &str, params: Value) -> regia_agent::protocol::Response {
            let (reply, answer) = crossbeam_channel::bounded(1);
            self.sender
                .send(regia_agent::server::Inbound {
                    request: regia_agent::protocol::Request {
                        jsonrpc: "2.0".into(),
                        id: Some(json!(1)),
                        method: method.into(),
                        params,
                    },
                    reply,
                })
                .expect("agent inbox");
            self.app.update();
            answer.try_recv().expect("dispatch answers in one frame")
        }

        fn ok(&mut self, method: &str, params: Value) -> Value {
            let response = self.call(method, params);
            assert!(response.error.is_none(), "{method}: {:?}", response.error);
            response.result.expect("result")
        }

        fn code(&mut self, method: &str, params: Value) -> String {
            let response = self.call(method, params);
            let error = response.error.unwrap_or_else(|| panic!("{method} must fail"));
            error
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        }
    }

    fn node_id(answer: &Value) -> u64 {
        answer["node"].as_u64().expect("node id")
    }

    /// A graph whose output is a Blend with input `b` unconnected, plus one stray clip.
    fn broken(d: &mut Dispatch) -> (u64, u64) {
        d.ok("editor.anim_open", json!({ "create": true }));
        d.ok("editor.anim_param", json!({ "name": "Alpha" }));
        let blend = node_id(&d.ok(
            "editor.anim_add_node",
            json!({ "kind": "blend", "data": { "alpha_param": "Alpha" } }),
        ));
        let a = node_id(&d.ok(
            "editor.anim_add_node",
            json!({ "kind": "clip", "data": { "clip": "Walk" } }),
        ));
        d.ok("editor.anim_connect", json!({ "child": blend }));
        d.ok(
            "editor.anim_connect",
            json!({ "child": a, "parent": blend, "slot": "a" }),
        );
        (blend, a)
    }

    /// The graph's checks become rows: no output, an unconnected input (on its node), a failed
    /// validation and an unreachable node (a warning); a valid graph has none.
    #[test]
    fn rows_name_the_node_each_problem_is_on() {
        use super::super::model::{GraphModel, NodeKind};
        let clip = |name: &str| {
            NodeKind::Clip(regia_animation::graph::ClipNode {
                clip: name.into(),
                looping: true,
                speed: 1.0,
                sync_group: None,
            })
        };
        let mut m = GraphModel::default();
        let rows = graph_rows(&m, None);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].code, rows[0].node), ("compile_error", None));
        assert_eq!(rows[0].path, "(unsaved graph)");
        let blend = m
            .add_node(
                NodeKind::Blend {
                    alpha_param: "Alpha".into(),
                },
                Scope::Root,
                [0.0, 0.0],
            )
            .expect("blend");
        m.set_output(&Scope::Root, Some(blend)).expect("output");
        let a = m.add_node(clip("a"), Scope::Root, [0.0, 0.0]).expect("a");
        m.connect(a, blend, "a").expect("connect");
        let rows = graph_rows(&m, Some(Path::new("g.animgraph.ron")));
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!((rows[0].code, rows[0].node), ("compile_error", Some(blend)));
        assert!(rows[0].message.contains("input `b` is not connected"), "{rows:?}");
        assert_eq!(rows[0].severity, "error");
        let b = m.add_node(clip("b"), Scope::Root, [0.0, 0.0]).expect("b");
        m.connect(b, blend, "b").expect("connect");
        let stray = m.add_node(clip("stray"), Scope::Root, [0.0, 0.0]).expect("stray");
        // `Alpha` is not declared: validation fails; the stray clip is unreachable.
        let rows = graph_rows(&m, Some(Path::new("g.animgraph.ron")));
        let codes: Vec<_> = rows.iter().map(|r| (r.code, r.node, r.severity)).collect();
        assert_eq!(
            codes,
            vec![
                ("validation_error", None, "error"),
                ("unreachable_node", Some(stray), "warning"),
            ],
            "{rows:?}"
        );
        assert!(
            rows[1]
                .line()
                .starts_with("warning unreachable_node g.animgraph.ron node ")
        );
        // Save refuses exactly when there is an error row.
        assert!(m.compile_validated().is_err());
        m.remove_node(stray).expect("remove");
        m.set_param("Alpha", regia_animation::params::ParamValue::Float(0.0));
        assert_eq!(graph_rows(&m, None), Vec::new());
        assert!(m.compile_validated().is_ok());
    }

    /// The Problems panel lists the open animation graph's problems; Tab reaches the row, Enter
    /// shows the node's canvas, selects it and brings the Anim Graph panel forward. The rows are
    /// computed once per revision.
    #[test]
    fn the_problems_panel_opens_an_anim_graph_problem_from_the_keyboard() {
        let root = regia_test_utils::unique_temp_dir("anim-problems-keys");
        let mut d = Dispatch::new(&root);
        let (blend, _) = broken(&mut d);
        let world = d.app.world_mut();
        world.resource_mut::<AnimEditor>().ui.selected_node = None;
        let ctx = egui::Context::default();
        fn draw(world: &mut World) -> impl FnMut(&mut egui::Ui) + '_ {
            move |ui| crate::asset_panels::problems_panel(ui, world)
        }
        frame(&ctx, SIZE, vec![], draw(world));
        let computed = world.resource::<AnimProblemsCache>().computed;
        frame(&ctx, SIZE, vec![], draw(world));
        assert_eq!(
            world.resource::<AnimProblemsCache>().computed,
            computed,
            "a frame without an edit reuses the rows"
        );
        let name = format!(
            "error compile_error (unsaved graph) node {blend}: node {blend} (blend) input `b` is not connected"
        );
        tab_to(&ctx, SIZE, &name, false, 200, draw(world));
        frame(
            &ctx,
            SIZE,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            draw(world),
        );
        let editor = world.resource::<AnimEditor>();
        assert_eq!(editor.ui.selected_node, Some(blend as NodeId));
        assert_eq!(editor.ui.scope, Some(Scope::Root));
        let requests = world
            .get_resource::<crate::editor_layout::LayoutRequests>()
            .map(|r| r.pending.clone())
            .unwrap_or_default();
        assert!(requests.contains(&crate::editor_layout::LayoutRequest::Open(
            crate::shell::Panel::AnimGraph
        )));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `editor.problems_panel` answers `anim_graph` and follows `open_anim_problem` through the
    /// real dispatcher; a missing index is refused before anything changes.
    #[test]
    fn problems_panel_answers_and_opens_anim_graph_problems_over_the_agent() {
        let root = regia_test_utils::unique_temp_dir("anim-problems-agent");
        let mut d = Dispatch::new(&root);
        let listed = d.ok("editor.problems_panel", json!({}));
        assert_eq!(listed["anim_graph"], json!([]), "no graph open: {listed}");
        let (blend, a) = broken(&mut d);
        let listed = d.ok("editor.problems_panel", json!({}));
        let rows = listed["anim_graph"].as_array().expect("anim_graph");
        assert_eq!(rows.len(), 1, "{listed}");
        assert_eq!(rows[0]["code"], "compile_error");
        assert_eq!(rows[0]["node"], blend);
        assert_eq!(rows[0]["index"], 0);
        d.app.world_mut().resource_mut::<AnimEditor>().ui.selected_node = Some(a as NodeId);
        assert_eq!(
            d.code("editor.problems_panel", json!({ "open_anim_problem": 5 })),
            "anim_problem_missing"
        );
        assert_eq!(
            d.app.world().resource::<AnimEditor>().ui.selected_node,
            Some(a as NodeId),
            "a refused link changes nothing"
        );
        let opened = d.ok("editor.problems_panel", json!({ "open_anim_problem": 0 }));
        assert_eq!(opened["opened_anim_problem"]["node"], blend, "{opened}");
        assert_eq!(
            d.app.world().resource::<AnimEditor>().ui.selected_node,
            Some(blend as NodeId)
        );
        // Connecting `b` fixes the graph: the row goes (the next revision recomputes).
        let b = node_id(&d.ok(
            "editor.anim_add_node",
            json!({ "kind": "clip", "data": { "clip": "Run" } }),
        ));
        d.ok(
            "editor.anim_connect",
            json!({ "child": b, "parent": blend, "slot": "b" }),
        );
        let listed = d.ok("editor.problems_panel", json!({}));
        assert_eq!(listed["anim_graph"], json!([]), "{listed}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// KI-ED-072 (with ADR-10217 (6)'s rows): an open animation graph that does not compile is a
    /// Problems row (with its file and the message Save refuses with), in the panel and in
    /// `editor.problems_panel`'s `anim_graph`; a graph that is not open lists nothing.
    #[test]
    fn a_broken_animation_graph_is_a_problems_row() {
        let mut world = World::new();
        assert!(rows(&mut world).is_empty(), "no editor");
        world.insert_resource(AnimEditor::default());
        assert!(rows(&mut world).is_empty(), "no graph open");
        let path = std::path::PathBuf::from("assets/anim/walk.animgraph.ron");
        world.resource_mut::<AnimEditor>().new_graph(Some(path.clone()));
        let listed = rows(&mut world);
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].path, path.display().to_string());
        assert!(listed[0].message.contains("no output"), "{listed:?}");
        let answer = rows_json(&mut world);
        assert_eq!(answer[0]["severity"], "error", "{answer}");
        assert_eq!(answer[0]["path"], path.display().to_string(), "{answer}");
        // The check is cached by revision and follows an edit.
        assert_eq!(rows(&mut world), listed);
        // An edited graph that was never saved is open too (a new empty one is not listed).
        {
            let mut editor = world.resource_mut::<AnimEditor>();
            editor.graph_path = None;
            editor.docs.graph.next_id += 1;
            editor.revision += 1;
        }
        let unsaved = rows(&mut world);
        assert_eq!(unsaved.len(), 1, "{unsaved:?}");
        assert_eq!(unsaved[0].path, "(unsaved graph)");
    }
}
