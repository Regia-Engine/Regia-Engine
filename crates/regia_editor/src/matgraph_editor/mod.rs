// SPDX-License-Identifier: MPL-2.0
//! The material graph editor (`docs/specs/80-matgraph-remainder.md`, `specs/22` T2.4): a node
//! canvas over `.matgraph.ron` with compile errors on the nodes they belong to and a live
//! preview sphere.
//!
//! State lives in the [`MatGraphEditor`] world resource so the panel and the agent protocol
//! (`editor.matgraph_*`, [`agent`]) edit the same document. Every document edit is a
//! [`MatGraphEdit`] snapshot command on the editor's shared [`UndoStack`], so `editor.undo` and
//! Ctrl+Z revert graph edits in order with level edits. Canvas positions are saved to an
//! editor-only `<graph>.matgraph.layout.ron` sidecar ([`GraphLayoutFile`]).

pub mod agent;
pub mod agent_s2;
/// The agent methods of [`tidy`].
pub mod agent_tidy;
pub(crate) mod autosave;
pub mod canvas;
pub mod clipboard;
pub mod code_editor;
pub mod function;
pub mod inspector;
pub mod model;
pub mod node_preview;
pub mod panel;
pub mod preview;
pub mod search;
pub mod wire_hit;
// Parity (ADR-7851): parameters panel, reparent and hierarchy, per-profile stats, usages.
/// Material layer stack agent methods (MAT-10, ADR-14904).
pub mod agent_layers;
/// The agent methods of [`named_reroutes`] and [`function_library`] (ADR-14967).
pub mod agent_library;
/// Agent methods for [`shared_values`] (MAT-07, ADR-14897).
pub mod agent_shared_values;
pub mod agent_w12;
pub mod cost;
/// The material function library and function metadata (MAT-14, ADR-14967).
pub mod function_library;
pub mod hierarchy;
pub mod instance_chain;
/// The layer stack section of the details column (MAT-10, ADR-15152).
pub mod layer_panel;
/// Material layer stack editing, resolution, and undo helpers (MAT-10, ADR-14904).
pub mod layer_stack;
/// The panel side of named reroutes and the function library (ADR-14967).
mod library_ui;
/// Named reroutes: declarations, usages, rename and convert to wires (MAT-11, ADR-14967).
pub mod named_reroutes;
pub mod params_panel;
/// Compile errors of the open documents as a Problems panel source (P-185).
pub mod problems;
/// Project-wide shared material values model, undo commands and reference finder (MAT-07, ADR-14897).
pub mod shared_values;
/// Shared material values panel and the shared-value node body on the material graph canvas.
pub mod shared_values_panel;
/// Graph cleanup, ignored surface outputs and texture-slot defaults (ADR-13418).
pub mod tidy;
pub mod usages;

#[cfg(test)]
mod layer_panel_tests;
#[cfg(test)]
mod library_tests;
#[cfg(test)]
mod s2_tests;
#[cfg(test)]
mod tidy_tests;
#[cfg(test)]
mod w11_tests;
#[cfg(test)]
mod w12_tests;
#[cfg(test)]
mod w13_tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use regia_ecs::prelude::*;
use regia_matgraph::{FunctionSource, MaterialFunction, MaterialGraph, MaterialInstance};

use crate::atomic_write::{CheckedSaveError, DiskBase, save_checked};
use crate::command::{EditorCommand, UndoStack};

pub use model::{
    CommentFrame, Diagnostic, Diagnostics, DocMode, FunctionMeta, LayoutNotes, MatGraphDoc, Reroute, Target,
};

/// Current layout sidecar version: 2 adds comment frames and edge reroute points (ADR-9700).
/// Version 1 files load (both lists empty); the sidecar is editor-only and not a frozen format
/// (spec 80 § 2.8).
pub const LAYOUT_FORMAT_VERSION: u32 = 2;

/// The editor-only layout sidecar: canvas positions by node name, comment frames and edge
/// reroute points. Not cooked; safe to delete.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct GraphLayoutFile {
    /// Format version ([`LAYOUT_FORMAT_VERSION`]).
    pub format_version: u32,
    /// Node positions.
    pub positions: BTreeMap<String, [f32; 2]>,
    /// Comment frames (v2; absent in v1).
    #[serde(default)]
    pub comments: Vec<model::CommentFrame>,
    /// Edge reroute points (v2; absent in v1).
    #[serde(default)]
    pub reroutes: Vec<model::Reroute>,
}

/// The layout sidecar path of a graph file: `x.matgraph.ron` → `x.matgraph.layout.ron`.
#[must_use]
pub fn layout_path(graph: &Path) -> PathBuf {
    let name = graph
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = name.strip_suffix(".ron").unwrap_or(&name);
    graph.with_file_name(format!("{stem}.layout.ron"))
}

/// Reads a layout sidecar's positions (see [`read_layout_file`]).
#[must_use]
pub fn read_layout(graph: &Path) -> BTreeMap<String, [f32; 2]> {
    read_layout_file(graph).positions
}

/// Reads a layout sidecar (v1 or v2); a missing, unreadable or newer file gives an empty
/// layout (the canvas lays the nodes out by depth). Non-finite positions, comments and reroute
/// points are dropped.
#[must_use]
pub fn read_layout_file(graph: &Path) -> GraphLayoutFile {
    let finite = |p: &[f32; 2]| p.iter().all(|v| v.is_finite());
    regia_agent::confined_fs::read_to_string(layout_path(graph))
        .ok()
        .and_then(|t| ron::from_str::<GraphLayoutFile>(&t).ok())
        .filter(|l| l.format_version <= LAYOUT_FORMAT_VERSION)
        .map(|mut l| {
            l.positions.retain(|_, p| finite(p));
            l.comments.retain(|c| finite(&c.min) && finite(&c.max));
            l.reroutes.retain(|r| r.points.iter().all(finite));
            l
        })
        .unwrap_or_default()
}

/// A document opened with its sidecar's positions and notes.
fn with_layout(mut doc: MatGraphDoc, layout: GraphLayoutFile) -> MatGraphDoc {
    doc.layout = layout.positions;
    doc.notes = model::LayoutNotes {
        comments: layout.comments,
        reroutes: layout.reroutes,
    };
    doc
}

/// The layout sidecar a save writes for `doc`: every node's position (auto-laid ones too),
/// its comments and reroutes, at [`LAYOUT_FORMAT_VERSION`].
#[must_use]
pub fn layout_file_of(doc: &MatGraphDoc) -> GraphLayoutFile {
    GraphLayoutFile {
        format_version: LAYOUT_FORMAT_VERSION,
        positions: doc.positions(),
        comments: doc.notes.comments.clone(),
        reroutes: doc.notes.reroutes.clone(),
    }
}

/// The files a document was read from or last written to, with their bytes then: a save over
/// one that holds other bytes now is refused (the conflict check of [`crate::atomic_write`],
/// ADR-8691).
#[derive(Clone, Debug)]
struct DocDisk {
    main: DiskBase,
    /// The layout sidecar (`None`: it could not be read, or the document has none).
    layout: Option<DiskBase>,
}

impl DocDisk {
    /// The files at `path` as they are now (`None` when the main file cannot be read).
    fn read(path: &Path) -> Option<Self> {
        Some(Self {
            main: DiskBase::read(path).ok()?,
            layout: DiskBase::read(&layout_path(path)).ok(),
        })
    }
}

/// Why a checked save did not write, for the toast and the agent's error.
fn save_refusal(error: CheckedSaveError) -> String {
    match error {
        CheckedSaveError::Conflict { path } => format!(
            "{} changed on disk since it was opened or saved; nothing was written (save as another path \
             to keep your edits, or open the file again to drop them)",
            path.display()
        ),
        other => other.to_string(),
    }
}

/// Saves go through the shared [`crate::atomic_write`] helper: a process-unique temp file
/// (`x.matgraph.ron.<pid>.<serial>.tmp`) next to the target, then a rename, with the temp
/// removed on every failure path and a held/read-only destination retried on Windows
/// (a fixed temp name would be shared by every writer process, and a failed write must not
/// leave the temp behind).
fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    crate::atomic_write::write_atomic(path, text.as_bytes())
}

/// A function tab's calling graph: the graph whose declarations the function is checked against.
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionContext {
    /// The calling `.matgraph.ron` (`None`: the unsaved graph it was opened from).
    pub path: Option<PathBuf>,
    /// The calling graph, its function files read.
    pub graph: MaterialGraph,
}

/// One open document that is not the active one (see [`MatGraphEditor::tabs`]).
#[derive(Default)]
struct Tab {
    path: Option<PathBuf>,
    doc: MatGraphDoc,
    saved: Option<MatGraphDoc>,
    disk: Option<DocDisk>,
    session: u64,
    context: Option<FunctionContext>,
    parent_path: Option<PathBuf>,
    toast: String,
    ui: panel::PanelState,
}

/// What a tab holds, for the tab bar and `editor.matgraph_tabs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabInfo {
    /// `graph`, `function` or `instance`.
    pub kind: &'static str,
    /// The file (`None`: not saved yet).
    pub path: Option<PathBuf>,
    /// Short label (file name, or `untitled`).
    pub label: String,
    /// Unsaved edits.
    pub dirty: bool,
    /// The active tab.
    pub active: bool,
}

/// Whether `doc` is a graph with nothing in it but its name: no nodes, layers, declarations,
/// outputs, changed shading, comments or reroutes.
fn is_blank_graph(doc: &MatGraphDoc) -> bool {
    matches!(doc.mode, DocMode::Graph)
        && doc.graph == MaterialGraph::new(doc.graph.name.clone())
        && doc.notes == model::LayoutNotes::default()
}

/// What kind of document `doc` is, as the tabs and the agent name it.
#[must_use]
pub fn doc_kind(doc: &MatGraphDoc) -> &'static str {
    match doc.mode {
        DocMode::Graph => "graph",
        DocMode::Function(_) => "function",
        DocMode::Instance(_) => "instance",
    }
}

/// The material graph editor's world resource.
#[derive(Resource, Default)]
pub struct MatGraphEditor {
    /// The file the active document saves to (`None` for a new one not saved yet).
    pub path: Option<PathBuf>,
    /// The project root (contains `assets/`), for textures and function files.
    pub root: Option<PathBuf>,
    /// The active document.
    pub doc: MatGraphDoc,
    /// The document as last opened or saved (`None`: never saved).
    saved: Option<MatGraphDoc>,
    /// The files behind `path` as last read or written.
    disk: Option<DocDisk>,
    /// Bumped by every document change (the canvas and the diagnostics key on it).
    pub revision: u64,
    /// Which document is open: a fresh number for every document opened or started. Undo
    /// entries of a document that is closed stay on the shared stack but do nothing.
    session: u64,
    /// The last session number handed out.
    sessions: u64,
    /// Last action's status line.
    pub toast: String,
    /// Bumped when the graph itself changes (not a canvas move): see [`Self::graph_revision`].
    graph_revision: u64,
    /// The graph, mode and live inputs (other tabs it compiles against) `graph_revision` was
    /// last taken for.
    graph_seen: Option<(MaterialGraph, DocMode, LiveInputs)>,
    /// Bumped when the editor writes a function file (callers' signatures may have moved).
    files_epoch: u64,
    /// Diagnostics of (`graph_revision`, the graph's folder, session, files epoch).
    diagnostics: Option<(DiagKey, Diagnostics)>,
    /// A function tab's calling graph.
    pub context: Option<FunctionContext>,
    /// An instance tab's parent graph file.
    pub parent_path: Option<PathBuf>,
    /// The other open documents, in tab order without the active one.
    parked: Vec<Tab>,
    /// The active tab's index among all tabs.
    active_tab: usize,
    /// Autosave labels of untitled documents restored from a crash, by session (the restored
    /// tab keeps its autosave's id; `autosave` module, ADR-9770).
    autosave_labels: BTreeMap<u64, String>,
    /// Panel state (selection, canvas, text buffers, preview image).
    pub ui: panel::PanelState,
    /// The node clipboard (RON, [`clipboard::MatGraphClip`]), shared by every tab (ADR-9700).
    pub clipboard: Option<String>,
    /// The preview scene (lighting preset, environment intensity, floor, turntable) shared by
    /// every tab, as the other asset viewers have it (P-083, ADR-7771).
    pub preview_scene: crate::preview_scene::PreviewContext,
    /// The parked tabs' diagnostics for the Problems panel ([`problems`]).
    problems_cache: problems::ProblemsCache,
    /// The function library scan: (files epoch, project root, entries), rescanned when either
    /// changes ([`MatGraphEditor::library`]).
    library: Option<(u64, Option<PathBuf>, Vec<function_library::LibraryEntry>)>,
}

type DiagKey = (u64, Option<PathBuf>, u64, u64);

/// What a document compiles against besides itself, from the other open tabs (
/// ADR-7730): the function tabs' definitions (a graph calling one of those files reads the
/// tab) and, for a function tab, its calling graph's tab as it is now.
#[derive(Clone, Debug, Default, PartialEq)]
struct LiveInputs {
    functions: model::LiveFunctions,
    caller: Option<MaterialGraph>,
}

/// The graph a preview draws (function files read, the function tabs' definitions first) and
/// the folder its textures resolve against (ADR-7730).
#[derive(Clone, Debug, PartialEq)]
pub struct PreviewSource {
    /// The resolved graph.
    pub graph: MaterialGraph,
    /// The folder its texture paths resolve against.
    pub dir: Option<PathBuf>,
}

impl MatGraphEditor {
    /// The open document's identity in the undo history ([`crate::command::HistoryScope`]).
    pub(crate) fn history_session(&self) -> u64 {
        self.session
    }

    /// Whether the document differs from the file.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.saved.as_ref() != Some(&self.doc)
    }

    /// Whether this document should be listed and written on Save and exit.
    ///
    /// A new graph nobody has edited (never saved, no content) is not work yet: opening the
    /// panel and closing the editor must not prompt for it.
    fn needs_save(session: u64, doc: &MatGraphDoc, saved: &Option<MatGraphDoc>) -> bool {
        session > 0 && saved.as_ref() != Some(doc) && !(saved.is_none() && is_blank_graph(doc))
    }

    /// Close-prompt labels for every open graph, function or instance that is not on disk.
    #[must_use]
    pub fn unsaved_labels(&self) -> Vec<String> {
        let mut labels = Vec::new();
        let mut push =
            |path: &Option<PathBuf>, doc: &MatGraphDoc, saved: &Option<MatGraphDoc>, session: u64| {
                if !Self::needs_save(session, doc, saved) {
                    return;
                }
                let kind = match doc.mode {
                    DocMode::Graph => "material graph",
                    DocMode::Function(_) => "material function",
                    DocMode::Instance(_) => "material instance",
                };
                labels.push(match path {
                    Some(path) => format!("{kind} {}", path.display()),
                    None => format!("an untitled {kind}"),
                });
            };
        for tab in &self.parked {
            push(&tab.path, &tab.doc, &tab.saved, tab.session);
        }
        if self.session > 0 {
            push(&self.path, &self.doc, &self.saved, self.session);
        }
        labels
    }

    /// Writes every open document that [`Self::unsaved_labels`] names. The active tab is
    /// restored. An untitled document with real edits is an error: Save and exit must not
    /// drop it.
    ///
    /// # Errors
    ///
    /// A document has edits and no path, or a write failed.
    pub fn save_dirty_documents(&mut self) -> Result<(), String> {
        let restore = self.active_tab;
        let count = self.tabs().len();
        let saved = self.save_each_dirty_tab(count);
        if count > 0 && restore < count && self.active_tab != restore {
            // A failed tab must not leave a different document in front of the user: the tab
            // that was active before the save is active again whatever the outcome.
            let restored = self.select_tab(restore);
            return saved.and(restored);
        }
        saved
    }

    /// Saves every dirty tab in order, select failures and write failures included.
    fn save_each_dirty_tab(&mut self, count: usize) -> Result<(), String> {
        for index in 0..count {
            self.select_tab(index)?;
            if !Self::needs_save(self.session, &self.doc, &self.saved) {
                continue;
            }
            if self.path.is_none() {
                let kind = doc_kind(&self.doc);
                return Err(format!("material {kind} has unsaved edits and no path"));
            }
            self.save(None)?;
        }
        Ok(())
    }

    /// Whether opening or starting another graph would lose work: the document differs from
    /// the file, and it is not a new graph that is still empty.
    #[must_use]
    pub fn has_unsaved_work(&self) -> bool {
        self.is_open() && Self::needs_save(self.session, &self.doc, &self.saved)
    }

    /// Whether a document is open (opened, or started with [`Self::new_graph`]).
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.session > 0 && (self.path.is_some() || self.saved.is_some() || self.revision > 0)
    }

    /// The directory the document lives in.
    #[must_use]
    pub fn dir(&self) -> Option<PathBuf> {
        self.path.as_deref().and_then(Path::parent).map(Path::to_path_buf)
    }

    /// The function library under the project `root` (or, without a project, the graph's
    /// folder), scanned again when files were written since, the root changed, or `refresh`.
    pub fn library(&mut self, root: Option<PathBuf>, refresh: bool) -> &[function_library::LibraryEntry] {
        let root = root.or_else(|| self.graph_dir());
        let stale = refresh
            || !matches!(&self.library, Some((epoch, at, _)) if *epoch == self.files_epoch && *at == root);
        if stale {
            let entries = root.as_deref().map(function_library::scan).unwrap_or_default();
            self.library = Some((self.files_epoch, root, entries));
        }
        self.library
            .as_ref()
            .map_or(&[], |(_, _, entries)| entries.as_slice())
    }

    /// The directory the graph's own files (textures, function files) resolve against: the
    /// parent graph's folder for an instance, the document's folder otherwise.
    #[must_use]
    pub fn graph_dir(&self) -> Option<PathBuf> {
        match self.doc.mode {
            // The instance's own `parent` first, so an undone reparent reads its old parent's
            // folder again.
            DocMode::Instance(ref instance) => {
                let parent =
                    instance_parent_path(self.path.as_deref(), self.root.as_deref(), &instance.parent)
                        .ok()
                        .filter(|p| p.is_file())
                        .or_else(|| self.parent_path.clone());
                parent
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                    .or_else(|| self.dir())
            }
            _ => self.dir(),
        }
    }

    /// A counter that moves only when the graph (or a function's signature, or an instance's
    /// overrides) changes, not when a node is moved on the canvas: compile diagnostics, the
    /// preview and the inspector's text buffers key on it, so dragging a node does not
    /// recompile every frame.
    ///
    /// It also moves when a function tab this document calls is edited, or (for a function
    /// tab) when its calling graph's tab is: the graph then compiles another definition.
    pub fn graph_revision(&mut self) -> u64 {
        let live = self.live_inputs();
        let fresh = self
            .graph_seen
            .as_ref()
            .is_some_and(|(g, m, l)| *g == self.doc.graph && *m == self.doc.mode && *l == live);
        if !fresh {
            self.graph_revision += 1;
            self.graph_seen = Some((self.doc.graph.clone(), self.doc.mode.clone(), live));
        }
        self.graph_revision
    }

    /// The other tabs this document compiles against (see [`LiveInputs`]).
    fn live_inputs(&self) -> LiveInputs {
        let functions = self
            .parked
            .iter()
            .filter_map(|t| Some((t.path.clone()?, t.doc.to_function()?)))
            .collect();
        LiveInputs {
            functions,
            caller: self.live_caller().map(|(g, _)| g.clone()),
        }
    }

    /// Every function tab's definition by the file it saves to (the active tab's too): what a
    /// graph that calls one of those files compiles (ADR-7730). Unsaved function tabs
    /// without a path are not callable by file and are left out.
    #[must_use]
    pub fn live_functions(&self) -> model::LiveFunctions {
        let mut live: model::LiveFunctions = self
            .parked
            .iter()
            .filter_map(|t| Some((t.path.clone()?, t.doc.to_function()?)))
            .collect();
        if let (Some(path), Some(f)) = (&self.path, self.doc.to_function()) {
            live.insert(path.clone(), f);
        }
        live
    }

    /// For a function tab: its calling graph's open tab (matched by the context's path) and that
    /// graph's folder.
    fn live_caller(&self) -> Option<(&MaterialGraph, Option<PathBuf>)> {
        if !matches!(self.doc.mode, DocMode::Function(_)) {
            return None;
        }
        let path = self.context.as_ref()?.path.as_ref()?;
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

    /// A function tab's calling graph as it is now, function files read: its open tab when
    /// there is one (with the function tabs' definitions), else the graph read when the tab
    /// opened. `None` without a calling graph.
    #[must_use]
    pub fn function_context_graph(&self) -> Option<MaterialGraph> {
        if let Some((graph, dir)) = self.live_caller()
            && let Ok(resolved) = model::resolved_live(
                graph,
                dir.as_deref(),
                self.root.as_deref(),
                &self.live_functions(),
            )
        {
            return Some(resolved);
        }
        self.context.as_ref().map(|c| c.graph.clone())
    }

    /// The graph the open document compiles to for `editor.matgraph_compile` and the WGSL view:
    /// a graph or instance with its function files read (function tabs first), a function in its
    /// harness against its calling graph (`function::harness`).
    ///
    /// # Errors
    ///
    /// A function file cannot be read or parsed.
    pub fn compile_source(&self) -> Result<MaterialGraph, String> {
        match &self.doc.mode {
            DocMode::Function(meta) => {
                let name = if model::valid_node_name(&meta.name) {
                    meta.name.clone()
                } else {
                    "function".to_string()
                };
                Ok(function::harness(
                    &meta.to_function(&self.doc.graph.nodes),
                    &name,
                    self.function_context_graph().as_ref(),
                ))
            }
            DocMode::Instance(instance) if !self.doc.graph.layers.is_empty() => {
                let composed = model::resolved_live(
                    &self.doc.graph,
                    self.graph_dir().as_deref(),
                    self.root.as_deref(),
                    &self.live_functions(),
                )?;
                Ok(model::instance_view(&composed, instance))
            }
            _ => model::resolved_live(
                &self.doc.view_graph(),
                self.graph_dir().as_deref(),
                self.root.as_deref(),
                &self.live_functions(),
            ),
        }
    }

    /// The graph the canvas's node swatches render from (and `editor.matgraph_node_preview`):
    /// the preview source for a graph or an instance; for a function tab (KI-ED-073), the
    /// function's own nodes under their names, each input a zero of its type, with the calling
    /// graph's declarations (parameters, textures, switches, functions) when there is one.
    ///
    /// # Errors
    ///
    /// As [`Self::preview_source`] for a graph or an instance; a function tab's include files or
    /// function files cannot be read.
    pub(crate) fn node_swatch_source(&self) -> Result<PreviewSource, String> {
        let DocMode::Function(meta) = &self.doc.mode else {
            return self.preview_source();
        };
        let function = meta.to_function(&self.doc.graph.nodes);
        let mut graph = MaterialGraph::new("function swatches");
        if let Some(context) = self.function_context_graph() {
            graph.params.clone_from(&context.params);
            graph.textures.clone_from(&context.textures);
            graph.switches.clone_from(&context.switches);
            graph.functions.clone_from(&context.functions);
        }
        for (name, node) in &function.nodes {
            let node = match node {
                regia_matgraph::Node::Input(input) => function
                    .inputs
                    .iter()
                    .find(|i| i.name == *input)
                    .map_or(regia_matgraph::Node::Float(0.0), |i| function::zero_of(i.ty)),
                other => other.clone(),
            };
            graph.nodes.insert(name.clone(), node);
        }
        let dir = self
            .context
            .as_ref()
            .and_then(|c| c.path.as_deref())
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let graph = model::resolved_live(
            &graph,
            dir.as_deref(),
            self.root.as_deref(),
            &self.live_functions(),
        )?;
        Ok(PreviewSource { graph, dir })
    }

    /// A function tab's calling graph that was never saved (its context has no path), with the
    /// tab's definition in place of every function of it that reads as the tab's file does on
    /// disk (the calling graph holds its functions read, not their paths). `None` when the tab
    /// has no such context, its file cannot be read, or no function of the graph is it.
    fn unsaved_caller_with_tab(&self) -> Option<MaterialGraph> {
        let DocMode::Function(meta) = &self.doc.mode else {
            return None;
        };
        let context = self.context.as_ref().filter(|c| c.path.is_none())?;
        let text = regia_agent::confined_fs::read_to_string(self.path.as_ref()?).ok()?;
        let saved = MaterialFunction::from_ron(&text).ok()?;
        let live = meta.to_function(&self.doc.graph.nodes);
        let mut graph = context.graph.clone();
        let mut found = false;
        for source in graph.functions.values_mut() {
            if matches!(source, FunctionSource::Inline(f) if *f == saved) {
                *source = FunctionSource::Inline(live.clone());
                found = true;
            }
        }
        found.then_some(graph)
    }

    /// What the preview draws (ADR-7730): a graph or an instance (its parent with the
    /// overrides) with its function files read, function tabs first. A function tab previews its
    /// calling graph with the tab's definition (the caller's open tab, else its file, else the
    /// unsaved graph it was opened from, KI-ED-073), or, with no calling graph, its first output
    /// as an unlit color with its inputs at zero.
    ///
    /// # Errors
    ///
    /// A function file cannot be read, or a function has no output to show.
    pub fn preview_source(&self) -> Result<PreviewSource, String> {
        let live = self.live_functions();
        let root = self.root.as_deref();
        let DocMode::Function(meta) = &self.doc.mode else {
            let dir = self.graph_dir();
            let graph = match &self.doc.mode {
                DocMode::Instance(instance) if !self.doc.graph.layers.is_empty() => {
                    let composed = model::resolved_live(&self.doc.graph, dir.as_deref(), root, &live)?;
                    model::instance_view(&composed, instance)
                }
                _ => model::resolved_live(&self.doc.view_graph(), dir.as_deref(), root, &live)?,
            };
            return Ok(PreviewSource { graph, dir });
        };
        if let Some((graph, dir)) = self.live_caller() {
            let graph = model::resolved_live(graph, dir.as_deref(), root, &live)?;
            return Ok(PreviewSource { graph, dir });
        }
        if let Some(path) = self.context.as_ref().and_then(|c| c.path.clone()) {
            let text = regia_agent::confined_fs::read_to_string(&path)
                .map_err(|e| format!("cannot read the calling graph {}: {e}", path.display()))?;
            let graph = MaterialGraph::from_ron(&text)
                .map_err(|e| format!("cannot load the calling graph {}: {e}", path.display()))?;
            let dir = path.parent().map(Path::to_path_buf);
            let graph = model::resolved_live(&graph, dir.as_deref(), root, &live)?;
            return Ok(PreviewSource { graph, dir });
        }
        // A calling graph that was never saved (KI-ED-073): the graph as the tab opened it, with
        // the tab's definition in place of the function as its file reads.
        if let Some(graph) = self.unsaved_caller_with_tab() {
            let graph = model::resolved_live(&graph, None, root, &live)?;
            return Ok(PreviewSource { graph, dir: None });
        }
        let name = if model::valid_node_name(&meta.name) {
            meta.name.clone()
        } else {
            "function".to_string()
        };
        let harness = function::harness(&meta.to_function(&self.doc.graph.nodes), &name, None);
        let first = harness
            .nodes
            .keys()
            .find(|n| n.starts_with(function::HARNESS_OUTPUT_PREFIX))
            .cloned()
            .ok_or_else(|| "the function has no wired output to preview".to_string())?;
        let graph = node_preview::derived_graph(&harness, &first)?;
        Ok(PreviewSource { graph, dir: None })
    }

    /// Preview source for a specific [`regia_matgraph::LayerPreviewMode`] (`Full`, `Solo(index)`,
    /// or `Mask(index)`). In `Full` mode, falls back to the base layer when an upper entry fails
    /// to compose so the viewport keeps showing the base surface.
    ///
    /// # Errors
    ///
    /// Refused for function tabs, out-of-range layer indices, or when composition fails.
    pub fn preview_source_for_layer(
        &self,
        mode: regia_matgraph::LayerPreviewMode,
    ) -> Result<PreviewSource, String> {
        if matches!(mode, regia_matgraph::LayerPreviewMode::Full) {
            if self.doc.graph.layers.is_empty() || matches!(self.doc.mode, DocMode::Function(_)) {
                return self.preview_source();
            }
            let live = self.live_functions();
            let dir = self.graph_dir();
            let root = self.root.as_deref();
            let mut base_graph = model::with_live_functions(&self.doc.graph, dir.as_deref(), root, &live);
            let mut read = |path: &str| -> Result<String, String> {
                let full = model::graph_file_path(dir.as_deref(), root, path)?;
                regia_agent::confined_fs::read_to_string(&full)
                    .map_err(|e| format!("{}: {e}", full.display()))
            };
            base_graph
                .resolve_function_files(&mut read)
                .map_err(|e| e.to_string())?;
            let (composed, _fallback_errs) =
                layer_stack::compose_editor_layers_preview(&base_graph, dir.as_deref(), root, &live, mode)
                    .map_err(|errs| {
                        errs.iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("; ")
                    })?;
            let mut graph = match &self.doc.mode {
                DocMode::Instance(instance) => model::instance_view(&composed.graph, instance),
                _ => composed.graph,
            };
            if let Some(root) = root {
                graph.resolve_code_includes(&mut regia_matgraph::code::project_include_reader(root));
            }
            return Ok(PreviewSource { graph, dir });
        }
        if matches!(self.doc.mode, DocMode::Function(_)) {
            return Err("layer solo/mask preview is only available on material graphs and instances".into());
        }
        let live = self.live_functions();
        let dir = self.graph_dir();
        let root = self.root.as_deref();
        let mut base_graph = model::with_live_functions(&self.doc.graph, dir.as_deref(), root, &live);
        let mut read = |path: &str| -> Result<String, String> {
            let full = model::graph_file_path(dir.as_deref(), root, path)?;
            regia_agent::confined_fs::read_to_string(&full).map_err(|e| format!("{}: {e}", full.display()))
        };
        base_graph
            .resolve_function_files(&mut read)
            .map_err(|e| e.to_string())?;
        let options = regia_matgraph::LayerComposeOptions {
            preview: mode,
            missing_policy: regia_matgraph::MissingLayerPolicy::Error,
        };
        let composed = layer_stack::compose_editor_layers(&base_graph, dir.as_deref(), root, &live, &options)
            .map_err(|errs| {
                errs.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            })?;
        let mut graph = match &self.doc.mode {
            DocMode::Instance(instance) => model::instance_view(&composed.graph, instance),
            _ => composed.graph,
        };
        if let Some(root) = root {
            graph.resolve_code_includes(&mut regia_matgraph::code::project_include_reader(root));
        }
        Ok(PreviewSource { graph, dir })
    }

    /// Compile diagnostics of the current document (compiled once per graph change, and again
    /// when a save-as moves it to another folder, where its function files resolve, or when
    /// the editor saved a function file).
    pub fn diagnostics(&mut self) -> &Diagnostics {
        let key = (
            self.graph_revision(),
            self.graph_dir(),
            self.session,
            self.files_epoch,
        );
        let fresh = self.diagnostics.as_ref().is_some_and(|(k, _)| *k == key);
        if !fresh {
            let _span = tracing::info_span!(target: "regia_editor", "matgraph_diagnose").entered();
            // A graph calling a file open in a function tab compiles the tab's definition; a
            // function tab is checked against its calling graph as it is now.
            let live = self.live_functions();
            let doc = if matches!(self.doc.mode, DocMode::Function(_)) || live.is_empty() {
                std::borrow::Cow::Borrowed(&self.doc)
            } else {
                let mut doc = self.doc.clone();
                doc.graph =
                    model::with_live_functions(&doc.graph, key.1.as_deref(), self.root.as_deref(), &live);
                std::borrow::Cow::Owned(doc)
            };
            let context = self.function_context_graph();
            let d = model::diagnose_doc(&doc, key.1.as_deref(), self.root.as_deref(), context.as_ref());
            self.diagnostics = Some((key, d));
        }
        match &self.diagnostics {
            Some((_, d)) => d,
            None => unreachable_diagnostics(),
        }
    }

    fn next_session(&mut self) -> u64 {
        self.sessions = self.sessions.max(self.session) + 1;
        self.sessions
    }

    fn reset_document(&mut self, doc: MatGraphDoc, path: Option<PathBuf>, saved: bool) {
        self.saved = saved.then(|| doc.clone());
        self.doc = doc;
        self.disk = path.as_deref().and_then(DocDisk::read);
        self.path = path;
        self.session = self.next_session();
        self.revision += 1;
        self.context = None;
        self.parent_path = None;
        self.ui = panel::PanelState::default();
    }

    /// Makes `text`, the bytes the document was parsed from, what a save compares the file at
    /// `path` with.
    fn opened_bytes(&mut self, path: &Path, text: String) {
        if let Some(disk) = &mut self.disk {
            disk.main = DiskBase::new(path, text.into_bytes());
        }
    }

    /// Starts a new, empty graph (saved to `path` later).
    pub fn new_graph(&mut self, path: Option<PathBuf>) {
        let name = path
            .as_deref()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().trim_end_matches(".matgraph.ron").to_string())
            .unwrap_or_else(|| "untitled".into());
        self.reset_document(
            MatGraphDoc::new(MaterialGraph::new(name), BTreeMap::new()),
            path,
            false,
        );
        self.toast = "new graph".into();
    }

    /// Opens a `.matgraph.ron` (older versions migrate) and its layout sidecar.
    ///
    /// # Errors
    ///
    /// The file cannot be read or parsed.
    pub fn open(&mut self, path: &Path) -> Result<(), String> {
        let text = regia_agent::confined_fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let graph =
            MaterialGraph::from_ron(&text).map_err(|e| format!("cannot load {}: {e}", path.display()))?;
        self.reset_document(
            with_layout(MatGraphDoc::new(graph, BTreeMap::new()), read_layout_file(path)),
            Some(path.to_path_buf()),
            true,
        );
        self.opened_bytes(path, text);
        self.toast = format!("opened {}", path.display());
        Ok(())
    }

    /// Starts a new material function with one `Vec3` input `x` and one output `out` that
    /// passes it through (saved to `path` later), checked against `context`.
    pub fn new_function(&mut self, path: Option<PathBuf>, context: Option<FunctionContext>) {
        let name = path
            .as_deref()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().trim_end_matches(".matfunc.ron").to_string())
            .unwrap_or_else(|| "untitled".into());
        let function = MaterialFunction {
            format_version: regia_matgraph::MATFUNC_FORMAT_VERSION,
            name,
            category: String::new(),
            description: String::new(),
            expose_to_library: false,
            inputs: vec![regia_matgraph::FunctionInput::new(
                "x",
                regia_matgraph::ValueType::Vec3,
            )],
            nodes: BTreeMap::from([("x".to_string(), regia_matgraph::Node::Input("x".into()))]),
            outputs: BTreeMap::from([("out".to_string(), "x".to_string())]),
        };
        self.reset_document(MatGraphDoc::function(function, BTreeMap::new()), path, false);
        self.context = context;
        self.toast = "new function".into();
    }

    /// Opens a `.matfunc.ron` (older versions migrate) and its layout sidecar, checked against
    /// `context` (the graph that calls it, if known).
    ///
    /// # Errors
    ///
    /// The file cannot be read or parsed.
    pub fn open_function(&mut self, path: &Path, context: Option<FunctionContext>) -> Result<(), String> {
        let text = regia_agent::confined_fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let function =
            MaterialFunction::from_ron(&text).map_err(|e| format!("cannot load {}: {e}", path.display()))?;
        self.reset_document(
            with_layout(
                MatGraphDoc::function(function, BTreeMap::new()),
                read_layout_file(path),
            ),
            Some(path.to_path_buf()),
            true,
        );
        self.opened_bytes(path, text);
        self.context = context;
        self.toast = format!("opened function {}", path.display());
        Ok(())
    }

    /// Opens a `.matinst.ron` over its parent graph (read-only, with the parent's layout).
    /// `parent` is the parent graph's file, found from the instance's `parent` field by the
    /// caller.
    ///
    /// # Errors
    ///
    /// Either file cannot be read or parsed.
    pub fn open_instance(&mut self, path: &Path, parent: &Path) -> Result<(), String> {
        let text = regia_agent::confined_fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let instance =
            MaterialInstance::from_ron(&text).map_err(|e| format!("cannot load {}: {e}", path.display()))?;
        self.open_instance_doc(Some(path.to_path_buf()), instance, parent, true)?;
        self.opened_bytes(path, text);
        Ok(())
    }

    /// Starts a new instance of `parent` (no overrides), saved to `path` later. `reference` is
    /// what the instance's `parent` field says (a project-relative path).
    ///
    /// # Errors
    ///
    /// The parent cannot be read or parsed.
    pub fn new_instance(
        &mut self,
        path: Option<PathBuf>,
        parent: &Path,
        reference: &str,
    ) -> Result<(), String> {
        self.open_instance_doc(path, MaterialInstance::new(reference), parent, false)
    }

    fn open_instance_doc(
        &mut self,
        path: Option<PathBuf>,
        instance: MaterialInstance,
        parent: &Path,
        saved: bool,
    ) -> Result<(), String> {
        // A parent that is an instance stands for the graph at the end of its chain (RF-024),
        // with the parent instances' overrides as the graph's defaults (ADR-13194).
        let (chain, graph) = hierarchy::chain_parent_graph(parent, self.root.as_deref())?;
        let graph_file = chain.graph;
        self.reset_document(
            with_layout(
                MatGraphDoc::instance(graph, BTreeMap::new(), instance),
                read_layout_file(&graph_file),
            ),
            path,
            saved,
        );
        self.parent_path = Some(parent.to_path_buf());
        self.toast = format!("instance of {} (the graph is read-only)", parent.display());
        Ok(())
    }

    /// Saves the document to `path` (or the open path), atomically: a graph and its layout
    /// sidecar, a function (`.matfunc.ron`) and its layout sidecar, or an instance's
    /// `.matinst.ron` alone (never its parent). A document with compile errors is saved too
    /// (the toast says so). Returns the path.
    ///
    /// Saving over the open file is refused, before anything is written, while the file or its
    /// layout sidecar holds other bytes than this document read or last wrote; another `path`
    /// is not checked.
    ///
    /// # Errors
    ///
    /// No path, a file changed on disk, or a write failed.
    pub fn save(&mut self, path: Option<&Path>) -> Result<PathBuf, String> {
        let path = path
            .map(Path::to_path_buf)
            .or_else(|| self.path.clone())
            .ok_or_else(|| "no path: pass one to save as".to_string())?;
        let text = match &self.doc.mode {
            DocMode::Graph => self.doc.graph.to_ron().map_err(|e| e.to_string())?,
            DocMode::Function(meta) => meta
                .to_function(&self.doc.graph.nodes)
                .to_ron()
                .map_err(|e| e.to_string())?,
            DocMode::Instance(instance) => instance.to_ron().map_err(|e| e.to_string())?,
        };
        let layout = if matches!(self.doc.mode, DocMode::Instance(_)) {
            None
        } else {
            let layout = layout_file_of(&self.doc);
            let layout_text =
                ron::ser::to_string_pretty(&layout, regia_core::ron_pretty()).map_err(|e| e.to_string())?;
            Some((layout_path(&path), layout_text))
        };
        let same_file = |a: &Path, b: &Path| crate::logic_graph_editor::usages::same_file(a, b);
        let layout_base = self.disk.as_ref().and_then(|d| d.layout.clone());
        if let (Some((file, _)), Some(base)) = (&layout, &layout_base)
            && same_file(file, &base.path)
            && base.changed_on_disk()
        {
            return Err(save_refusal(CheckedSaveError::Conflict { path: file.clone() }));
        }
        let main_base = self.disk.as_ref().map(|d| &d.main);
        let main = save_checked(&path, main_base, Some(text.as_bytes()), false)
            .map_err(save_refusal)?
            .base;
        let layout = match layout {
            None => None,
            Some((file, text)) => {
                match save_checked(&file, layout_base.as_ref(), Some(text.as_bytes()), false) {
                    Ok(saved) => Some(saved.base),
                    Err(error) => {
                        // The main file is this document's own write now, not someone else's.
                        if let Some(disk) = self.disk.as_mut().filter(|d| same_file(&d.main.path, &path)) {
                            disk.main = main;
                        }
                        return Err(save_refusal(error));
                    }
                }
            }
        };
        self.disk = Some(DocDisk { main, layout });
        if matches!(self.doc.mode, DocMode::Function(_)) {
            // Graphs calling this file may have a new signature to show.
            self.files_epoch += 1;
        }
        self.path = Some(path.clone());
        self.saved = Some(self.doc.clone());
        let ok = self.diagnostics().ok;
        self.toast = if ok {
            format!("saved {}", path.display())
        } else {
            format!("saved {} (it does not compile yet)", path.display())
        };
        Ok(path)
    }

    fn take_active(&mut self) -> Tab {
        Tab {
            path: self.path.take(),
            doc: std::mem::take(&mut self.doc),
            saved: self.saved.take(),
            disk: self.disk.take(),
            session: std::mem::take(&mut self.session),
            context: self.context.take(),
            parent_path: self.parent_path.take(),
            toast: std::mem::take(&mut self.toast),
            ui: std::mem::take(&mut self.ui),
        }
    }

    fn put_active(&mut self, tab: Tab) {
        self.path = tab.path;
        self.doc = tab.doc;
        self.saved = tab.saved;
        self.disk = tab.disk;
        self.session = tab.session;
        self.context = tab.context;
        self.parent_path = tab.parent_path;
        self.toast = tab.toast;
        self.ui = tab.ui;
        self.ui.invalidate_canvas();
        self.revision += 1;
    }

    /// Makes room for another document: when one is open it moves to a tab of its own (kept
    /// with its unsaved edits) and the editor is empty until the caller opens or starts one.
    pub fn open_tab(&mut self) {
        if self.is_open() {
            let tab = self.take_active();
            let at = self.active_tab.min(self.parked.len());
            self.parked.insert(at, tab);
            self.active_tab = self.parked.len();
            self.revision += 1;
        }
    }

    /// Every open document in tab order.
    #[must_use]
    pub fn tabs(&self) -> Vec<TabInfo> {
        let info =
            |path: &Option<PathBuf>, doc: &MatGraphDoc, saved: &Option<MatGraphDoc>, active: bool| TabInfo {
                kind: doc_kind(doc),
                label: path.as_deref().and_then(Path::file_name).map_or_else(
                    || format!("untitled {}", doc_kind(doc)),
                    |n| n.to_string_lossy().into_owned(),
                ),
                path: path.clone(),
                dirty: saved.as_ref() != Some(doc),
                active,
            };
        let mut out: Vec<TabInfo> = self
            .parked
            .iter()
            .map(|t| info(&t.path, &t.doc, &t.saved, false))
            .collect();
        if self.is_open() {
            let at = self.active_tab.min(out.len());
            out.insert(at, info(&self.path, &self.doc, &self.saved, true));
        }
        out
    }

    /// Makes tab `index` the active one.
    ///
    /// # Errors
    ///
    /// No such tab.
    pub fn select_tab(&mut self, index: usize) -> Result<(), String> {
        let count = self.tabs().len();
        if index >= count {
            return Err(format!("no tab {index} ({count} open)"));
        }
        if index == self.active_tab && self.is_open() {
            return Ok(());
        }
        if self.is_open() {
            let tab = self.take_active();
            let at = self.active_tab.min(self.parked.len());
            self.parked.insert(at, tab);
        }
        let tab = self.parked.remove(index.min(self.parked.len().saturating_sub(1)));
        self.active_tab = index;
        self.put_active(tab);
        Ok(())
    }

    /// Makes the tab of the never-saved graph that holds a shared-value node `node` active and
    /// frames the node.
    fn show_untitled_node(&mut self, node: &str) -> Result<(), String> {
        let holds = |path: &Option<PathBuf>, doc: &MatGraphDoc| {
            path.is_none()
                && matches!(doc.mode, DocMode::Graph)
                && matches!(
                    doc.graph.nodes.get(node),
                    Some(regia_matgraph::Node::SharedParam { .. })
                )
        };
        if !(self.is_open() && holds(&self.path, &self.doc)) {
            let parked = self
                .parked
                .iter()
                .position(|t| holds(&t.path, &t.doc))
                .ok_or_else(|| format!("no open unsaved graph has the shared-value node `{node}`"))?;
            // The active tab sits between the parked ones.
            let shift = usize::from(self.is_open() && parked >= self.active_tab);
            self.select_tab(parked + shift)?;
        }
        self.select_and_frame(node);
        Ok(())
    }

    /// Closes the active document (unsaved edits are dropped: check [`Self::dirty`] first);
    /// the next tab becomes active. Its undo steps leave the shared stack when closed through
    /// the panel, agent or history flush.
    pub fn close_tab(&mut self) {
        let _ = self.take_active();
        self.revision += 1;
        if self.parked.is_empty() {
            self.active_tab = 0;
            self.toast = "closed".into();
            return;
        }
        let at = self.active_tab.min(self.parked.len() - 1);
        let tab = self.parked.remove(at);
        self.active_tab = at;
        self.put_active(tab);
    }

    /// Session ids of every currently open document (active and parked tabs).
    fn live_sessions(&self) -> Vec<u64> {
        let mut live = Vec::with_capacity(self.parked.len() + usize::from(self.session > 0));
        if self.session > 0 {
            live.push(self.session);
        }
        for tab in &self.parked {
            if tab.session > 0 {
                live.push(tab.session);
            }
        }
        live
    }

    /// The document of session `session`: the active one or a parked tab.
    /// Puts `doc` in the tab of `session` (the active one or a parked one) and points that tab's
    /// parent at the instance's own `parent` when it names a file, so an undone or redone
    /// reparent moves the parent with the document (the autosave and the restore read
    /// `parent_path`). `false` when no open tab has that session.
    fn restore_doc_of_session(&mut self, session: u64, doc: &MatGraphDoc) -> bool {
        let root = self.root.clone();
        let parent_of = |path: Option<&Path>| match doc.mode {
            DocMode::Instance(ref instance) => instance_parent_path(path, root.as_deref(), &instance.parent)
                .ok()
                .filter(|p| p.is_file()),
            _ => None,
        };
        if self.session == session && session > 0 {
            remap_comment_pins(
                &mut self.ui.pinned_comments,
                &self.doc.notes.comments,
                &doc.notes.comments,
            );
            self.doc = doc.clone();
            if let Some(parent) = parent_of(self.path.as_deref()) {
                self.parent_path = Some(parent);
            }
            return true;
        }
        match self
            .parked
            .iter_mut()
            .find(|t| t.session == session && session > 0)
        {
            Some(tab) => {
                remap_comment_pins(
                    &mut tab.ui.pinned_comments,
                    &tab.doc.notes.comments,
                    &doc.notes.comments,
                );
                tab.doc = doc.clone();
                if let Some(parent) = parent_of(tab.path.as_deref()) {
                    tab.parent_path = Some(parent);
                }
                true
            }
            None => false,
        }
    }

    /// Snapshots every open material-graph tab `(session, path, doc)` (active tab plus parked
    /// tabs) for cross-file shared-parameter reference scans and undoable refactors.
    pub(crate) fn open_graph_tabs(&self) -> Vec<(u64, Option<PathBuf>, MatGraphDoc)> {
        let mut out = Vec::new();
        if self.session > 0 && matches!(self.doc.mode, DocMode::Graph) {
            out.push((self.session, self.path.clone(), self.doc.clone()));
        }
        for tab in &self.parked {
            if tab.session > 0 && matches!(tab.doc.mode, DocMode::Graph) {
                out.push((tab.session, tab.path.clone(), tab.doc.clone()));
            }
        }
        out
    }

    /// Applies an updated document to the tab matching `session` and bumps `revision` if found.
    pub(crate) fn apply_tab_doc(&mut self, session: u64, doc: &MatGraphDoc) -> bool {
        if self.restore_doc_of_session(session, doc) {
            self.revision = self.revision.wrapping_add(1);
            true
        } else {
            false
        }
    }
}

fn remap_comment_pins(pins: &mut BTreeSet<usize>, before: &[CommentFrame], after: &[CommentFrame]) {
    if before.len() != after.len() {
        *pins = pins
            .iter()
            .filter_map(|&index| {
                let frame = before.get(index)?;
                after.iter().position(|candidate| candidate == frame)
            })
            .collect();
    }
}

/// `diagnostics()` always fills its cache before reading it; this is the type-level fallback.
fn unreachable_diagnostics() -> &'static Diagnostics {
    static EMPTY: std::sync::OnceLock<Diagnostics> = std::sync::OnceLock::new();
    EMPTY.get_or_init(Diagnostics::default)
}

/// A snapshot edit of the [`MatGraphDoc`] on the shared undo stack. It belongs to the document
/// it was made in: once another graph is open it does nothing, so an undo can never write one
/// graph's snapshot over another (which the next save would put on disk).
pub struct MatGraphEdit {
    label: String,
    merge_key: Option<String>,
    session: u64,
    before: MatGraphDoc,
    after: MatGraphDoc,
    /// Files the edit wrote besides the document (a collapse into a `.matfunc.ron`): undo
    /// puts back their bytes before the edit (or removes a file the edit created), redo
    /// writes them again. A file someone changed since is left alone ([`FileWrite`]).
    files: Vec<FileWrite>,
}

/// One file an edit wrote: its bytes before (`None`: it did not exist) and after.
#[derive(Clone, Debug)]
pub struct FileWrite {
    /// The file.
    pub path: PathBuf,
    /// Its bytes before the edit.
    pub before: Option<Vec<u8>>,
    /// Its bytes after.
    pub after: Vec<u8>,
}

impl FileWrite {
    /// A write of `after` to `path`, remembering what is there now.
    #[must_use]
    pub fn new(path: PathBuf, after: Vec<u8>) -> Self {
        let before = regia_agent::confined_fs::read(&path).ok();
        Self { path, before, after }
    }

    /// Puts the file in its state before (`undo`) or after the edit. A file that already is in
    /// that state is not touched, and one that is in neither state was changed by someone else
    /// since: it is left alone and the error says so.
    fn put(&self, undo: bool) -> Result<(), String> {
        let (before, after) = (self.before.as_deref(), Some(self.after.as_slice()));
        let (from, to) = if undo { (after, before) } else { (before, after) };
        let current = DiskBase::read(&self.path)?;
        if current.bytes.as_deref() == to {
            return Ok(());
        }
        if current.bytes.as_deref() != from {
            return Err(format!(
                "{} changed on disk since the edit, left alone",
                self.path.display()
            ));
        }
        match to {
            Some(bytes) => save_checked(&self.path, Some(&current), Some(bytes), false)
                .map(|_| ())
                .map_err(save_refusal),
            None => match crate::atomic_write::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("cannot remove {}: {e}", self.path.display())),
            },
        }
    }
}

impl MatGraphEdit {
    fn set(world: &mut World, session: u64, doc: &MatGraphDoc, files: &[FileWrite], undo: bool) {
        let mut editor = world.get_resource_or_insert_with(MatGraphEditor::default);
        if !editor.restore_doc_of_session(session, doc) {
            editor.toast = "that undo step belongs to a graph that is no longer open".into();
            return;
        }
        editor.revision += 1;
        let failed: Vec<String> = files.iter().filter_map(|f| f.put(undo).err()).collect();
        if !failed.is_empty() {
            editor.toast = failed.join("; ");
        }
        if !files.is_empty() {
            editor.files_epoch += 1;
        }
    }
}

impl EditorCommand for MatGraphEdit {
    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::session(
            crate::command::scope::MATERIAL_GRAPH,
            self.session,
        )]
    }
    fn apply(&mut self, world: &mut World) {
        Self::set(world, self.session, &self.after, &self.files, false);
    }

    fn revert(&mut self, world: &mut World) {
        Self::set(world, self.session, &self.before, &self.files, true);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<MatGraphEdit>() else {
            return false;
        };
        if self.merge_key.is_some()
            && self.merge_key == next.merge_key
            && self.session == next.session
            && self.files.is_empty()
            && next.files.is_empty()
        {
            self.after = next.after.clone();
            true
        } else {
            false
        }
    }

    fn description(&self) -> String {
        format!("Material graph: {}", self.label)
    }

    fn changes_level_state(&self) -> bool {
        // The graph, function or instance file is its own document. The edit stays on the
        // shared stack (undo still reaches it) without marking the level dirty, so saving
        // the level cannot clear a graph edit the level file does not contain.
        false
    }
}

/// Drops [`MatGraphEdit`] entries whose session is no longer open in any tab from the shared
/// [`UndoStack`].
pub(crate) fn prune_closed(world: &mut World) {
    let live = world
        .get_resource::<MatGraphEditor>()
        .map(MatGraphEditor::live_sessions)
        .unwrap_or_default();
    let Some(mut stack) = world.get_resource_mut::<UndoStack>() else {
        return;
    };
    stack.prune(|command| {
        (command as &dyn std::any::Any)
            .downcast_ref::<MatGraphEdit>()
            .is_some_and(|edit| !live.contains(&edit.session))
    });
}

/// Applies `change` to a copy of the document; on success the copy becomes current and an
/// undo entry is pushed (merged with the previous one when both carry the same `merge_key`,
/// e.g. a node drag). On error, or when nothing changed, the document and the stack stay.
///
/// # Errors
///
/// Whatever `change` returns.
pub fn edit<R>(
    world: &mut World,
    label: &str,
    merge_key: Option<String>,
    change: impl FnOnce(&mut MatGraphDoc) -> Result<R, String>,
) -> Result<R, String> {
    edit_with_files(world, label, merge_key, change, Vec::new)
}

/// [`edit`] that also writes files (`files` runs once the change succeeded and changed the
/// document; the writes and the document change are one undo step).
///
/// # Errors
///
/// Whatever `change` returns, a change the document's mode refuses
/// ([`MatGraphDoc::check_mode_change`]), or a file that cannot be written (nothing changes then).
pub fn edit_with_files<R>(
    world: &mut World,
    label: &str,
    merge_key: Option<String>,
    change: impl FnOnce(&mut MatGraphDoc) -> Result<R, String>,
    files: impl FnOnce() -> Vec<FileWrite>,
) -> Result<R, String> {
    let (before, session) = {
        let mut editor = world.get_resource_or_insert_with(MatGraphEditor::default);
        if editor.session == 0 {
            let session = editor.next_session();
            editor.session = session;
        }
        (editor.doc.clone(), editor.session)
    };
    let mut after = before.clone();
    let result = change(&mut after)?;
    if after == before {
        return Ok(result);
    }
    after.check_mode_change(&before)?;
    let files = files();
    for file in &files {
        file.put(false)?;
    }
    let mut command = MatGraphEdit {
        label: label.to_string(),
        merge_key,
        session,
        before,
        after,
        files,
    };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(command));
    Ok(result)
}

/// The body of a [`PendingEdit`].
pub type EditFn = Box<dyn FnOnce(&mut MatGraphDoc) -> Result<(), String> + Send>;

/// An edit collected while the panel draws (the panel borrows the editor while drawing, then
/// applies its edits through [`edit`]).
pub struct PendingEdit {
    /// Undo label.
    pub label: String,
    /// Coalescing key.
    pub merge_key: Option<String>,
    /// The change.
    pub change: EditFn,
}

impl PendingEdit {
    /// A pending edit.
    pub fn new(
        label: impl Into<String>,
        merge_key: Option<String>,
        change: impl FnOnce(&mut MatGraphDoc) -> Result<(), String> + Send + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            merge_key,
            change: Box::new(change),
        }
    }
}

/// Applies the panel's pending edits in order; a refused edit becomes the toast.
/// The canvas already shows what the user did (a new wire, a moved node); a refused edit, or
/// one that changed nothing, rebuilds the canvas from the document so it never shows a wire
/// the graph does not have.
pub fn apply_pending(world: &mut World, pending: Vec<PendingEdit>) {
    for p in pending {
        let revision = world
            .get_resource_or_insert_with(MatGraphEditor::default)
            .revision;
        let result = edit(world, &p.label, p.merge_key, p.change);
        let mut editor = world.get_resource_or_insert_with(MatGraphEditor::default);
        if let Err(err) = result {
            editor.toast = err;
        }
        if editor.revision == revision {
            editor.ui.invalidate_canvas();
        }
    }
}

/// What [`collapse_selection`] did.
#[derive(Clone, Debug, PartialEq)]
pub struct CollapseReport {
    /// The new function's name.
    pub function: String,
    /// Its signature.
    pub signature: function::Signature,
    /// The `Call` nodes that replaced the selection.
    pub calls: Vec<String>,
    /// The function file written (`None`: the function is inline).
    pub file: Option<PathBuf>,
    /// The compiled code of the default permutation is the same before and after (comments
    /// aside); `None` when the graph did not compile before.
    pub wgsl_identical: Option<bool>,
}

fn normalized_code(graph: &MaterialGraph, dir: Option<&Path>, root: Option<&Path>) -> Option<String> {
    let resolved = model::resolved(graph, dir, root).ok()?;
    let compiled = regia_matgraph::compile_unvalidated(&resolved).ok()?;
    let mut code = function::normalized_wgsl(&compiled.wgsl);
    if let Some(vertex) = &compiled.vertex_wgsl {
        code.push('\n');
        code.push_str(&function::normalized_wgsl(vertex));
    }
    Some(code)
}

/// Collapses `selection` of the open graph into material function `name`
/// ([`function::collapse`]): inline when `file` is `None`, else written to that
/// project-relative `.matfunc.ron` (next to the graph, else under `assets/`) and referenced
/// by path. One undo step: undo restores the graph and the function file's bytes before (a
/// file the collapse created is removed).
///
/// # Errors
///
/// The reasons [`function::collapse`] gives, a bad file path, or a write that failed.
pub fn collapse_selection(
    world: &mut World,
    selection: &std::collections::BTreeSet<String>,
    name: &str,
    file: Option<&str>,
) -> Result<CollapseReport, String> {
    let (doc, dir, root) = {
        let editor = world.get_resource_or_insert_with(MatGraphEditor::default);
        (editor.doc.clone(), editor.graph_dir(), editor.root.clone())
    };
    let resolved = model::resolved(&doc.graph, dir.as_deref(), root.as_deref())?;
    let collapsed = function::collapse(&doc, &resolved, selection, name)?;
    let (source, write) = match file {
        None => (FunctionSource::Inline(collapsed.function.clone()), None),
        Some(rel) => {
            if !rel.ends_with(".matfunc.ron") {
                return Err(format!("`{rel}` must name a `.matfunc.ron` file"));
            }
            let full = function_file_target(dir.as_deref(), root.as_deref(), rel)?;
            if full.exists() {
                return Err(format!("{} already exists: pick another file", full.display()));
            }
            let text = collapsed.function.to_ron().map_err(|e| e.to_string())?;
            (
                FunctionSource::File(rel.to_string()),
                Some(FileWrite::new(full, text.into_bytes())),
            )
        }
    };
    let before_code = normalized_code(&doc.graph, dir.as_deref(), root.as_deref());
    let file_path = write.as_ref().map(|w| w.path.clone());
    let made = collapsed.clone();
    let selection = selection.clone();
    edit_with_files(
        world,
        "collapse into function",
        None,
        move |d| {
            function::apply_collapse(d, &selection, &made, source);
            Ok(())
        },
        move || write.into_iter().collect(),
    )?;
    let after = world.resource::<MatGraphEditor>().doc.graph.clone();
    let after_code = normalized_code(&after, dir.as_deref(), root.as_deref());
    Ok(CollapseReport {
        function: name.to_string(),
        signature: function::Signature::of(&collapsed.function),
        calls: collapsed.calls,
        file: file_path,
        wgsl_identical: before_code.map(|b| Some(b) == after_code),
    })
}

/// Where a new function file goes: next to the graph when the graph has a folder, else under
/// the project's `assets/` (the path rule of [`model::graph_file_path`]). A path that starts with
/// `assets/` names the project's folder, not one next to the graph.
fn function_file_target(dir: Option<&Path>, root: Option<&Path>, rel: &str) -> Result<PathBuf, String> {
    let resolved = model::graph_file_path(dir, root, rel)?;
    let normalized = rel.replace('\\', "/");
    let in_project = root.is_some() && normalized.starts_with("assets/");
    Ok(match dir {
        Some(dir) if !in_project && !resolved.exists() => dir.join(normalized),
        _ => resolved,
    })
}

/// The definition of function `name` of the open graph (a file one is read).
///
/// # Errors
///
/// No such function, or its file cannot be read.
pub fn function_definition(
    editor: &MatGraphEditor,
    name: &str,
) -> Result<(MaterialFunction, Option<PathBuf>), String> {
    let dir = editor.graph_dir();
    match editor.doc.graph.functions.get(name) {
        Some(FunctionSource::Inline(f)) => Ok((f.clone(), None)),
        Some(FunctionSource::File(rel)) => {
            let full = model::graph_file_path(dir.as_deref(), editor.root.as_deref(), rel)?;
            let text = regia_agent::confined_fs::read_to_string(&full)
                .map_err(|e| format!("{}: {e}", full.display()))?;
            let f = MaterialFunction::from_ron(&text).map_err(|e| format!("{}: {e}", full.display()))?;
            Ok((f, Some(full)))
        }
        None => Err(format!("the graph has no function `{name}`")),
    }
}

/// Expands `Call` node `node` of the open graph inline ([`function::expand`]); one undo step.
///
/// # Errors
///
/// Not a `Call` node, its function cannot be read, or [`function::expand`] refuses.
pub fn expand_call(world: &mut World, node: &str) -> Result<function::Expanded, String> {
    let definition = {
        let editor = world.get_resource_or_insert_with(MatGraphEditor::default);
        let Some(regia_matgraph::Node::Call { function, .. }) = editor.doc.graph.nodes.get(node) else {
            return Err(format!("`{node}` is not a Call node"));
        };
        function_definition(&editor, &function.clone())?.0
    };
    let node = node.to_string();
    edit(world, "expand function", None, move |d| {
        function::expand(d, &node, &definition)
    })
}

/// Fixes the stale `Call` nodes of the open graph ([`function::fix_call`]; all of them, or
/// only `nodes`) against the signatures the diagnostics read; one undo step. Returns what
/// changed per node (empty when nothing was stale).
///
/// # Errors
///
/// Not a graph document.
pub fn fix_signatures(world: &mut World, nodes: Option<&[String]>) -> Result<Vec<function::CallFix>, String> {
    let sigs = {
        let mut editor = world.get_resource_or_insert_with(MatGraphEditor::default);
        if !matches!(editor.doc.mode, DocMode::Graph | DocMode::Instance(_)) {
            return Err("fix signatures in the graph that calls the function".into());
        }
        editor.diagnostics().signatures.clone()
    };
    let wanted: Option<Vec<String>> = nodes.map(<[String]>::to_vec);
    edit(world, "fix function signatures", None, move |d| {
        let mut fixes = Vec::new();
        for (name, node) in &mut d.graph.nodes {
            if wanted.as_ref().is_some_and(|w| !w.contains(name)) {
                continue;
            }
            let regia_matgraph::Node::Call { function, .. } = node else {
                continue;
            };
            let Some(sig) = sigs.get(function.as_str()) else {
                continue;
            };
            let sig = sig.clone();
            if let Some(fix) = function::fix_call(name, node, &sig) {
                fixes.push(fix);
            }
        }
        Ok(fixes)
    })
}

/// Copies nodes `names` of the open document to the editor's clipboard (shared by every tab)
/// and returns the RON text ([`clipboard::copy_nodes`]).
///
/// # Errors
///
/// Nothing picked, or a name the document does not have.
pub fn copy_selection(
    world: &mut World,
    names: &std::collections::BTreeSet<String>,
) -> Result<String, String> {
    let mut editor = world.get_resource_or_insert_with(MatGraphEditor::default);
    let text = clipboard::copy_nodes(&editor.doc, names)?;
    editor.clipboard = Some(text.clone());
    crate::graph_kit::clipboard::remember(world, &text);
    Ok(text)
}

/// Copies nodes `names`, then removes them (one undo step; readers are unwired).
///
/// # Errors
///
/// As [`copy_selection`], or a document that refuses the removal (an instance).
pub fn cut_selection(
    world: &mut World,
    names: &std::collections::BTreeSet<String>,
) -> Result<String, String> {
    use crate::graph_kit::clipboard::Editor as _;
    let editor = world.get_resource_or_insert_with(MatGraphEditor::default);
    let text = clipboard::copy_nodes(&editor.doc, names)?;
    MatGraphEditor::remove(world, names)?;
    world.resource_mut::<MatGraphEditor>().remember(&text);
    crate::graph_kit::clipboard::remember(world, &text);
    Ok(text)
}

/// Pastes `text` (or the editor's clipboard) into the open document with the copied
/// selection's top-left corner at `at` ([`clipboard::paste_nodes`]); one undo step. Returns
/// the copied name → the pasted name.
///
/// # Errors
///
/// An empty clipboard, text that is not a node clipboard, or a document that refuses the
/// paste (an instance).
pub fn paste(
    world: &mut World,
    text: Option<&str>,
    at: [f32; 2],
) -> Result<BTreeMap<String, String>, String> {
    let text = match text {
        Some(t) => t.to_string(),
        None => world
            .get_resource_or_insert_with(MatGraphEditor::default)
            .clipboard
            .clone()
            .ok_or_else(|| "the clipboard is empty: copy nodes first".to_string())?,
    };
    edit(world, "paste nodes", None, move |d| {
        clipboard::paste_nodes(d, &text, at)
    })
}

/// Sets typed row `field` of node `node` ([`inspector::set_field`]); one undo step, and
/// repeated edits of the same row (a drag) coalesce until the pointer is released.
///
/// # Errors
///
/// No such node, or the row refuses the value.
pub fn set_node_field(
    world: &mut World,
    node: &str,
    field: &str,
    value: inspector::FieldValue,
) -> Result<(), String> {
    let (node, field) = (node.to_string(), field.to_string());
    let key = format!("field:{node}:{field}");
    edit(world, &format!("set {field}"), Some(key), move |d| {
        let current = d
            .graph
            .nodes
            .get(&node)
            .ok_or_else(|| format!("no node `{node}`"))?;
        let next = inspector::set_field(current, &field, value)?;
        d.set_node(&node, next)
    })
}

/// Aligns or distributes nodes `names` ([`clipboard::arrange`]); one undo step.
///
/// # Errors
///
/// Too few nodes, or an unknown one.
pub fn arrange_nodes(
    world: &mut World,
    names: &std::collections::BTreeSet<String>,
    op: clipboard::Arrange,
) -> Result<(), String> {
    let names = names.clone();
    edit(world, op.name(), None, move |d| clipboard::arrange(d, &names, op))
}

/// Adds a node of `kind` at `pos`, wired to the pin a dropped wire came from
/// ([`search::add_wired`]); one undo step. Returns the new node's name.
///
/// # Errors
///
/// As [`search::add_wired`].
pub fn search_add(
    world: &mut World,
    kind: &str,
    pos: [f32; 2],
    from: Option<search::WireFrom>,
) -> Result<String, String> {
    let kind = kind.to_string();
    edit(world, &format!("add {kind}"), None, move |d| {
        search::add_wired(d, &kind, pos, from.as_ref())
    })
}

/// Splices `kind` into the wire from `source` into `slot` of `target` ([`search::splice_wired`]);
/// one undo step. `target` `None` is the surface sink. Returns the new node's name.
///
/// # Errors
///
/// As [`search::splice_wired`].
pub fn splice_add(
    world: &mut World,
    kind: &str,
    pos: [f32; 2],
    source: &str,
    target: Option<&str>,
    slot: &str,
) -> Result<String, String> {
    let kind = kind.to_string();
    let source = source.to_string();
    let target = target.map(str::to_string);
    let slot = slot.to_string();
    edit(world, "splice node", None, move |d| {
        search::splice_wired(d, &kind, pos, &source, target.as_deref(), &slot)
    })
}

/// Moves one wire onto another pin ([`search::relink_wired`]); one undo step.
/// `None` is the surface sink.
///
/// # Errors
///
/// As [`search::relink_wired`].
pub fn relink_wire(
    world: &mut World,
    old_target: Option<&str>,
    old_slot: &str,
    new_source: &str,
    new_target: Option<&str>,
    new_slot: &str,
) -> Result<(), String> {
    let old_target = old_target.map(str::to_string);
    let old_slot = old_slot.to_string();
    let new_source = new_source.to_string();
    let new_target = new_target.map(str::to_string);
    let new_slot = new_slot.to_string();
    edit(world, "relink wire", None, move |d| {
        search::relink_wired(
            d,
            old_target.as_deref(),
            &old_slot,
            &new_source,
            new_target.as_deref(),
            &new_slot,
        )
    })
}

/// Drops a texture or a `.matfunc.ron` onto the open graph as one undo step.
///
/// A texture adds a texture declaration, a `TexCoord` and a `Sample`. A material function adds
/// a file function and a `Call`. An instance refuses: its graph belongs to the parent.
///
/// # Errors
///
/// [`model::READ_ONLY`] on an instance, or a name the graph cannot store.
pub fn apply_content_drop(world: &mut World, path: &str) -> Result<(), String> {
    let path = path.to_string();
    edit(world, "drop asset", None, move |d| drop_asset(d, &path))
}

/// The document change behind [`apply_content_drop`].
pub(crate) fn drop_asset(doc: &mut MatGraphDoc, path: &str) -> Result<(), String> {
    if matches!(doc.mode, DocMode::Instance(_)) {
        return Err(format!(
            "{}this is an instance: the graph belongs to its parent; open the parent to edit it, or override its parameters, textures and switches",
            model::READ_ONLY
        ));
    }
    if path.to_ascii_lowercase().ends_with(".matfunc.ron") {
        let key = unique_drop_token(doc, &drop_stem(path));
        doc.graph
            .functions
            .insert(key.clone(), FunctionSource::File(path.to_string()));
        doc.add_node(
            None,
            regia_matgraph::Node::Call {
                function: key,
                args: BTreeMap::new(),
                output: None,
            },
            Some([0.0, 0.0]),
        )?;
    } else {
        let name = unique_drop_token(doc, &drop_stem(path));
        doc.graph.textures.push(regia_matgraph::TextureDecl {
            name: name.clone(),
            path: path.to_string(),
            color_space: regia_matgraph::ColorSpace::Srgb,
        });
        let uv = doc.add_node(None, regia_matgraph::Node::TexCoord, Some([0.0, 0.0]))?;
        doc.add_node(
            None,
            regia_matgraph::Node::Sample {
                texture: name,
                uv,
                lod: None,
            },
            Some([220.0, 0.0]),
        )?;
    }
    Ok(())
}

fn drop_stem(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.split('.').next().unwrap_or(name).to_string()
}

fn unique_drop_token(doc: &MatGraphDoc, raw: &str) -> String {
    let mut base: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if base.is_empty() || base.starts_with(|c: char| c.is_ascii_digit()) {
        base = format!("tex_{base}");
    }
    base.truncate(48);
    if base.is_empty() {
        base = "tex".into();
    }
    let taken = |name: &str| {
        doc.graph.nodes.contains_key(name)
            || doc.graph.textures.iter().any(|texture| texture.name == name)
            || doc.graph.functions.contains_key(name)
    };
    if !taken(&base) && model::valid_node_name(&base) {
        return base;
    }
    for n in 2..1000 {
        let suffix = format!("_{n}");
        let room = 48usize.saturating_sub(suffix.len());
        let mut candidate: String = base.chars().take(room).collect();
        candidate.push_str(&suffix);
        if !taken(&candidate) && model::valid_node_name(&candidate) {
            return candidate;
        }
    }
    doc.fresh_name("tex")
}

/// What [`apply_to_selection`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyReport {
    /// The project-relative material path assigned.
    pub path: String,
    /// How many mesh owners got it.
    pub owners: usize,
}

/// Assigns the open graph or instance (its saved file) to the selected mesh owners'
/// `MeshSource.material`: the content browser's material drop edit (spec 19 § 3), one
/// `SetProperty` per owner in one undo step.
///
/// # Errors
///
/// No graph or instance open, a function tab, a document never saved or saved outside the
/// project, nothing selected, or no mesh in the selection.
pub fn apply_to_selection(world: &mut World) -> Result<ApplyReport, String> {
    let root = project_root(world);
    let path = {
        let editor = world
            .get_resource::<MatGraphEditor>()
            .filter(|e| e.is_open())
            .ok_or_else(|| "open a material graph or instance first".to_string())?;
        if matches!(editor.doc.mode, DocMode::Function(_)) {
            return Err(
                "a material function is not a material: apply a graph or an instance that calls it".into(),
            );
        }
        editor
            .path
            .clone()
            .ok_or_else(|| "save the graph first: the level references its file".to_string())?
    };
    let root = root.ok_or_else(|| "no project is open".to_string())?;
    let rel = path
        .strip_prefix(&root)
        .map_err(|_| {
            format!(
                "{} is outside the project: save it under assets/ first",
                path.display()
            )
        })?
        .to_string_lossy()
        .replace('\\', "/");
    let selected: Vec<Entity> = world
        .get_resource::<crate::selection::Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default();
    if selected.is_empty() {
        return Err("select the meshes to apply it to (nothing is selected)".into());
    }
    let mut owners: Vec<Entity> = Vec::new();
    for entity in selected {
        let owner = crate::mesh_source::pick_owner(world, entity);
        if world.get::<regia_render::MeshSource>(owner).is_some() && !owners.contains(&owner) {
            owners.push(owner);
        }
    }
    if owners.is_empty() {
        return Err("the selection has no mesh: select meshes to apply it to".into());
    }
    assign_material(world, &owners, &rel)?;
    crate::mesh_source::resolve_mesh_sources(world);
    Ok(ApplyReport {
        path: rel,
        owners: owners.len(),
    })
}

/// Sets `MeshSource.material` of every owner to `rel` as one undo step, all or nothing
/// (ADR-7451 (1)): every owner is captured before any is changed, so a capture that fails
/// leaves every owner and the undo stack as they were.
fn assign_material(world: &mut World, owners: &[Entity], rel: &str) -> Result<(), String> {
    let commands = owners
        .iter()
        .map(|owner| {
            let new: Box<dyn PartialReflect> = Box::new(rel.to_string());
            crate::command::SetProperty::capture(world, *owner, "MeshSource", "material", new)
                .map_err(|e| format!("cannot assign the material: {e}"))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut group = crate::command::CommandGroup::new(format!("Apply {rel}"));
    for command in commands {
        crate::command::apply_next(world, &mut group.commands, Box::new(command));
    }
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(group));
    Ok(())
}

/// The calling-graph context of a function tab opened from the open graph document: its
/// graph with function files read (the function's own file stays a reference and is
/// replaced by the tab's definition when it compiles).
#[must_use]
pub fn context_of_open_graph(editor: &MatGraphEditor) -> Option<FunctionContext> {
    if !matches!(editor.doc.mode, DocMode::Graph) || !editor.is_open() {
        return None;
    }
    let dir = editor.graph_dir();
    let graph = model::resolved(&editor.doc.graph, dir.as_deref(), editor.root.as_deref())
        .unwrap_or_else(|_| editor.doc.graph.clone());
    Some(FunctionContext {
        path: editor.path.clone(),
        graph,
    })
}

/// Reads a calling graph file as a [`FunctionContext`] (its function files resolved).
///
/// # Errors
///
/// The file cannot be read or parsed.
pub fn context_from_file(path: &Path, root: Option<&Path>) -> Result<FunctionContext, String> {
    let text = regia_agent::confined_fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let graph = MaterialGraph::from_ron(&text).map_err(|e| format!("cannot load {}: {e}", path.display()))?;
    let graph = model::resolved(&graph, path.parent(), root).unwrap_or(graph);
    Ok(FunctionContext {
        path: Some(path.to_path_buf()),
        graph,
    })
}

/// The parent graph file of an instance at `instance_path` whose `parent` field says
/// `reference`: next to the instance, else under the project.
///
/// # Errors
///
/// A reference outside the project.
pub fn instance_parent_path(
    instance_path: Option<&Path>,
    root: Option<&Path>,
    reference: &str,
) -> Result<PathBuf, String> {
    model::graph_file_path(instance_path.and_then(Path::parent), root, reference)
}

/// Resolves a user path: absolute as given, otherwise under the project's `assets/` (a
/// leading `assets/` is accepted).
#[must_use]
pub fn resolve_path(world: &World, path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.is_absolute() {
        return p;
    }
    match project_root(world) {
        Some(root) => {
            let rel = path.strip_prefix("assets/").unwrap_or(path);
            root.join("assets").join(rel)
        }
        None => p,
    }
}

/// The editor's project root, if a project is open.
#[must_use]
pub fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        regia_test_utils::unique_temp_dir(&format!("matgraph-editor-{label}"))
    }

    #[test]
    fn layout_path_appends_layout() {
        assert_eq!(
            layout_path(Path::new("/a/hull.matgraph.ron")),
            PathBuf::from("/a/hull.matgraph.layout.ron")
        );
    }

    /// Two saves never share a temp file and the old fixed `.ron.new`
    /// name is gone, so two writer processes on one project cannot truncate each other's
    /// in-flight temp. The save goes through the shared `crate::atomic_write` helper, whose
    /// temp name is `x.matgraph.ron.<pid>.<serial>.tmp`.
    #[test]
    fn save_uses_a_process_unique_temp_name() {
        let dir = temp_dir("save-temp");
        let target = dir.join("part.matgraph.ron");
        write_atomic(&target, "(nodes:{})\n").expect("write");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "(nodes:{})\n");
        write_atomic(&target, "(nodes:{a:1})\n").expect("second write");
        assert_eq!(
            std::fs::read_to_string(&target).expect("read"),
            "(nodes:{a:1})\n",
            "the rename replaces the earlier save"
        );
        let names: Vec<String> = std::fs::read_dir(&dir)
            .expect("dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".ron.new")),
            "the old fixed temp name is gone: {names:?}"
        );
        assert!(
            names.iter().all(|name| !name.ends_with(".tmp")),
            "no temp file left next to the graph: {names:?}"
        );
        assert!(
            names.contains(&"part.matgraph.ron".to_string()),
            "the save landed: {names:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A save that failed part way (a dirty tab with no
    /// path, a write error) returned before the active tab was restored, so the editor showed a
    /// different document than the user had open.
    #[test]
    fn a_failed_save_of_every_tab_still_restores_the_active_tab() {
        let dir = temp_dir("save-dirty-restore");
        let mut editor = MatGraphEditor::default();
        editor.new_graph(None);
        editor
            .doc
            .add_node(Some("c"), regia_matgraph::Node::Float(0.5), None)
            .expect("add");
        editor.open_tab();
        editor.new_graph(Some(dir.join("b.matgraph.ron")));
        assert_eq!(editor.active_tab, 1);
        assert!(
            editor.save_dirty_documents().is_err(),
            "tab 0 has edits and no path"
        );
        assert_eq!(editor.active_tab, 1, "the user's tab is active again");
        assert_eq!(editor.path.as_deref(), Some(dir.join("b.matgraph.ron").as_path()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn edits_undo_redo_through_the_shared_stack() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world
            .get_resource_or_insert_with(MatGraphEditor::default)
            .new_graph(None);
        edit(&mut world, "add", None, |d| {
            d.add_node(Some("c"), regia_matgraph::Node::Float(0.5), None)
                .map(|_| ())
        })
        .expect("add");
        edit(&mut world, "output", None, |d| {
            d.set_output("roughness", Some("c"))
        })
        .expect("out");
        assert_eq!(
            world
                .resource::<MatGraphEditor>()
                .doc
                .graph
                .output
                .roughness
                .as_deref(),
            Some("c")
        );
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(
            world.resource::<MatGraphEditor>().doc.graph.output.roughness,
            None
        );
        assert!(crate::command::undo_world(&mut world));
        assert!(world.resource::<MatGraphEditor>().doc.graph.nodes.is_empty());
        assert!(crate::command::redo_world(&mut world));
        assert!(
            world
                .resource::<MatGraphEditor>()
                .doc
                .graph
                .nodes
                .contains_key("c")
        );
        // A refused edit pushes nothing.
        let depth = world.resource::<UndoStack>().undo_depth();
        assert!(edit(&mut world, "bad", None, |d| d.set_output("nope", Some("c"))).is_err());
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    }

    /// A graph edit, including one that coalesces, stays undoable without marking the level dirty.
    #[test]
    fn a_graph_edit_does_not_mark_the_level_dirty() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world.resource_mut::<UndoStack>().mark_saved();
        world
            .get_resource_or_insert_with(MatGraphEditor::default)
            .new_graph(None);
        edit(&mut world, "add", None, |d| {
            d.add_node(Some("c"), regia_matgraph::Node::Float(0.5), None)
                .map(|_| ())
        })
        .expect("add");
        let key = Some("move:c".to_string());
        edit(&mut world, "move", key.clone(), |d| d.move_node("c", [1.0, 2.0])).expect("move");
        edit(&mut world, "move", key, |d| d.move_node("c", [3.0, 4.0])).expect("coalesce");
        assert!(!world.resource::<UndoStack>().is_dirty());
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 2);
        assert_eq!(
            world
                .resource::<MatGraphEditor>()
                .doc
                .positions()
                .get("c")
                .copied(),
            Some([3.0, 4.0])
        );
    }

    #[test]
    fn an_undo_from_another_graph_never_touches_the_open_one() {
        let dir = temp_dir("undo-session");
        let a = dir.join("a.matgraph.ron");
        let b = dir.join("b.matgraph.ron");
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        for (path, name, value) in [(&a, "from_a", 0.25), (&b, "from_b", 0.75)] {
            let mut editor = world.get_resource_or_insert_with(MatGraphEditor::default);
            editor.new_graph(Some(path.clone()));
            editor
                .doc
                .add_node(Some(name), regia_matgraph::Node::Float(value), None)
                .expect("add");
            editor.save(None).expect("save");
        }
        world.resource_mut::<MatGraphEditor>().open(&a).expect("open a");
        edit(&mut world, "add", None, |d| {
            d.add_node(Some("edit_a"), regia_matgraph::Node::Time, None)
                .map(|_| ())
        })
        .expect("edit a");
        edit(&mut world, "move", Some("move:from_a".into()), |d| {
            d.move_node("from_a", [1.0, 0.0])
        })
        .expect("move a");

        world.resource_mut::<MatGraphEditor>().open(&b).expect("open b");
        let opened = world.resource::<MatGraphEditor>().doc.clone();
        // The same drag key in the new graph must not merge into the old graph's entry.
        let depth = world.resource::<UndoStack>().undo_depth();
        edit(&mut world, "move", Some("move:from_a".into()), |d| {
            d.move_node("from_b", [2.0, 0.0])
        })
        .expect("move b");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);

        assert!(crate::command::undo_world(&mut world));
        assert_eq!(world.resource::<MatGraphEditor>().doc, opened);
        // These two steps belong to a: b stays b, and saving it writes b.
        assert!(crate::command::undo_world(&mut world));
        assert!(crate::command::undo_world(&mut world));
        let editor = world.resource::<MatGraphEditor>();
        assert_eq!(editor.doc, opened);
        assert_eq!(
            editor.toast,
            "that undo step belongs to a graph that is no longer open"
        );
        assert!(!editor.dirty());
        assert!(crate::command::redo_world(&mut world));
        assert_eq!(world.resource::<MatGraphEditor>().doc, opened);
        world.resource_mut::<MatGraphEditor>().save(None).expect("save b");
        let text = std::fs::read_to_string(&b).expect("read b");
        assert!(text.contains("from_b") && !text.contains("from_a"), "{text}");
    }

    /// Closing or replacing a material graph session drops its undo and redo steps from the shared
    /// history while keeping steps of tabs that remain open.
    #[test]
    fn closed_session_steps_leave_the_shared_history() {
        let dir = temp_dir("prune-closed-session");
        let a = dir.join("a.matgraph.ron");
        let b = dir.join("b.matgraph.ron");
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world.resource_mut::<UndoStack>().mark_saved();
        for (path, name, value) in [(&a, "from_a", 0.25), (&b, "from_b", 0.75)] {
            let mut editor = world.get_resource_or_insert_with(MatGraphEditor::default);
            editor.new_graph(Some(path.clone()));
            editor
                .doc
                .add_node(Some(name), regia_matgraph::Node::Float(value), None)
                .expect("add");
            editor.save(None).expect("save");
        }
        // Replacing a graph drops both its undo and redo steps on flush.
        world.resource_mut::<MatGraphEditor>().open(&a).expect("open a");
        edit(&mut world, "add 1", None, |d| {
            d.add_node(Some("a1"), regia_matgraph::Node::Time, None)
                .map(|_| ())
        })
        .expect("a1");
        edit(&mut world, "add 2", None, |d| {
            d.add_node(Some("a2"), regia_matgraph::Node::Time, None)
                .map(|_| ())
        })
        .expect("a2");
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(
            (
                world.resource::<UndoStack>().undo_depth(),
                world.resource::<UndoStack>().redo_depth(),
            ),
            (1, 1)
        );
        world.resource_mut::<MatGraphEditor>().open(&b).expect("open b");
        crate::shared_panel_history::flush(&mut world);
        let stack = world.resource::<UndoStack>();
        assert_eq!(
            (stack.undo_depth(), stack.redo_depth()),
            (0, 0),
            "replaced session's undo and redo steps are gone"
        );
        assert!(!stack.is_dirty(), "level stays clean");

        // Multi-tab: closing one tab drops only that tab's steps; parked tabs' steps stay.
        edit(&mut world, "edit b", None, |d| {
            d.add_node(Some("b1"), regia_matgraph::Node::Time, None)
                .map(|_| ())
        })
        .expect("b1");
        {
            let mut editor = world.resource_mut::<MatGraphEditor>();
            editor.open_tab();
            editor.new_graph(None);
        }
        edit(&mut world, "edit c1", None, |d| {
            d.add_node(Some("c1"), regia_matgraph::Node::Time, None)
                .map(|_| ())
        })
        .expect("c1");
        edit(&mut world, "edit c2", None, |d| {
            d.add_node(Some("c2"), regia_matgraph::Node::Time, None)
                .map(|_| ())
        })
        .expect("c2");
        assert!(crate::command::undo_world(&mut world));
        crate::shared_panel_history::flush(&mut world);
        assert_eq!(
            (
                world.resource::<UndoStack>().undo_depth(),
                world.resource::<UndoStack>().redo_depth(),
            ),
            (2, 1),
            "both open tabs keep their steps"
        );
        world.resource_mut::<MatGraphEditor>().close_tab();
        crate::shared_panel_history::flush(&mut world);
        let stack = world.resource::<UndoStack>();
        assert_eq!(
            (stack.undo_depth(), stack.redo_depth()),
            (1, 0),
            "closed tab's steps leave while the remaining tab's step stays"
        );
        assert!(crate::command::undo_world(&mut world));
        assert!(
            !world
                .resource::<MatGraphEditor>()
                .doc
                .graph
                .nodes
                .contains_key("b1"),
            "undo reverts the remaining tab's edit"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moves_coalesce_by_key() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world
            .get_resource_or_insert_with(MatGraphEditor::default)
            .new_graph(None);
        edit(&mut world, "add", None, |d| {
            d.add_node(Some("c"), regia_matgraph::Node::Time, None)
                .map(|_| ())
        })
        .expect("add");
        let depth = world.resource::<UndoStack>().undo_depth();
        for i in 0..5 {
            let x = i as f32;
            edit(&mut world, "move", Some("move:c".into()), move |d| {
                d.move_node("c", [x, 0.0])
            })
            .expect("move");
        }
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
        assert_eq!(world.resource::<MatGraphEditor>().doc.layout["c"], [4.0, 0.0]);
    }

    #[test]
    fn save_and_reopen_round_trip_with_layout() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("paint.matgraph.ron");
        let mut editor = MatGraphEditor::default();
        editor.new_graph(Some(path.clone()));
        editor
            .doc
            .add_node(
                Some("v"),
                regia_matgraph::Node::Vec3([0.9, 0.1, 0.1]),
                Some([10.0, 20.0]),
            )
            .expect("add");
        editor
            .doc
            .add_node(Some("r"), regia_matgraph::Node::Float(0.4), None)
            .expect("add");
        editor.doc.set_output("base_color", Some("v")).expect("out");
        editor.doc.set_output("roughness", Some("r")).expect("out");
        editor.revision += 1;
        assert!(editor.dirty());
        let saved = editor.save(None).expect("save");
        assert_eq!(saved, path);
        assert!(!editor.dirty());
        assert!(layout_path(&path).exists());
        let mut again = MatGraphEditor::default();
        again.open(&path).expect("open");
        assert_eq!(again.doc.graph, editor.doc.graph);
        assert_eq!(again.doc.layout["v"], [10.0, 20.0]);
        assert!(
            again.doc.layout.contains_key("r"),
            "auto-laid nodes are saved too"
        );
        assert!(again.diagnostics().ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_newer_or_broken_layout_is_ignored() {
        let dir = temp_dir("layout");
        let path = dir.join("g.matgraph.ron");
        std::fs::write(
            layout_path(&path),
            "(format_version: 3, positions: {\"a\": (1.0, 2.0)})",
        )
        .expect("write");
        assert!(read_layout(&path).is_empty());
        std::fs::write(layout_path(&path), "not ron").expect("write");
        assert!(read_layout(&path).is_empty());
        std::fs::write(
            layout_path(&path),
            "(format_version: 1, positions: {\"a\": (1.0, 2.0)})",
        )
        .expect("write");
        assert_eq!(read_layout(&path)["a"], [1.0, 2.0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diagnostics_are_cached_per_graph_change() {
        let mut editor = MatGraphEditor::default();
        editor.new_graph(None);
        let before = regia_matgraph::thread_compile_count();
        let _ = editor.diagnostics();
        let _ = editor.diagnostics();
        assert_eq!(regia_matgraph::thread_compile_count(), before + 1);
        // A canvas move bumps the revision but not the graph: no recompile.
        editor.doc.layout.insert("x".into(), [1.0, 2.0]);
        editor.revision += 1;
        let _ = editor.diagnostics();
        assert_eq!(regia_matgraph::thread_compile_count(), before + 1);
        // A graph change recompiles once.
        editor
            .doc
            .graph
            .nodes
            .insert("t".into(), regia_matgraph::Node::Time);
        editor.revision += 1;
        let _ = editor.diagnostics();
        let _ = editor.diagnostics();
        assert_eq!(regia_matgraph::thread_compile_count(), before + 2);
        // A save-as to another folder recompiles (function files resolve against it).
        editor.path = Some(PathBuf::from("elsewhere/g.matgraph.ron"));
        let _ = editor.diagnostics();
        assert_eq!(regia_matgraph::thread_compile_count(), before + 3);
    }

    #[test]
    fn kib_editor_graph_interaction_material_splice_is_one_undo() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world
            .get_resource_or_insert_with(MatGraphEditor::default)
            .new_graph(None);
        edit(&mut world, "fixture", None, |d| {
            d.add_node(Some("k"), regia_matgraph::Node::Float(0.5), Some([0.0, 0.0]))?;
            d.add_node(
                Some("s"),
                regia_matgraph::Node::Saturate(String::new()),
                Some([220.0, 0.0]),
            )?;
            d.connect("k", "s", "x")?;
            Ok(())
        })
        .expect("fixture");
        let depth = world.resource::<UndoStack>().undo_depth();
        let name = splice_add(&mut world, "Mul", [100.0, 0.0], "k", Some("s"), "x").expect("splice");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
        let doc = &world.resource::<MatGraphEditor>().doc;
        assert_eq!(
            doc.graph.nodes[&name],
            regia_matgraph::Node::Mul("k".into(), String::new())
        );
        assert_eq!(doc.graph.nodes["s"], regia_matgraph::Node::Saturate(name.clone()));
        assert!(crate::command::undo_world(&mut world));
        let doc = &world.resource::<MatGraphEditor>().doc;
        assert_eq!(doc.graph.nodes["s"], regia_matgraph::Node::Saturate("k".into()));
        assert!(!doc.graph.nodes.contains_key(&name));
    }

    #[test]
    fn kib_editor_graph_interaction_material_drop_is_one_undo() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world
            .get_resource_or_insert_with(MatGraphEditor::default)
            .new_graph(None);
        let depth = world.resource::<UndoStack>().undo_depth();
        apply_content_drop(&mut world, "assets/stone.png").expect("texture");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
        let doc = &world.resource::<MatGraphEditor>().doc;
        assert!(
            doc.graph
                .textures
                .iter()
                .any(|texture| { texture.name == "stone" && texture.path == "assets/stone.png" })
        );
        let sample = doc.graph.nodes.values().find_map(|node| match node {
            regia_matgraph::Node::Sample { texture, uv, lod } => Some((texture, uv, lod)),
            _ => None,
        });
        let (texture, uv, lod) = sample.expect("sample");
        assert_eq!(texture, "stone");
        assert!(lod.is_none());
        assert!(matches!(
            doc.graph.nodes.get(uv),
            Some(regia_matgraph::Node::TexCoord)
        ));
        assert!(crate::command::undo_world(&mut world));
        assert!(world.resource::<MatGraphEditor>().doc.graph.textures.is_empty());

        let depth = world.resource::<UndoStack>().undo_depth();
        apply_content_drop(&mut world, "assets/lib/uv.matfunc.ron").expect("function");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
        let doc = &world.resource::<MatGraphEditor>().doc;
        assert!(matches!(
            doc.graph.functions.get("uv"),
            Some(regia_matgraph::FunctionSource::File(path)) if path == "assets/lib/uv.matfunc.ron"
        ));
        assert!(doc.graph.nodes.values().any(|node| matches!(
            node,
            regia_matgraph::Node::Call { function, args, output }
                if function == "uv" && args.is_empty() && output.is_none()
        )));
        assert!(crate::command::undo_world(&mut world));

        world.resource_mut::<MatGraphEditor>().doc.mode =
            DocMode::Instance(regia_matgraph::MaterialInstance::new("parent.matgraph.ron"));
        let depth = world.resource::<UndoStack>().undo_depth();
        let err = apply_content_drop(&mut world, "assets/stone.png").expect_err("instance");
        assert!(err.starts_with(model::READ_ONLY), "{err}");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    }

    #[test]
    fn kib_editor_graph_interaction_material_relink_is_one_undo() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world
            .get_resource_or_insert_with(MatGraphEditor::default)
            .new_graph(None);
        edit(&mut world, "fixture", None, |d| {
            d.add_node(Some("k"), regia_matgraph::Node::Float(0.5), Some([0.0, 0.0]))?;
            d.add_node(
                Some("s"),
                regia_matgraph::Node::Saturate(String::new()),
                Some([220.0, 0.0]),
            )?;
            d.add_node(
                Some("t"),
                regia_matgraph::Node::Saturate(String::new()),
                Some([220.0, 80.0]),
            )?;
            d.connect("k", "s", "x")?;
            Ok(())
        })
        .expect("fixture");
        let depth = world.resource::<UndoStack>().undo_depth();
        relink_wire(&mut world, Some("s"), "x", "k", Some("t"), "x").expect("relink");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
        let doc = &world.resource::<MatGraphEditor>().doc;
        assert_eq!(
            doc.graph.nodes["s"],
            regia_matgraph::Node::Saturate(String::new())
        );
        assert_eq!(doc.graph.nodes["t"], regia_matgraph::Node::Saturate("k".into()));
        assert!(crate::command::undo_world(&mut world));
        let doc = &world.resource::<MatGraphEditor>().doc;
        assert_eq!(doc.graph.nodes["s"], regia_matgraph::Node::Saturate("k".into()));
        assert_eq!(
            doc.graph.nodes["t"],
            regia_matgraph::Node::Saturate(String::new())
        );
    }

    /// An untitled graph with anything in it (layers, declarations, comments) and an untitled
    /// instance are work: the close prompt names them and opening another graph asks first.
    #[test]
    fn untitled_documents_without_nodes_count_as_unsaved_work() {
        let mut editor = MatGraphEditor::default();
        editor.new_graph(None);
        assert!(!editor.has_unsaved_work(), "an untouched new graph is not work");
        assert!(editor.unsaved_labels().is_empty());

        let changes: [fn(&mut MatGraphDoc); 3] = [
            |doc| {
                doc.graph.layers.push(regia_matgraph::MaterialLayerSlot::new(
                    "base",
                    "assets/base.matlayer.ron",
                ));
            },
            |doc| {
                doc.graph.switches.push(regia_matgraph::SwitchDecl {
                    name: "wet".into(),
                    default: true,
                    tiers: Default::default(),
                });
            },
            |doc| {
                doc.add_comment("todo", [0.0, 0.0], [10.0, 10.0])
                    .expect("comment");
            },
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut editor = MatGraphEditor::default();
            editor.new_graph(None);
            change(&mut editor.doc);
            assert!(editor.has_unsaved_work(), "change {index}");
            assert_eq!(editor.unsaved_labels().len(), 1, "change {index}");
            assert!(editor.save_dirty_documents().is_err(), "change {index}");
        }

        // An instance of a layered parent (no nodes of its own).
        let dir = temp_dir("untitled-instance");
        let parent = dir.join("stack.matgraph.ron");
        std::fs::write(&parent, MaterialGraph::new("stack").to_ron().expect("ron")).expect("parent");
        let mut editor = MatGraphEditor::default();
        editor
            .new_instance(None, &parent, "stack.matgraph.ron")
            .expect("instance");
        assert!(editor.has_unsaved_work());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A graph file, or its layout sidecar, that changed on disk since it was read or written is
    /// not overwritten by Save; the edits stay in the editor and Save as another path works.
    #[test]
    fn save_refuses_files_changed_on_disk() {
        let dir = temp_dir("disk-conflict");
        for external in ["g.matgraph.ron", "g.matgraph.layout.ron"] {
            let path = dir.join("g.matgraph.ron");
            let mut editor = MatGraphEditor::default();
            editor.new_graph(Some(path.clone()));
            editor
                .doc
                .add_node(Some("a"), regia_matgraph::Node::Float(1.0), None)
                .expect("add");
            editor.save(None).expect("first save");
            editor.save(None).expect("the editor's own write is no conflict");
            // A parked tab keeps what it read, and so does an opened file.
            editor.open_tab();
            editor.open(&path).expect("open");
            editor.close_tab();

            let target = dir.join(external);
            let other = path.with_file_name(if external == "g.matgraph.ron" {
                "g.matgraph.layout.ron"
            } else {
                "g.matgraph.ron"
            });
            let kept = std::fs::read(&other).expect("other file");
            std::fs::write(&target, "// external edit\n").expect("external");
            editor
                .doc
                .add_node(Some("b"), regia_matgraph::Node::Float(2.0), None)
                .expect("add");
            let err = editor.save(None).expect_err("conflict");
            assert!(err.contains("changed on disk"), "{err}");
            assert_eq!(
                std::fs::read_to_string(&target).expect("read"),
                "// external edit\n",
                "{external} is kept"
            );
            assert_eq!(std::fs::read(&other).expect("read"), kept, "nothing was written");
            assert!(editor.dirty() && editor.doc.graph.nodes.contains_key("b"));
            let copy = dir.join("copy.matgraph.ron");
            editor.save(Some(&copy)).expect("save as");
            assert!(!editor.dirty());
            std::fs::remove_file(&path).expect("reset");
            std::fs::remove_file(layout_path(&path)).expect("reset layout");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Undo and redo of an edit that wrote a function file leave the file alone when someone
    /// changed it since, and still move the document.
    #[test]
    fn undo_of_a_file_edit_keeps_an_external_change() {
        let dir = temp_dir("undo-file");
        let file = dir.join("wear.matfunc.ron");
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        let write = FileWrite::new(file.clone(), b"made".to_vec());
        edit_with_files(
            &mut world,
            "collapse",
            None,
            |d| {
                d.add_node(Some("a"), regia_matgraph::Node::Float(1.0), None)
                    .map(|_| ())
            },
            move || vec![write],
        )
        .expect("edit");
        assert_eq!(std::fs::read(&file).expect("read"), b"made");
        // Untouched, undo removes the file it created and redo writes it again.
        crate::command::undo_world(&mut world);
        assert!(!file.exists());
        crate::command::redo_world(&mut world);
        assert_eq!(std::fs::read(&file).expect("read"), b"made");

        std::fs::write(&file, b"external").expect("external");
        crate::command::undo_world(&mut world);
        assert_eq!(std::fs::read(&file).expect("kept on undo"), b"external");
        let editor = world.resource::<MatGraphEditor>();
        assert!(editor.doc.graph.nodes.is_empty(), "the document is undone");
        assert!(editor.toast.contains("changed on disk"), "{}", editor.toast);
        crate::command::redo_world(&mut world);
        assert_eq!(std::fs::read(&file).expect("kept on redo"), b"external");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new function file named under `assets/` goes to the project's `assets/`, not to a second
    /// `assets/` next to the graph; a bare name still goes next to the graph.
    #[test]
    fn function_file_target_does_not_duplicate_the_assets_folder() {
        let dir = temp_dir("func-target");
        let materials = dir.join("assets/materials");
        std::fs::create_dir_all(&materials).expect("dirs");
        let target = |rel: &str| function_file_target(Some(&materials), Some(&dir), rel).expect(rel);
        assert_eq!(
            target("assets/fx/wear.matfunc.ron"),
            dir.join("assets/fx/wear.matfunc.ron")
        );
        assert_eq!(target("wear.matfunc.ron"), materials.join("wear.matfunc.ron"));
        assert_eq!(
            function_file_target(Some(&materials), None, "assets/wear.matfunc.ron").expect("no project"),
            materials.join("assets/wear.matfunc.ron")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
