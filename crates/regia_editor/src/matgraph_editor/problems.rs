// SPDX-License-Identifier: MPL-2.0
//! The material graph editor's compile errors as a Problems panel source (P-185, the
//! material part): every open document (the active tab, compiled live, and each parked tab, as it
//! was parked) lists its errors with the tab, the target (a node, a declaration, an output) and
//! the message; [`problems::open_problem`] activates the tab and selects the node, the link the Problems
//! panel and `editor.problems_panel { open_graph_error }` follow.
//!
//! A parked tab's diagnostics are cached by the document itself, so the per-frame cost is one
//! comparison per parked tab; the active tab reuses [`MatGraphEditor::diagnostics`].

use std::path::{Path, PathBuf};

use regia_matgraph::MaterialGraph;
use serde_json::{Value, json};

use super::model::{Diagnostics, MatGraphDoc, Target};
use super::{DocMode, MatGraphEditor};

/// One compile error of an open material graph document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphProblem {
    /// The document's tab index ([`MatGraphEditor::tabs`] order).
    pub tab: usize,
    /// The tab's label (file name, or `untitled graph`).
    pub label: String,
    /// The document's file, when saved.
    pub path: Option<PathBuf>,
    /// `graph`, `function` or `instance`.
    pub kind: &'static str,
    /// What the error is on: `graph`, `node:<name>`, `param:<name>`, `output:<slot>`, ….
    pub target: String,
    /// The node the link opens (`None`: the error is not on a node).
    pub node: Option<String>,
    /// What is wrong.
    pub message: String,
}

impl GraphProblem {
    /// The Problems panel line: `error <label> <target>: <message>`.
    #[must_use]
    pub fn line(&self) -> String {
        format!("error {} {}: {}", self.label, self.target, self.message)
    }

    /// As protocol JSON (`index` is its place in the list).
    #[must_use]
    pub fn to_json(&self, index: usize) -> Value {
        json!({
            "index": index,
            "tab": self.tab,
            "label": self.label,
            "path": self.path.as_ref().map(|p| p.display().to_string()),
            "kind": self.kind,
            "target": self.target,
            "node": self.node,
            "message": self.message,
        })
    }
}

/// The parked tabs' diagnostics, each with the document it was computed for.
#[derive(Default)]
pub struct ProblemsCache {
    /// Per parked tab: the document, its folder, its calling graph's open tab as checked
    /// (function tabs, KI-ED-072) and the diagnostics.
    parked: Vec<(MatGraphDoc, Option<PathBuf>, Option<MaterialGraph>, Diagnostics)>,
}

fn tab_dir(path: Option<&Path>, parent: Option<&Path>, doc: &MatGraphDoc) -> Option<PathBuf> {
    let own = path.and_then(Path::parent).map(Path::to_path_buf);
    match doc.mode {
        DocMode::Instance(_) => parent.and_then(Path::parent).map(Path::to_path_buf).or(own),
        _ => own,
    }
}

fn rows_of(
    out: &mut Vec<GraphProblem>,
    tab: usize,
    label: &str,
    path: Option<&Path>,
    doc: &MatGraphDoc,
    diagnostics: &Diagnostics,
) {
    for error in &diagnostics.errors {
        let node = match &error.target {
            Target::Node(name) => Some(name.clone()),
            _ => None,
        };
        out.push(GraphProblem {
            tab,
            label: label.to_string(),
            path: path.map(Path::to_path_buf),
            kind: super::doc_kind(doc),
            target: error.target.label(),
            node,
            message: error.message.clone(),
        });
    }
}

impl MatGraphEditor {
    /// The open tab (the active document or a parked one) of a function tab's calling graph,
    /// matched by the context's path, with that graph's folder. `None` when the calling graph
    /// is not open or was never saved.
    fn open_caller(&self, context: &super::FunctionContext) -> Option<(&MaterialGraph, Option<PathBuf>)> {
        let path = context.path.as_ref()?;
        if matches!(self.doc.mode, DocMode::Graph) && self.path.as_ref() == Some(path) {
            return Some((&self.doc.graph, self.graph_dir()));
        }
        self.parked
            .iter()
            .find(|t| matches!(t.doc.mode, DocMode::Graph) && t.path.as_ref() == Some(path))
            .map(|t| {
                (
                    &t.doc.graph,
                    t.path.as_deref().and_then(Path::parent).map(Path::to_path_buf),
                )
            })
    }
}

impl MatGraphEditor {
    /// The compile errors of every open document, in tab order (compiler order inside a tab).
    pub fn problems(&mut self) -> Vec<GraphProblem> {
        let _span = tracing::info_span!(target: "regia_editor", "matgraph_problems").entered();
        let root = self.root.clone();
        // Parked tabs: recomputed only when the parked document is not the one cached.
        let mut cache = std::mem::take(&mut self.problems_cache.parked);
        cache.truncate(self.parked.len());
        let mut live = None;
        for (i, tab) in self.parked.iter().enumerate() {
            let dir = tab_dir(tab.path.as_deref(), tab.parent_path.as_deref(), &tab.doc);
            // A parked function tab is checked against its calling graph as that graph is now
            // (its open tab), not as it was when the function opened (KI-ED-072).
            let caller = tab.context.as_ref().and_then(|c| self.open_caller(c));
            let caller_graph = caller.as_ref().map(|(g, _)| MaterialGraph::clone(g));
            let fresh = cache
                .get(i)
                .is_some_and(|(doc, d, c, _)| *doc == tab.doc && *d == dir && *c == caller_graph);
            if fresh {
                continue;
            }
            let resolved = caller.and_then(|(graph, caller_dir)| {
                let live = live.get_or_insert_with(|| self.live_functions());
                super::model::resolved_live(graph, caller_dir.as_deref(), root.as_deref(), live).ok()
            });
            let context = resolved
                .as_ref()
                .or_else(|| tab.context.as_ref().map(|c| &c.graph));
            let diagnostics = super::model::diagnose_doc(&tab.doc, dir.as_deref(), root.as_deref(), context);
            let entry = (tab.doc.clone(), dir, caller_graph, diagnostics);
            if i < cache.len() {
                cache[i] = entry;
            } else {
                cache.push(entry);
            }
        }
        let tabs = self.tabs();
        let mut out = Vec::new();
        let active = self.is_open().then(|| self.active_tab.min(self.parked.len()));
        let mut parked = cache.iter().zip(&self.parked);
        for (index, info) in tabs.iter().enumerate() {
            if Some(index) == active {
                continue;
            }
            if let Some(((_, _, _, diagnostics), tab)) = parked.next() {
                rows_of(
                    &mut out,
                    index,
                    &info.label,
                    tab.path.as_deref(),
                    &tab.doc,
                    diagnostics,
                );
            }
        }
        if let Some(index) = active {
            let label = tabs.get(index).map(|t| t.label.clone()).unwrap_or_default();
            let path = self.path.clone();
            let diagnostics = self.diagnostics().clone();
            let mut rows = Vec::new();
            rows_of(&mut rows, index, &label, path.as_deref(), &self.doc, &diagnostics);
            let at = out.iter().position(|p| p.tab > index).unwrap_or(out.len());
            let tail = out.split_off(at);
            out.extend(rows);
            out.extend(tail);
        }
        self.problems_cache.parked = cache;
        out
    }
}

/// Follows a problem's link: activates its tab, selects its node (the inspector shows it) and
/// pans the canvas to it.
/// Returns the selected node.
///
/// # Errors
///
/// The tab is gone, or the node no longer exists.
pub fn open_problem(editor: &mut MatGraphEditor, problem: &GraphProblem) -> Result<Option<String>, String> {
    editor.select_tab(problem.tab)?;
    if let Some(node) = &problem.node {
        if !editor.doc.graph.nodes.contains_key(node) && !matches!(editor.doc.mode, DocMode::Function(_)) {
            return Err(format!("node `{node}` is no longer in {}", problem.label));
        }
        // Selected, and the canvas pans to it on its next draw (KI-ED-072).
        editor.select_and_frame(node);
    }
    Ok(problem.node.clone())
}

/// The world-level problems: the open editor's compile errors, or none without an editor.
pub fn world_problems(world: &mut regia_ecs::prelude::World) -> Vec<GraphProblem> {
    world
        .get_resource_mut::<MatGraphEditor>()
        .map(|mut editor| editor.problems())
        .unwrap_or_default()
}

/// Opens problem `index` of [`world_problems`]: its tab, its node, and the Material Graph panel.
///
/// # Errors
///
/// No such problem, or [`open_problem`] refused.
pub fn open_world_problem(
    world: &mut regia_ecs::prelude::World,
    index: usize,
) -> Result<GraphProblem, String> {
    let problems = world_problems(world);
    let problem = problems.get(index).cloned().ok_or_else(|| {
        format!(
            "there is no material graph error {index} ({} listed)",
            problems.len()
        )
    })?;
    let mut editor = world
        .get_resource_mut::<MatGraphEditor>()
        .ok_or_else(|| "the material graph editor is not open".to_string())?;
    open_problem(&mut editor, &problem)?;
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::MaterialGraph),
    );
    Ok(problem)
}
