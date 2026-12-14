// SPDX-License-Identifier: MPL-2.0
//! The logic graphs' issues in the editor-wide Problems panel (ADR-8021, ADR-10208): one row per
//! issue with the graph file, the node and the code, whose link opens the Logic Graph panel at the
//! node (selected and framed on the canvas). The open graph's rows are live (they follow its
//! unsaved edits); every other `.logic.ron` under the project is validated from disk by a scan
//! that runs on demand, never per frame: when the Problems panel first draws, on its Rerun
//! button and on every `editor.problems_panel` call, and keeps what an unchanged file answered
//! (content hash). `editor.problems_panel` answers the open graph's rows as `logic_graph` and the
//! others as `logic_project`; `editor.logic_goto_node` follows a link (`path` names another file).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use regia_ai::logic_edit::{LogicGraphDoc, LogicIssue, LogicSeverity, NodeId};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::LogicEditor;

/// One logic graph row of the Problems panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicProblemRow {
    /// The graph file (`(unsaved graph)` before its first save).
    pub path: String,
    /// The node the issue is about.
    pub node: Option<NodeId>,
    /// `error` or `warning`.
    pub severity: &'static str,
    /// The issue code (spec 102 § 6).
    pub code: &'static str,
    /// The text.
    pub message: String,
}

impl LogicProblemRow {
    /// The row as the Problems panel shows it.
    #[must_use]
    pub fn line(&self) -> String {
        match self.node {
            Some(n) => format!(
                "{} {} {} node #{n}: {}",
                self.severity, self.code, self.path, self.message
            ),
            None => format!("{} {} {}: {}", self.severity, self.code, self.path, self.message),
        }
    }
}

/// What a file was validated under: the task registry's task count and the binding catalog's
/// revision.
type ScanKey = (usize, u64);

/// The scan state of the project's other logic graphs (the Problems panel's second logic section).
#[derive(Resource, Default)]
pub struct ProjectLogicProblems {
    /// Per file: the content hash, the task count and binding-catalog revision it was validated
    /// under, and its rows.
    files: BTreeMap<PathBuf, (u64, ScanKey, Arc<Vec<LogicProblemRow>>)>,
    /// The rows of the last scan, sorted by file then node.
    pub rows: Vec<LogicProblemRow>,
    /// Whether a scan has run.
    pub scanned: bool,
    /// Graphs the last scan looked at (the open graph is not one of them).
    pub graphs: usize,
    /// Files parsed and validated since the resource was created (an unchanged file is not
    /// counted again).
    pub validations: u64,
}

fn row_of(path: &str, issue: &LogicIssue) -> LogicProblemRow {
    LogicProblemRow {
        path: path.to_string(),
        node: issue.node,
        severity: if issue.severity == LogicSeverity::Error {
            "error"
        } else {
            "warning"
        },
        code: issue.code,
        message: issue.message.clone(),
    }
}

/// Validates every `.logic.ron` under the project except the open graph's file, from disk, and
/// keeps the rows ([`ProjectLogicProblems::rows`]). A file that does not read or parse is one
/// `unreadable_graph` row. Tasks are checked as [`super::validate_doc`] does. Files whose bytes,
/// task registry and binding catalog are unchanged since the last scan are not parsed again.
/// Returns the number of graphs looked at.
pub fn scan_project(world: &mut World) -> usize {
    let _span = tracing::info_span!(target: "regia_editor", "logic_problems_scan").entered();
    let root = crate::agent_ext::agent_root(world);
    let open = world
        .get_resource::<LogicEditor>()
        .filter(|e| e.is_open())
        .and_then(|e| e.path.clone());
    let tasks = world
        .get_resource::<regia_ai::BtTaskRegistry>()
        .map_or(0, |r| r.task_paths().count());
    let tasks = (tasks, super::catalog_revision(world));
    let mut state = world
        .remove_resource::<ProjectLogicProblems>()
        .unwrap_or_default();
    let mut fresh = BTreeMap::new();
    let mut graphs = 0;
    for path in crate::matgraph_editor::usages::project_files(&root, &[".logic.ron"]) {
        if open
            .as_deref()
            .is_some_and(|o| super::usages::same_file(o, &path))
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        graphs += 1;
        let hash = super::usages::content_hash(&bytes);
        let rows = match state.files.get(&path) {
            Some((h, t, rows)) if *h == hash && *t == tasks => rows.clone(),
            _ => {
                state.validations += 1;
                let shown = path.display().to_string();
                let text = String::from_utf8_lossy(&bytes);
                Arc::new(match LogicGraphDoc::from_ron(&text, &BTreeMap::new()) {
                    Ok(doc) => super::validate_doc(world, &doc)
                        .iter()
                        .map(|i| row_of(&shown, i))
                        .collect(),
                    Err(e) => vec![LogicProblemRow {
                        path: shown,
                        node: None,
                        severity: "error",
                        code: "unreadable_graph",
                        message: e.to_string(),
                    }],
                })
            }
        };
        fresh.insert(path, (hash, tasks, rows));
    }
    state.files = fresh;
    state.rows = state
        .files
        .values()
        .flat_map(|(_, _, rows)| rows.iter().cloned())
        .collect();
    state.scanned = true;
    state.graphs = graphs;
    world.insert_resource(state);
    graphs
}

/// The rows of the project's other logic graphs (the last scan; the first call scans).
pub fn project_rows(world: &mut World) -> Vec<LogicProblemRow> {
    if !world
        .get_resource::<ProjectLogicProblems>()
        .is_some_and(|s| s.scanned)
    {
        scan_project(world);
    }
    world
        .get_resource::<ProjectLogicProblems>()
        .map(|s| s.rows.clone())
        .unwrap_or_default()
}

/// The open graph's issues as Problems rows (empty with no graph open). Validation runs once per
/// document revision, shared by every frame that asks.
pub fn rows(world: &mut World) -> Vec<LogicProblemRow> {
    let Some((path, issues)) = super::cached_issues(world) else {
        return Vec::new();
    };
    let path = path.map_or_else(|| "(unsaved graph)".to_string(), |p| p.display().to_string());
    issues
        .iter()
        .map(|i| LogicProblemRow {
            path: path.clone(),
            node: i.node,
            severity: if i.severity == LogicSeverity::Error {
                "error"
            } else {
                "warning"
            },
            code: i.code,
            message: i.message.clone(),
        })
        .collect()
}

/// The rows as `editor.problems_panel` answers them (`logic_graph`).
pub fn rows_json(world: &mut World) -> Value {
    json_of(&rows(world))
}

/// The project's other graphs' rows as `editor.problems_panel` answers them (`logic_project`): the
/// scan runs again first (an unchanged file is not parsed again).
pub fn project_rows_json(world: &mut World) -> Value {
    scan_project(world);
    json_of(&project_rows(world))
}

fn json_of(rows: &[LogicProblemRow]) -> Value {
    json!(
        rows.iter()
            .map(|r| json!({
                "path": r.path,
                "node": r.node,
                "severity": r.severity,
                "code": r.code,
                "message": r.message,
            }))
            .collect::<Vec<_>>()
    )
}

/// Follows a Problems link: brings the Logic Graph panel forward, selects `node` and frames it on
/// the canvas.
///
/// # Errors
///
/// `no_graph_open`, `unknown_node`.
pub fn go_to_node(world: &mut World, node: NodeId) -> Result<(), (&'static str, String)> {
    {
        let mut editor = world
            .get_resource_mut::<LogicEditor>()
            .filter(|e| e.is_open())
            .ok_or(("no_graph_open", "no logic graph is open".to_string()))?;
        if !editor.doc.nodes.contains_key(&node) {
            return Err(("unknown_node", format!("no node {node}")));
        }
        editor.ui.clipboard_selection.clear();
        editor.selected = Some(node);
        editor.ui.frame_node(node);
        editor.toast = format!("node #{node}");
    }
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::LogicGraph),
    );
    Ok(())
}

/// The logic graph sections of the Problems panel (drawn under the asset findings): the open
/// graph's issues, then the project's other graphs' (scanned on the first draw and on Rerun).
/// A row is a focusable button: Enter or a click opens the graph at the node.
pub fn problems_section(ui: &mut egui::Ui, world: &mut World) {
    let tokens = crate::theme::tokens(world).clone();
    let open_rows = rows(world);
    let project = project_rows(world);
    let mut picked: Option<(Option<PathBuf>, Option<NodeId>)> = None;
    for (title, list, other) in [
        ("Logic graph", open_rows, false),
        ("Other logic graphs", project, true),
    ] {
        if list.is_empty() {
            continue;
        }
        ui.separator();
        ui.strong(format!("{title} ({})", list.len()));
        for row in &list {
            let color = if row.severity == "error" {
                tokens.error
            } else {
                tokens.warn
            };
            let response =
                ui.add(egui::Button::new(egui::RichText::new(row.line()).color(color)).frame(false));
            let response = response.on_hover_text(if other {
                "Open this graph"
            } else {
                "Open the graph at this node"
            });
            if response.clicked() && (row.node.is_some() || other) {
                picked = Some((other.then(|| PathBuf::from(&row.path)), row.node));
            }
        }
    }
    if let Some((path, node)) = picked {
        let result = match (path, node) {
            (Some(path), node) => super::usages::open_graph_at(world, &path, node),
            (None, Some(node)) => go_to_node(world, node),
            (None, None) => Ok(()),
        };
        if let Err((code, message)) = result {
            world.get_resource_or_insert_with(LogicEditor::default).toast = format!("{message} ({code})");
        }
    }
}
