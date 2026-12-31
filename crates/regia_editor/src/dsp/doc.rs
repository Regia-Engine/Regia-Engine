// SPDX-License-Identifier: MPL-2.0
//! The open DSP graph document (`docs/specs/130-audio-dsp-graph.md` § 5, ADR-10788): the
//! `AudioGraphDef` being edited, the file's bytes as last read or written, the project names it
//! resolves against, the edit operations and their undo entries, and the compile and save flow.
//!
//! Compile calls the runtime ([`regia_audio::dsp::compile::compile_document`]); this module does
//! not evaluate the graph. Save writes through the format's own serializer
//! ([`AudioGraphDef::to_ron`]) and only when the document changed.

use std::path::{Path, PathBuf};

use regia_audio::dsp::compile::{DspCompileReport, compile_document};
use regia_audio::dsp_graph::{
    AudioGraphDef, DSP_GRAPH_PATH, DspGraphIssue, DspGraphTargets, DspGraphView, DspTarget, LayoutPos,
    MAX_MODULATIONS, MAX_MODULATORS, ModulationDef, ModulatorDef, ModulatorSource, PatchParamSourceDef,
    codes,
};
use regia_audio::{AudioPatchDef, BusLayout};
use regia_ecs::prelude::*;

use crate::command::{EditorCommand, UndoStack};
use crate::data_panels::{PanelError, confined, write_atomic};

/// Editor-side codes of the DSP graph surface (lowercase ascii, digits and `_`; documented in
/// `book/agents/dsp-graph.md`). The document and runtime codes are
/// `regia_audio::dsp_graph::codes` and `regia_audio::dsp::compile::compile_codes`.
pub mod editor_codes {
    /// No project is open.
    pub const NO_PROJECT: &str = "dsp_no_project";
    /// No DSP graph document is open (`editor.dsp_open` or `editor.dsp_new` first).
    pub const NO_DOCUMENT: &str = "dsp_no_document";
    /// `editor.dsp_new` names a file that already exists.
    pub const FILE_EXISTS: &str = "dsp_file_exists";
    /// The file could not be read or written.
    pub const IO_FAILED: &str = "dsp_io_failed";
    /// The path is not a relative `.ron` path inside the project.
    pub const BAD_PATH: &str = "dsp_bad_path";
    /// An `editor.dsp_edit` op is malformed or unknown.
    pub const BAD_OP: &str = "dsp_bad_op";
    /// A modulation index is out of range.
    pub const BAD_INDEX: &str = "dsp_bad_index";
    /// A modulation target is missing or malformed.
    pub const UNKNOWN_TARGET: &str = "dsp_unknown_target";
}

/// The prefix `confined` and `write_atomic` put before `_bad_path` and `_io_failed`.
const PREFIX: &str = "dsp";

pub(crate) fn err(code: &str, message: impl Into<String>) -> PanelError {
    PanelError::new(code, message)
}

/// The open document.
#[derive(Clone, Debug)]
pub struct DspDoc {
    /// Project-relative path of the file (`config/audio_graph.ron` by default).
    pub path: String,
    /// The file's text as last read or written (`None` for a new document never saved).
    pub original: Option<String>,
    /// The document as that text parses (`None` for a new document never saved).
    pub saved: Option<AudioGraphDef>,
    /// The document being edited.
    pub def: AudioGraphDef,
}

impl DspDoc {
    /// Whether the document differs from its file (a new, never-saved document is dirty).
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.saved.as_ref() != Some(&self.def)
    }
}

/// One edit of the document: what a panel widget or an `editor.dsp_edit` op asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum DspOp {
    /// Adds a modulator (the name must be new).
    AddModulator(ModulatorDef),
    /// Removes the modulator, the modulations that read it and its canvas position.
    RemoveModulator(String),
    /// Replaces the modulator's source (kind and fields), keeping its name.
    SetModulator(String, ModulatorSource),
    /// Appends a modulation.
    AddModulation(ModulationDef),
    /// Removes the modulation at the index.
    RemoveModulation(usize),
    /// Sets a modulation's amount.
    SetAmount(usize, f32),
    /// Sets (or with `None` clears) a modulation's curve.
    SetCurve(usize, Option<Vec<(f32, f32)>>),
    /// Enables or disables a modulation.
    SetEnabled(usize, bool),
    /// Adds a canvas note.
    AddNote(String, LayoutPos),
    /// Moves (or places) a canvas node by its layout key (`bus:World`, `mod:wind`).
    MoveNode(String, LayoutPos),
    /// Chain or free view.
    SetView(DspGraphView),
    /// The modulation write cap, ticks per second.
    SetTickHz(u32),
}

impl DspOp {
    /// A coalescing key: consecutive edits with the same key merge into one undo entry (slider
    /// drags).
    #[must_use]
    pub fn key(&self) -> Option<String> {
        match self {
            Self::SetAmount(i, _) => Some(format!("amount:{i}")),
            Self::SetCurve(i, Some(_)) => Some(format!("curve:{i}")),
            Self::MoveNode(key, _) => Some(format!("move:{key}")),
            Self::SetTickHz(_) => Some("tick_hz".into()),
            Self::SetModulator(name, _) => Some(format!("modulator:{name}")),
            _ => None,
        }
    }

    /// A short label for the undo history.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::AddModulator(_) => "add modulator",
            Self::RemoveModulator(_) => "remove modulator",
            Self::SetModulator(..) => "set modulator",
            Self::AddModulation(_) => "add modulation",
            Self::RemoveModulation(_) => "remove modulation",
            Self::SetAmount(..) => "set amount",
            Self::SetCurve(..) => "set curve",
            Self::SetEnabled(..) => "enable modulation",
            Self::AddNote(..) => "add note",
            Self::MoveNode(..) => "move node",
            Self::SetView(_) => "set view",
            Self::SetTickHz(_) => "set tick rate",
        }
    }
}

fn modulation_mut(def: &mut AudioGraphDef, index: usize) -> Result<&mut ModulationDef, PanelError> {
    let len = def.modulations.len();
    def.modulations.get_mut(index).ok_or_else(|| {
        err(
            editor_codes::BAD_INDEX,
            format!("modulation index {index} is out of range (the document has {len})"),
        )
    })
}

fn finite(v: f32, what: &str) -> Result<f32, PanelError> {
    if v.is_finite() {
        Ok(v)
    } else {
        Err(err(codes::BAD_VALUE, format!("{what} must be a finite number")))
    }
}

/// Applies `op` to `def`. Refuses what can never become valid (a duplicate or blank name, a cap,
/// an index out of range, a non-finite number); a name that does not resolve in the project is
/// not refused here, it is a validation issue the compile reports.
///
/// # Errors
///
/// `dsp_bad_name`, `dsp_too_many_modulators`, `dsp_too_many_modulations`,
/// `dsp_unknown_modulator`, `dsp_bad_index` or `dsp_bad_value`.
pub fn apply_op(def: &mut AudioGraphDef, op: &DspOp) -> Result<(), PanelError> {
    match op {
        DspOp::AddModulator(m) => {
            if m.name.trim().is_empty() {
                return Err(err(codes::BAD_NAME, "a modulator name must not be blank"));
            }
            if def.modulators.iter().any(|d| d.name == m.name) {
                return Err(err(
                    codes::BAD_NAME,
                    format!("a modulator named {:?} already exists", m.name),
                ));
            }
            if def.modulators.len() >= MAX_MODULATORS {
                return Err(err(
                    codes::TOO_MANY_MODULATORS,
                    format!("a document holds at most {MAX_MODULATORS} modulators"),
                ));
            }
            def.modulators.push(m.clone());
        }
        DspOp::RemoveModulator(name) => {
            let Some(at) = def.modulators.iter().position(|d| d.name == *name) else {
                return Err(err(
                    codes::UNKNOWN_MODULATOR,
                    format!("no modulator named {name:?}"),
                ));
            };
            def.modulators.remove(at);
            def.modulations.retain(|m| m.from != *name);
            def.layout.nodes.remove(&format!("mod:{name}"));
        }
        DspOp::SetModulator(name, source) => {
            let Some(m) = def.modulators.iter_mut().find(|d| d.name == *name) else {
                return Err(err(
                    codes::UNKNOWN_MODULATOR,
                    format!("no modulator named {name:?}"),
                ));
            };
            *m = ModulatorDef::new(name.clone(), source.clone());
        }
        DspOp::AddModulation(m) => {
            if def.modulations.len() >= MAX_MODULATIONS {
                return Err(err(
                    codes::TOO_MANY_MODULATIONS,
                    format!("a document holds at most {MAX_MODULATIONS} modulations"),
                ));
            }
            if !def.modulators.iter().any(|d| d.name == m.from) {
                return Err(err(
                    codes::UNKNOWN_MODULATOR,
                    format!("no modulator named {:?} (add it first)", m.from),
                ));
            }
            finite(m.amount, "amount")?;
            def.modulations.push(m.clone());
        }
        DspOp::RemoveModulation(i) => {
            modulation_mut(def, *i)?;
            def.modulations.remove(*i);
        }
        DspOp::SetAmount(i, amount) => {
            let amount = finite(*amount, "amount")?;
            modulation_mut(def, *i)?.amount = amount;
        }
        DspOp::SetCurve(i, points) => {
            if let Some(points) = points {
                for (x, y) in points {
                    finite(*x, "curve x")?;
                    finite(*y, "curve y")?;
                }
            }
            modulation_mut(def, *i)?.curve = points.clone();
        }
        DspOp::SetEnabled(i, on) => modulation_mut(def, *i)?.enabled = *on,
        DspOp::AddNote(text, at) => {
            finite(at.x, "note x")?;
            finite(at.y, "note y")?;
            def.layout.notes.push((*at, text.clone()));
        }
        DspOp::MoveNode(key, at) => {
            if key.trim().is_empty() {
                return Err(err(codes::BAD_NAME, "a node key must not be blank"));
            }
            finite(at.x, "node x")?;
            finite(at.y, "node y")?;
            def.layout.nodes.insert(key.clone(), *at);
        }
        DspOp::SetView(view) => def.layout.view = *view,
        DspOp::SetTickHz(hz) => def.tick_hz = *hz,
    }
    Ok(())
}

/// What a compile found, kept for the panel and `editor.dsp_get`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileView {
    /// The runtime's report.
    pub report: DspCompileReport,
    /// Bytes Write targets would write (0 when the file is unchanged).
    pub bytes_to_write: usize,
}

/// The DSP graph panel's state (a resource of the edit world).
#[derive(Resource, Debug, Default)]
pub struct DspGraphPanel {
    pub(crate) doc: Option<DspDoc>,
    /// The project names the document resolves against, refreshed on every compile.
    pub(crate) targets: DspGraphTargets,
    pub(crate) last_compile: Option<CompileView>,
    pub(crate) last_error: Option<PanelError>,
    pub(crate) compiles: u64,
    pub(crate) saves: u64,
    pub(crate) ui: super::panel::PanelScratch,
}

impl DspGraphPanel {
    /// The open document.
    #[must_use]
    pub fn doc(&self) -> Option<&DspDoc> {
        self.doc.as_ref()
    }

    /// The last compile, if any.
    #[must_use]
    pub fn last_compile(&self) -> Option<&CompileView> {
        self.last_compile.as_ref()
    }

    /// Compiles run so far, including edits, undo and redo.
    #[must_use]
    pub fn compiles(&self) -> u64 {
        self.compiles
    }
}

/// One undoable change of the document (a before/after snapshot).
pub struct DspEdit {
    before: AudioGraphDef,
    after: AudioGraphDef,
    key: Option<String>,
    label: &'static str,
}

impl DspEdit {
    fn set(world: &mut World, def: &AudioGraphDef) {
        if let Some(mut panel) = world.get_resource_mut::<DspGraphPanel>()
            && let Some(doc) = panel.doc.as_mut()
        {
            doc.def = def.clone();
        }
        // Undo and redo use the same path as the initial edit. Never leave the panel or
        // dsp_get displaying a compile of the snapshot that was just replaced.
        let _ = refresh_or_clear(world);
    }
}

/// [`recompile`], and when the refresh cannot run (no project, no document) the panel drops its
/// previous compile and records the error, so neither the panel nor `editor.dsp_get` shows a
/// compile of an older state (ADR-10857; a no-op edit and undo/redo take this path).
fn refresh_or_clear(world: &mut World) -> Result<CompileView, PanelError> {
    let result = recompile(world);
    if let Err(error) = &result
        && let Some(mut panel) = world.get_resource_mut::<DspGraphPanel>()
    {
        panel.last_compile = None;
        panel.last_error = Some(error.clone());
    }
    result
}

impl EditorCommand for DspEdit {
    fn changes_nothing(&self) -> bool {
        self.before == self.after
    }

    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::only(
            crate::command::scope::AUDIO_GRAPH,
        )]
    }
    fn apply(&mut self, world: &mut World) {
        Self::set(world, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        Self::set(world, &self.before);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<DspEdit>() else {
            return false;
        };
        if self.key.is_some() && self.key == next.key && self.after == next.before {
            self.after = next.after.clone();
            true
        } else {
            false
        }
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("DSP graph: {}", self.label)
    }
}

fn root_of(world: &World) -> Result<PathBuf, PanelError> {
    crate::mesh_source::project_root(world)
        .ok_or_else(|| err(editor_codes::NO_PROJECT, "no project is open; open one first"))
}

fn full_path(root: &Path, path: &str) -> Result<PathBuf, PanelError> {
    confined(root, path, &[".ron"], PREFIX)
}

/// Most `.audiopatch.ron` files the project scan reads (a bound on a huge project).
const MAX_PATCH_FILES: usize = 4096;
/// Deepest directory the project scan enters under `assets/`.
const MAX_SCAN_DEPTH: usize = 16;

/// The names a document resolves against in the project at `root`: the bus tree of
/// `config/audio.ron` (the default tree when the file is missing or does not parse, as the
/// runtime falls back) and every `.audiopatch.ron` under `assets/`, by its asset name
/// (`audio/rover`) and its declared name.
#[must_use]
pub fn project_targets(root: &Path) -> DspGraphTargets {
    let layout = std::fs::read_to_string(root.join(crate::creators::AUDIO_CONFIG_PATH))
        .ok()
        .and_then(|text| BusLayout::parse(&text).ok())
        .unwrap_or_else(BusLayout::default_tree);
    let mut targets = DspGraphTargets::from_bus_layout(&layout);
    let assets = root.join("assets");
    let mut stack = vec![(assets.clone(), 0usize)];
    let mut files = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                if depth < MAX_SCAN_DEPTH {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.to_ascii_lowercase().ends_with(".audiopatch.ron") || files >= MAX_PATCH_FILES {
                continue;
            }
            files += 1;
            let Some(def) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| AudioPatchDef::from_ron(&text).ok())
            else {
                continue;
            };
            if let Ok(rel) = path.strip_prefix(&assets) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                let asset = rel.get(..rel.len() - ".audiopatch.ron".len()).unwrap_or(&rel);
                targets.add_patch(asset.to_owned(), &def);
            }
            if !def.name.is_empty() {
                targets.add_patch(def.name.clone(), &def);
            }
        }
    }
    targets
}

fn install_doc(world: &mut World, doc: DspDoc, targets: DspGraphTargets) {
    let mut panel = world.remove_resource::<DspGraphPanel>().unwrap_or_default();
    panel.ui.path = doc.path.clone();
    panel.doc = Some(doc);
    panel.targets = targets;
    panel.last_compile = None;
    panel.last_error = None;
    world.insert_resource(panel);
}

/// Opens the DSP graph file at the project-relative `path` (`config/audio_graph.ron` when
/// `None`). A file that breaks a validation rule still opens, so it can be repaired; its issues
/// are in the compile.
///
/// # Errors
///
/// `dsp_no_project`, `dsp_bad_path`, `dsp_io_failed`, `dsp_graph_newer_format`,
/// `dsp_graph_parse_failed` (and the format's other read codes).
pub fn open_graph(world: &mut World, path: Option<&str>) -> Result<(), PanelError> {
    let root = root_of(world)?;
    let path = path.unwrap_or(DSP_GRAPH_PATH);
    let full = full_path(&root, path)?;
    let text = std::fs::read_to_string(&full).map_err(|e| {
        err(
            editor_codes::IO_FAILED,
            format!("{}: {e} (editor.dsp_new creates a new graph)", full.display()),
        )
    })?;
    let def = AudioGraphDef::parse_unchecked(&text).map_err(|e| err(e.code(), format!("{path}: {e}")))?;
    let targets = project_targets(&root);
    install_doc(
        world,
        DspDoc {
            path: path.to_owned(),
            original: Some(text),
            saved: Some(def.clone()),
            def,
        },
        targets,
    );
    Ok(())
}

/// Starts a new, empty document for the project-relative `path` (`config/audio_graph.ron` when
/// `None`). Nothing is written until [`save_graph`].
///
/// # Errors
///
/// `dsp_no_project`, `dsp_bad_path`, or `dsp_file_exists` when the file is already there.
pub fn new_graph(world: &mut World, path: Option<&str>) -> Result<(), PanelError> {
    let root = root_of(world)?;
    let path = path.unwrap_or(DSP_GRAPH_PATH);
    let full = full_path(&root, path)?;
    if full.exists() {
        return Err(err(
            editor_codes::FILE_EXISTS,
            format!("{path} already exists; open it with editor.dsp_open"),
        ));
    }
    let targets = project_targets(&root);
    install_doc(
        world,
        DspDoc {
            path: path.to_owned(),
            original: None,
            saved: None,
            def: AudioGraphDef::default(),
        },
        targets,
    );
    Ok(())
}

/// The open document's definition.
///
/// # Errors
///
/// `dsp_no_document`.
pub fn current_def(world: &World) -> Result<AudioGraphDef, PanelError> {
    world
        .get_resource::<DspGraphPanel>()
        .and_then(|p| p.doc.as_ref())
        .map(|d| d.def.clone())
        .ok_or_else(|| {
            err(
                editor_codes::NO_DOCUMENT,
                "no DSP graph is open; call editor.dsp_open or editor.dsp_new",
            )
        })
}

/// Applies `ops` to the open document as one undo entry, all or nothing. `Ok(false)` when they
/// changed nothing (no entry is pushed). Refreshes the compile against current project files.
///
/// # Errors
///
/// `dsp_no_document`, or the first op's [`apply_op`] error (the document is unchanged).
/// A compile failure is returned after applying the edit and recording its undo entry,
/// so it can still be undone; see [`compile_graph`] for those codes.
pub fn edit_graph(world: &mut World, ops: &[DspOp]) -> Result<bool, PanelError> {
    let label = if ops.len() > 1 {
        "edit"
    } else {
        ops.first().map_or("edit", DspOp::label)
    };
    edit_graph_labeled(world, label, ops)
}

/// Applies `ops` as one undo entry labeled `label`.
///
/// One op through [`edit_graph`] uses that op's own label. Several ops use `"edit"`. A pointer
/// cut passes `"cut wires"` so the stroke is one step even when it removes a single modulation.
///
/// # Errors
///
/// As [`edit_graph`].
pub fn edit_graph_labeled(world: &mut World, label: &'static str, ops: &[DspOp]) -> Result<bool, PanelError> {
    let before = current_def(world)?;
    let mut after = before.clone();
    for op in ops {
        apply_op(&mut after, op)?;
    }
    if after == before {
        refresh_or_clear(world)?;
        return Ok(false);
    }
    let key = match ops {
        [one] => one.key(),
        _ => None,
    };
    let mut command = DspEdit {
        before,
        after,
        key,
        label,
    };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
    if let Some(error) = world
        .get_resource::<DspGraphPanel>()
        .and_then(|panel| panel.last_error.clone())
    {
        return Err(error);
    }
    Ok(true)
}

/// Drops one `.audiopatch.ron` onto the open graph as a patch-parameter modulator.
///
/// The modulator reads the patch's first parameter. The asset name is the path under `assets/`
/// with the `.audiopatch.ron` suffix removed. One call is one undo step.
///
/// # Errors
///
/// `patch_unreadable` when the path is not a project file or the text does not parse.
/// `no_parameter` when the patch declares no parameter. Otherwise the errors of [`edit_graph`].
pub(crate) fn drop_patch(world: &mut World, path: &str) -> Result<bool, PanelError> {
    let root = root_of(world)?;
    let full = confined(&root, path, &[".audiopatch.ron"], PREFIX)
        .map_err(|error| err("patch_unreadable", error.message))?;
    let text = std::fs::read_to_string(&full)
        .map_err(|error| err("patch_unreadable", format!("{}: {error}", full.display())))?;
    let patch = AudioPatchDef::from_ron(&text).map_err(|error| err("patch_unreadable", error.to_string()))?;
    let parameter = patch
        .parameters
        .first()
        .map(|param| param.name.clone())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| err("no_parameter", "the audio patch declares no parameter"))?;
    let asset = patch_asset_name(path);
    let name = patch_modulator_name(&current_def(world)?, &asset)?;
    edit_graph(
        world,
        &[DspOp::AddModulator(ModulatorDef::new(
            name,
            ModulatorSource::PatchParam(PatchParamSourceDef {
                patch: asset,
                parameter,
            }),
        ))],
    )
}

/// `assets/audio/rover.audiopatch.ron` becomes `audio/rover`.
fn patch_asset_name(path: &str) -> String {
    let mut rel = path.replace('\\', "/");
    if let Some(rest) = rel.strip_prefix("assets/") {
        rel = rest.to_string();
    }
    let lower = rel.to_ascii_lowercase();
    if let Some(stripped) = lower.strip_suffix(".audiopatch.ron") {
        rel.chars().take(stripped.len()).collect()
    } else {
        rel
    }
}

/// `patch_<asset>` with a numeric suffix when that name is already a modulator.
fn patch_modulator_name(def: &AudioGraphDef, asset: &str) -> Result<String, PanelError> {
    let token: String = asset
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let base = format!("patch_{token}");
    let taken = |name: &str| def.modulators.iter().any(|modulator| modulator.name == name);
    if !taken(&base) {
        return Ok(base);
    }
    for n in 2..=MAX_MODULATORS {
        let candidate = format!("{base}_{n}");
        if !taken(&candidate) {
            return Ok(candidate);
        }
    }
    Err(err(
        codes::TOO_MANY_MODULATORS,
        format!("a document holds at most {MAX_MODULATORS} modulators"),
    ))
}

/// Replaces the open document with `after` as one undo entry. The file is not written.
pub(crate) fn replace_document(world: &mut World, after: AudioGraphDef) -> bool {
    let Ok(before) = current_def(world) else {
        return false;
    };
    if before == after {
        return false;
    }
    let mut command = DspEdit {
        before,
        after,
        key: Some("reload".to_owned()),
        label: "reload",
    };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
    true
}

/// Installs `def` as both the edited document and the saved baseline. No undo entry.
pub(crate) fn install_clean(world: &mut World, text: &str, def: AudioGraphDef) {
    if let Some(mut panel) = world.get_resource_mut::<DspGraphPanel>()
        && let Some(doc) = panel.doc.as_mut()
    {
        doc.def = def.clone();
        doc.saved = Some(def);
        doc.original = Some(text.to_owned());
    }
}

/// Marks the open document saved at `text` after a disk copy was taken into memory.
pub(crate) fn mark_saved_text(world: &mut World, text: &str, def: AudioGraphDef) {
    install_clean(world, text, def);
}

/// Reads the open graph file, at most 8 MiB. `None` when nothing is open or the read fails.
pub(crate) fn read_open_graph_bytes(world: &World) -> Option<Vec<u8>> {
    const CAP: u64 = 8 * 1024 * 1024;
    let panel = world.get_resource::<DspGraphPanel>()?;
    let doc = panel.doc.as_ref()?;
    let root = root_of(world).ok()?;
    let full = full_path(&root, &doc.path).ok()?;
    let meta = std::fs::metadata(&full).ok()?;
    if !meta.is_file() || meta.len() > CAP {
        return None;
    }
    std::fs::read(full).ok()
}

/// Validates the open document with the runtime's compile (every issue at once, the
/// modulation-loop check and the runtime hash) and reports what Write targets would write.
/// Writes nothing. The project's names are read again first.
///
/// # Errors
///
/// `dsp_no_document`, `dsp_no_project`, or `dsp_io_failed` when the canonical text cannot be
/// produced.
pub fn compile_graph(world: &mut World) -> Result<CompileView, PanelError> {
    let _span = tracing::info_span!("editor.dsp_compile").entered();
    let root = root_of(world)?;
    let targets = project_targets(&root);
    compile_with(world, targets)
}

/// Refreshes the compile after an edit, resolving names from the current project files.
/// Uses the same validation as explicit compile and save.
///
/// # Errors
///
/// As [`compile_graph`].
pub fn recompile(world: &mut World) -> Result<CompileView, PanelError> {
    compile_graph(world)
}

fn compile_with(world: &mut World, targets: DspGraphTargets) -> Result<CompileView, PanelError> {
    let mut panel = world.remove_resource::<DspGraphPanel>().unwrap_or_default();
    panel.targets = targets;
    let targets = &panel.targets;
    let result = (|| -> Result<CompileView, PanelError> {
        let doc = panel.doc.as_ref().ok_or_else(|| {
            err(
                editor_codes::NO_DOCUMENT,
                "no DSP graph is open; call editor.dsp_open or editor.dsp_new",
            )
        })?;
        let report = compile_document(&doc.def, targets);
        let bytes_to_write = if doc.dirty() {
            doc.def
                .to_ron()
                .map_err(|e| err(editor_codes::IO_FAILED, e.to_string()))?
                .len()
        } else {
            0
        };
        Ok(CompileView {
            report,
            bytes_to_write,
        })
    })();
    panel.compiles += 1;
    if let Ok(view) = &result {
        panel.last_compile = Some(view.clone());
        panel.last_error = None;
    } else {
        panel.last_compile = None;
    }
    world.insert_resource(panel);
    result
}

/// What [`save_graph`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveOutcome {
    /// Bytes written to the document's file (`None` when it was unchanged and left alone).
    pub written: Option<usize>,
    /// The project-relative path.
    pub path: String,
    /// The runtime hash of the saved document.
    pub graph_hash: String,
}

/// Why [`save_graph`] wrote nothing.
#[derive(Clone, Debug)]
pub enum SaveError {
    /// The document has issues; nothing was written. The first issue's code leads.
    Invalid(Vec<DspGraphIssue>),
    /// Any other failure.
    Panel(PanelError),
}

impl From<PanelError> for SaveError {
    fn from(e: PanelError) -> Self {
        Self::Panel(e)
    }
}

/// Write targets: compiles first and writes nothing when the compile has any issue; then writes
/// the document's file atomically with `AudioGraphDef::to_ron`, only when it changed (an unedited
/// file keeps its bytes).
///
/// # Errors
///
/// [`SaveError::Invalid`] with every issue, or a [`PanelError`] (`dsp_no_document`,
/// `dsp_no_project`, `dsp_bad_path`, `dsp_io_failed`).
pub fn save_graph(world: &mut World) -> Result<SaveOutcome, SaveError> {
    let view = compile_graph(world)?;
    if !view.report.ok() {
        return Err(SaveError::Invalid(view.report.issues));
    }
    let root = root_of(world)?;
    let mut panel = world.remove_resource::<DspGraphPanel>().unwrap_or_default();
    let result = (|| -> Result<SaveOutcome, PanelError> {
        let doc = panel.doc.as_mut().ok_or_else(|| {
            err(
                editor_codes::NO_DOCUMENT,
                "no DSP graph is open; call editor.dsp_open or editor.dsp_new",
            )
        })?;
        let written = if doc.dirty() {
            let text = doc
                .def
                .to_ron()
                .map_err(|e| err(editor_codes::IO_FAILED, e.to_string()))?;
            let full = full_path(&root, &doc.path)?;
            write_atomic(&full, &text, PREFIX)?;
            let bytes = text.len();
            doc.original = Some(text);
            doc.saved = Some(doc.def.clone());
            Some(bytes)
        } else {
            None
        };
        Ok(SaveOutcome {
            written,
            path: doc.path.clone(),
            graph_hash: view.report.graph_hash.clone(),
        })
    })();
    if result.is_ok() {
        panel.saves += 1;
        panel.last_compile = Some(CompileView {
            bytes_to_write: 0,
            ..view
        });
    }
    world.insert_resource(panel);
    result.map_err(SaveError::Panel)
}

/// The layout key of a modulator's canvas node.
#[must_use]
pub fn modulator_key(name: &str) -> String {
    format!("mod:{name}")
}

/// The target's kind name, as `editor.dsp_edit` takes it.
#[must_use]
pub fn target_kind(target: &DspTarget) -> &'static str {
    match target {
        DspTarget::BusVolume { .. } => "bus_volume",
        DspTarget::BusFilterCutoff { .. } => "bus_filter_cutoff",
        DspTarget::SendLevel { .. } => "send_level",
        DspTarget::PatchParameter { .. } => "patch_parameter",
    }
}
