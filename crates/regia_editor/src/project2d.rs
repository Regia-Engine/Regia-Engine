// SPDX-License-Identifier: MPL-2.0
//! The `[game2d]` table of the open project's `Regia.toml` (spec 86 § 15.3): the
//! `editor.project2d_get` and `editor.project2d_set` methods, the `is_2d` query, and the undo
//! entry of a write.
//!
//! A write splices the table's own lines into the manifest text and copies every other byte as it
//! was, so the comments, blank lines and order of the other tables survive (ADR-15289). The result
//! is parsed again before it is written: when any other table would read differently, or the
//! `[game2d]` table would not read as requested, nothing is written.

use std::path::{Path, PathBuf};

use regia_2d::{GAME2D_KEYS, Game2dConfig};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Map, Value, json};

use crate::viewport_agent::Handler;

/// Error code of a refused value: an unknown key, the wrong type, a zero resolution, a
/// `pixels_per_unit` ≤ 0, an empty or duplicate sort layer.
pub const BAD_PARAMS: &str = "game2d_bad_params";
/// Error code when no project is open or the project has no `Regia.toml`.
pub const NO_PROJECT: &str = "game2d_no_project";

/// Why a `[game2d]` read or write was refused. Nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Project2dError {
    /// A refused parameter ([`BAD_PARAMS`]).
    BadParams(String),
    /// No project or no manifest ([`NO_PROJECT`]).
    NoProject(String),
    /// The manifest could not be read, parsed or written.
    Failed(String),
}

impl Project2dError {
    /// The protocol error of this refusal.
    #[must_use]
    pub fn to_rpc(&self) -> RpcError {
        match self {
            Self::BadParams(message) => RpcError::new(
                INVALID_PARAMS,
                BAD_PARAMS,
                message.clone(),
                "editor.project2d_get lists the keys and their current values",
            ),
            Self::NoProject(message) => RpcError::new(
                INVALID_PARAMS,
                NO_PROJECT,
                message.clone(),
                "open a project that has a Regia.toml (editor.open_project)",
            ),
            Self::Failed(message) => RpcError::internal(message.clone()),
        }
    }
}

impl std::fmt::Display for Project2dError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadParams(m) | Self::NoProject(m) | Self::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Project2dError {}

/// The manifest of the project at `root`.
///
/// # Errors
///
/// [`Project2dError::NoProject`] when the project has no `Regia.toml`.
pub fn manifest_path(root: &Path) -> Result<PathBuf, Project2dError> {
    regia_core::brand::project_manifest(root).ok_or_else(|| {
        Project2dError::NoProject(format!(
            "{} has no {}",
            root.display(),
            regia_core::brand::MANIFEST_FILE
        ))
    })
}

/// The `[game2d]` table of a manifest's text (the default config when there is none).
fn config_of(text: &str) -> Result<Game2dConfig, Project2dError> {
    match Game2dConfig::from_manifest(text) {
        Ok(Some((config, _refused))) => Ok(config),
        Ok(None) => Ok(Game2dConfig::default()),
        Err(e) => Err(Project2dError::Failed(format!("Regia.toml: {e}"))),
    }
}

/// The `[game2d]` table of the project at `root`.
///
/// # Errors
///
/// No manifest, or one that cannot be read or parsed.
pub fn read_game2d(root: &Path) -> Result<Game2dConfig, Project2dError> {
    let path = manifest_path(root)?;
    let text = std::fs::read_to_string(&path)
        .map_err(|e| Project2dError::Failed(format!("{}: {e}", path.display())))?;
    config_of(&text)
}

/// Whether the project at `root` is a 2D project: its `Regia.toml` has a `[game2d]` table. Reads
/// the manifest on every call; per-frame callers use [`is_2d_project`].
#[must_use]
pub fn is_2d(root: &Path) -> bool {
    read_game2d(root).is_ok_and(|config| config.present)
}

/// [`is_2d`] of the open project, cached until the editor rewrites `Regia.toml` or another project
/// opens. `false` without an open project.
#[must_use]
pub fn is_2d_project(world: &mut World) -> bool {
    let Some(root) = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
    else {
        return false;
    };
    let revision = crate::closure_settings::manifest_revision();
    if let Some(cache) = world.get_resource::<Project2dCache>()
        && cache.root == root
        && cache.revision == revision
    {
        return cache.is_2d;
    }
    let is_2d = is_2d(&root);
    world.insert_resource(Project2dCache {
        root,
        revision,
        is_2d,
    });
    is_2d
}

/// [`is_2d_project`]'s cached answer.
#[derive(Resource, Debug, Clone)]
struct Project2dCache {
    root: PathBuf,
    revision: u64,
    is_2d: bool,
}

// ---------------------------------------------------------------------------------------------
// The splice.
// ---------------------------------------------------------------------------------------------

/// What one manifest line is, read with the TOML string and bracket state of the lines before it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LineKind {
    Blank,
    Comment,
    /// A `[table]` or `[[array]]` header; the name with the spaces around its dots removed.
    Header {
        name: String,
        array: bool,
    },
    /// The first line of a `key = value` pair; `comment` is the byte offset of a trailing `#`.
    Key {
        key: String,
        comment: Option<usize>,
    },
    /// A later line of a value that spans lines (an array, inline table or multi-line string).
    Continuation,
}

#[derive(Debug, Clone)]
struct Line<'a> {
    /// The line without its terminator.
    body: &'a str,
    /// The terminator (`"\n"`, `"\r\n"` or `""` on a last line without one).
    end: &'a str,
    kind: LineKind,
}

/// Tracks multi-line strings and bracket depth across lines.
#[derive(Debug, Default)]
struct Scanner {
    /// The delimiter of the multi-line string the scan is inside.
    multiline: Option<u8>,
    depth: i32,
}

impl Scanner {
    fn clean(&self) -> bool {
        self.multiline.is_none() && self.depth <= 0
    }

    /// Scans one line; returns the byte offset of a comment that starts on it. Bytes compare as
    /// ASCII: no byte of a multi-byte UTF-8 sequence equals a TOML delimiter.
    fn scan(&mut self, line: &str) -> Option<usize> {
        let b = line.as_bytes();
        let mut i = 0;
        let mut comment = None;
        while i < b.len() {
            if let Some(q) = self.multiline {
                if b[i..].starts_with(&[q, q, q]) {
                    // Up to two quotes may sit against the closing delimiter.
                    let mut end = i + 3;
                    while end < b.len() && end < i + 5 && b[end] == q {
                        end += 1;
                    }
                    self.multiline = None;
                    i = end;
                } else if q == b'"' && b[i] == b'\\' {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            match b[i] {
                b'#' => {
                    comment = Some(i);
                    break;
                }
                q @ (b'"' | b'\'') => {
                    if b[i..].starts_with(&[q, q, q]) {
                        self.multiline = Some(q);
                        i += 3;
                        continue;
                    }
                    i += 1;
                    while i < b.len() && b[i] != q {
                        if q == b'"' && b[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                    i += 1;
                }
                b'[' | b'{' => {
                    self.depth += 1;
                    i += 1;
                }
                b']' | b'}' => {
                    self.depth -= 1;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        self.depth = self.depth.max(0);
        comment
    }
}

/// Strips one pair of matching quotes.
fn unquote(name: &str) -> &str {
    let name = name.trim();
    for q in ['"', '\''] {
        if let Some(inner) = name.strip_prefix(q).and_then(|n| n.strip_suffix(q)) {
            return inner;
        }
    }
    name
}

fn dotted_name(name: &str) -> String {
    name.split('.').map(unquote).collect::<Vec<_>>().join(".")
}

fn classify(text: &str) -> Vec<Line<'_>> {
    let mut scanner = Scanner::default();
    let mut lines = Vec::new();
    for raw in text.split_inclusive('\n') {
        let body = raw.trim_end_matches(['\n', '\r']);
        let end = &raw[body.len()..];
        let kind = if !scanner.clean() {
            scanner.scan(body);
            LineKind::Continuation
        } else {
            let trimmed = body.trim_start();
            if trimmed.is_empty() {
                LineKind::Blank
            } else if trimmed.starts_with('#') {
                LineKind::Comment
            } else if let Some(rest) = trimmed.strip_prefix('[') {
                let array = rest.starts_with('[');
                let inner = rest.trim_start_matches('[');
                let name = inner.split(']').next().unwrap_or_default();
                LineKind::Header {
                    name: dotted_name(name),
                    array,
                }
            } else {
                let comment = scanner.scan(body);
                let key = body.split('=').next().unwrap_or_default();
                LineKind::Key {
                    key: dotted_name(key),
                    comment,
                }
            }
        };
        lines.push(Line { body, end, kind });
    }
    lines
}

/// `key = value` with `value` in TOML syntax.
fn key_line(key: &str, value: &toml::Value) -> String {
    format!("{key} = {value}")
}

/// One key edit: the new value, or `None` to remove the key.
type KeyEdit = (&'static str, Option<toml::Value>);

/// The manifest text with the `[game2d]` table edited: `edits` set or remove keys (creating the
/// table when it is absent), or `remove` deletes the table. Lines outside the table are copied as
/// they are.
fn splice(text: &str, edits: &[KeyEdit], remove: bool) -> Result<String, Project2dError> {
    let lines = classify(text);
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let header = lines
        .iter()
        .position(|l| matches!(&l.kind, LineKind::Header { name, array: false } if name == "game2d"));
    // Keys before the first header belong to the root table, where `game2d.x = ..` or
    // `game2d = { .. }` would define the table without a header.
    let root_end = lines
        .iter()
        .position(|l| matches!(l.kind, LineKind::Header { .. }))
        .unwrap_or(lines.len());
    let nested = lines.iter().enumerate().any(|(i, l)| match &l.kind {
        LineKind::Header { name, array } => name.starts_with("game2d.") || (*array && name == "game2d"),
        LineKind::Key { key, .. } => i < root_end && (key == "game2d" || key.starts_with("game2d.")),
        _ => false,
    });
    let Some(h) = header else {
        if nested {
            return Err(Project2dError::BadParams(
                "`game2d` is written inline, with dotted keys or as an array; rewrite it as a [game2d] table to edit it here".into(),
            ));
        }
        if remove {
            return Ok(text.to_owned());
        }
        let mut out = text.to_owned();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(nl);
        }
        if !out.trim().is_empty() && !out.ends_with(&format!("{nl}{nl}")) {
            out.push_str(nl);
        }
        out.push_str("[game2d]");
        out.push_str(nl);
        for (key, value) in edits {
            if let Some(value) = value {
                out.push_str(&key_line(key, value));
                out.push_str(nl);
            }
        }
        return Ok(out);
    };
    // A `[game2d.sub]` table or a `game2d.x` dotted key elsewhere would be lost by the splice.
    let in_table_nested = lines.iter().enumerate().any(|(i, l)| {
        i != h
            && (matches!(&l.kind, LineKind::Header { name, .. } if name == "game2d" || name.starts_with("game2d.")))
    });
    if in_table_nested {
        return Err(Project2dError::BadParams(
            "Regia.toml has [game2d.*] sub-tables; edit them by hand".into(),
        ));
    }
    let end = lines[h + 1..]
        .iter()
        .position(|l| matches!(l.kind, LineKind::Header { .. }))
        .map_or(lines.len(), |p| h + 1 + p);
    let tail = lines[h + 1..end]
        .iter()
        .rev()
        .take_while(|l| matches!(l.kind, LineKind::Blank | LineKind::Comment))
        .count();
    let content_end = end - tail;
    let whole = |l: &Line<'_>| format!("{}{}", l.body, l.end);
    let mut out = String::with_capacity(text.len() + 64);
    for line in &lines[..h] {
        out.push_str(&whole(line));
    }
    if remove {
        if end == lines.len() && lines[content_end..end].iter().all(|l| l.kind == LineKind::Blank) {
            // The table closes the file: drop the blank lines that separated it as well.
            let kept = out.trim_end_matches(['\n', '\r']).len();
            out.truncate(kept);
            if !out.is_empty() {
                out.push_str(nl);
            }
            return Ok(out);
        }
        // Blank lines on both sides of the removed table collapse to the ones before it.
        let mut rest = content_end;
        if out.ends_with("\n\n") || out.ends_with("\n\r\n") {
            while rest < end && lines[rest].kind == LineKind::Blank {
                rest += 1;
            }
        }
        for line in &lines[rest..] {
            out.push_str(&whole(line));
        }
        return Ok(out);
    }
    out.push_str(&whole(&lines[h]));
    let mut done = vec![false; edits.len()];
    let mut i = h + 1;
    while i < content_end {
        let line = &lines[i];
        let mut last = i;
        while last + 1 < content_end && lines[last + 1].kind == LineKind::Continuation {
            last += 1;
        }
        let edit = match &line.kind {
            LineKind::Key { key, .. } => edits.iter().position(|(k, _)| k == key),
            _ => None,
        };
        match edit {
            Some(e) => {
                done[e] = true;
                if let (_, Some(value)) = &edits[e] {
                    let indent = &line.body[..line.body.len() - line.body.trim_start().len()];
                    out.push_str(indent);
                    out.push_str(&key_line(edits[e].0, value));
                    if let LineKind::Key {
                        comment: Some(at), ..
                    } = line.kind
                        && last == i
                    {
                        out.push(' ');
                        out.push_str(&line.body[at..]);
                    }
                    out.push_str(if lines[last].end.is_empty() {
                        nl
                    } else {
                        lines[last].end
                    });
                }
            }
            None => {
                for l in &lines[i..=last] {
                    out.push_str(&whole(l));
                }
            }
        }
        i = last + 1;
    }
    for ((key, value), done) in edits.iter().zip(done) {
        if let (false, Some(value)) = (done, value) {
            if !out.ends_with('\n') {
                out.push_str(nl);
            }
            out.push_str(&key_line(key, value));
            out.push_str(nl);
        }
    }
    for line in &lines[content_end..] {
        out.push_str(&whole(line));
    }
    Ok(out)
}

/// A JSON parameter value as TOML.
fn toml_of(key: &str, value: &Value) -> Result<toml::Value, Project2dError> {
    let wrong = || Project2dError::BadParams(format!("{key}: the wrong type"));
    Ok(match value {
        Value::Bool(b) => toml::Value::Boolean(*b),
        Value::String(s) => toml::Value::String(s.clone()),
        Value::Number(n) => match n.as_i64() {
            Some(i) => toml::Value::Integer(i),
            None => toml::Value::Float(n.as_f64().ok_or_else(wrong)?),
        },
        Value::Array(items) => toml::Value::Array(
            items
                .iter()
                .map(|item| toml_of(key, item))
                .collect::<Result<_, _>>()?,
        ),
        Value::Null | Value::Object(_) => return Err(wrong()),
    })
}

/// Validated key edits from `editor.project2d_set` parameters, in the table's key order: a value
/// sets the key, `null` removes it (back to its default).
///
/// # Errors
///
/// [`Project2dError::BadParams`] for an unknown key or a refused value.
pub(crate) fn key_edits(changes: &Map<String, Value>) -> Result<Vec<KeyEdit>, Project2dError> {
    if let Some(unknown) = changes.keys().find(|k| !GAME2D_KEYS.contains(&k.as_str())) {
        return Err(Project2dError::BadParams(format!(
            "unknown [game2d] key {unknown:?} (keys: {})",
            GAME2D_KEYS.join(", ")
        )));
    }
    let mut edits = Vec::new();
    for key in GAME2D_KEYS {
        let Some(value) = changes.get(key) else {
            continue;
        };
        if value.is_null() {
            edits.push((key, None));
            continue;
        }
        let value = toml_of(key, value)?;
        let mut scratch = Game2dConfig::default();
        scratch
            .set_key(key, &value)
            .map_err(|e| Project2dError::BadParams(e.to_string()))?;
        edits.push((key, Some(value)));
    }
    Ok(edits)
}

/// The written result of [`write_game2d`].
#[derive(Debug)]
pub struct Project2dWrite {
    /// The table as written (the default config after a removal).
    pub config: Game2dConfig,
    /// The undo entry, when the manifest changed (`None`: the text was already as requested).
    pub edit: Option<Game2dEdit>,
}

/// Edits the `[game2d]` table of the project at `root` and writes the manifest: `changes` set
/// keys (`null` removes one), `remove` deletes the table. An empty `changes` on a project without
/// the table adds an empty `[game2d]` table, which makes it a 2D project.
///
/// # Errors
///
/// [`Project2dError::BadParams`] for a refused key, or `remove` with keys;
/// [`Project2dError::NoProject`] without a manifest; [`Project2dError::Failed`] when the manifest
/// cannot be read, parsed or written, or the splice would change another table.
pub fn write_game2d(
    root: &Path,
    changes: &Map<String, Value>,
    remove: bool,
) -> Result<Project2dWrite, Project2dError> {
    if remove && !changes.is_empty() {
        return Err(Project2dError::BadParams(
            "remove:true takes no other keys".into(),
        ));
    }
    let edits = key_edits(changes)?;
    let path = manifest_path(root)?;
    let before = std::fs::read_to_string(&path)
        .map_err(|e| Project2dError::Failed(format!("{}: {e}", path.display())))?;
    let mut old: toml::Table = toml::from_str(&before)
        .map_err(|e| Project2dError::Failed(format!("Regia.toml does not parse: {e}")))?;
    let after = splice(&before, &edits, remove)?;
    let mut new: toml::Table = toml::from_str(&after).map_err(|e| {
        Project2dError::Failed(format!(
            "the edited Regia.toml would not parse ({e}); nothing was written"
        ))
    })?;
    // What the table must read as after the edit.
    let expected = (!remove).then(|| {
        let mut table = match old.get("game2d") {
            Some(toml::Value::Table(t)) => t.clone(),
            _ => toml::Table::new(),
        };
        for (key, value) in &edits {
            match value {
                Some(value) => {
                    table.insert((*key).to_owned(), value.clone());
                }
                None => {
                    table.remove(*key);
                }
            }
        }
        table
    });
    let written = match new.remove("game2d") {
        Some(toml::Value::Table(t)) => Some(t),
        _ => None,
    };
    old.remove("game2d");
    if old != new || written != expected {
        return Err(Project2dError::Failed(
            "the edit would change Regia.toml outside the [game2d] keys it names; nothing was written".into(),
        ));
    }
    let config = config_of(&after)?;
    if after == before {
        return Ok(Project2dWrite { config, edit: None });
    }
    crate::level_io::write_atomic(&path, after.as_bytes())
        .map_err(|e| Project2dError::Failed(format!("{}: {e}", path.display())))?;
    crate::closure_settings::notify_manifest_write();
    Ok(Project2dWrite {
        config,
        edit: Some(Game2dEdit { path, before, after }),
    })
}

// ---------------------------------------------------------------------------------------------
// Undo.
// ---------------------------------------------------------------------------------------------

/// The undo entry of one `[game2d]` write: the manifest's exact text before and after. Applying
/// writes `after`; reverting writes `before`.
#[derive(Debug, Clone)]
pub struct Game2dEdit {
    path: PathBuf,
    before: String,
    after: String,
}

impl Game2dEdit {
    /// The manifest the entry rewrites.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, text: &str) {
        match crate::level_io::write_atomic(&self.path, text.as_bytes()) {
            Ok(()) => crate::closure_settings::notify_manifest_write(),
            Err(e) => tracing::warn!(target: "regia_editor", "{}: {e}", self.path.display()),
        }
    }
}

impl crate::command::EditorCommand for Game2dEdit {
    fn apply(&mut self, _world: &mut World) {
        self.write(&self.after);
    }
    fn revert(&mut self, _world: &mut World) {
        self.write(&self.before);
    }
    fn merge(&mut self, _next: &dyn crate::command::EditorCommand) -> bool {
        false
    }
    fn changes_level_state(&self) -> bool {
        // The manifest is not part of the level: the entry must not mark a saved level dirty.
        false
    }
    fn touched(&self) -> Vec<crate::command::CommandTouch> {
        vec![crate::command::CommandTouch::asset(
            regia_core::brand::MANIFEST_FILE,
            Some("game2d".into()),
        )]
    }
    fn description(&self) -> String {
        "Edit 2D project settings".to_owned()
    }
}

/// Pushes a `[game2d]` write's undo entry on the editor's undo stack as one step.
pub fn push_game2d_undo(world: &mut World, command: Game2dEdit) {
    let mut stack = world.get_resource_or_insert_with(crate::command::UndoStack::default);
    stack.seal();
    stack.push(Box::new(command));
    stack.seal();
}

// ---------------------------------------------------------------------------------------------
// Agent methods.
// ---------------------------------------------------------------------------------------------

fn open_root(world: &World) -> Result<PathBuf, Project2dError> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .ok_or_else(|| Project2dError::NoProject("no project is open".into()))
}

/// Every key with its effective value, as `game2d.get` reports it. The editor has no game window:
/// window-relative defaults use [`regia_2d::DEFAULT_VIEW_WIDTH_PX`].
fn resolved_json(world: &mut World, config: &Game2dConfig) -> Value {
    let tile = regia_2d::active_tile_size(world);
    serde_json::to_value(config.resolved(tile, regia_2d::DEFAULT_VIEW_WIDTH_PX)).unwrap_or(Value::Null)
}

fn manifest_label(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn project2d_get(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let root = open_root(world).map_err(|e| e.to_rpc())?;
    let path = manifest_path(&root).map_err(|e| e.to_rpc())?;
    let config = read_game2d(&root).map_err(|e| e.to_rpc())?;
    Ok(json!({
        "is_2d": config.present,
        "config": resolved_json(world, &config),
        "path": manifest_label(&root, &path),
    }))
}

fn project2d_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = open_root(world).map_err(|e| e.to_rpc())?;
    let mut changes = match params {
        Value::Object(map) => map.clone(),
        Value::Null => Map::new(),
        _ => {
            return Err(Project2dError::BadParams("params must be an object".into()).to_rpc());
        }
    };
    let remove = match changes.remove("remove") {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => {
            return Err(Project2dError::BadParams("remove: the wrong type".into()).to_rpc());
        }
    };
    let write = write_game2d(&root, &changes, remove).map_err(|e| e.to_rpc())?;
    let written = write.edit.is_some();
    if let Some(edit) = write.edit {
        push_game2d_undo(world, edit);
    }
    Ok(json!({
        "config": resolved_json(world, &write.config),
        "written": written,
    }))
}

const SET_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "remove",
        kind: "boolean",
        required: false,
        description: "Delete the [game2d] table (the project stops being a 2D project). Takes no other key.",
    },
    ParamSchema {
        name: "virtual_resolution",
        kind: "array",
        required: false,
        description: "[width, height] pixel-perfect target in whole pixels (both ≥ 1); null removes it (window resolution).",
    },
    ParamSchema {
        name: "pixels_per_unit",
        kind: "number",
        required: false,
        description: "Source pixels per world unit (> 0).",
    },
    ParamSchema {
        name: "pixel_art",
        kind: "boolean",
        required: false,
        description: "Pixel-art mode; null derives it (true when virtual_resolution is set).",
    },
    ParamSchema {
        name: "filter",
        kind: "string",
        required: false,
        description: "nearest | linear; null derives it (nearest when pixel_art).",
    },
    ParamSchema {
        name: "scale_mode",
        kind: "string",
        required: false,
        description: "integer | fractional scaling of the virtual target.",
    },
    ParamSchema {
        name: "smooth_scroll",
        kind: "boolean",
        required: false,
        description: "Sub-pixel camera offset at blit time.",
    },
    ParamSchema {
        name: "snap_sprites",
        kind: "boolean",
        required: false,
        description: "Snap sprites to whole virtual pixels; null follows pixel_art.",
    },
    ParamSchema {
        name: "clear_color",
        kind: "array",
        required: false,
        description: "[r, g, b, a] clear color of the 2D target.",
    },
    ParamSchema {
        name: "sort_layers",
        kind: "array",
        required: false,
        description: "Sort layer names, back to front: at least one, none empty, no duplicates.",
    },
    ParamSchema {
        name: "grid",
        kind: "array",
        required: false,
        description: "[x, y] snap grid (> 0); null uses the active tile map's tile size, else [16, 16].",
    },
    ParamSchema {
        name: "gravity",
        kind: "array",
        required: false,
        description: "[x, y] 2D gravity; null derives [0, -9.81 * pixels_per_unit].",
    },
    ParamSchema {
        name: "audio_range",
        kind: "number",
        required: false,
        description: "Distance (world units, > 0) at which 2D sounds fall silent; null derives half the view width.",
    },
    ParamSchema {
        name: "lighting",
        kind: "boolean",
        required: false,
        description: "Turn on the 2D light pass.",
    },
    ParamSchema {
        name: "light_bands",
        kind: "integer",
        required: false,
        description: "Light posterization steps (0 = smooth).",
    },
    ParamSchema {
        name: "ui_resolution",
        kind: "string",
        required: false,
        description: "window | virtual: where UI draws.",
    },
];

/// The 2D project settings agent methods.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.project2d_get",
                tool: "project2d_get",
                description: "Whether the open project is a 2D project (its Regia.toml has a [game2d] table) and every [game2d] key with its effective value, derived defaults filled in. Window-relative defaults use a 1280-pixel view.",
                params: &[],
                result: "{ is_2d, config: { virtual_resolution, pixels_per_unit, pixel_art, filter, scale_mode, smooth_scroll, snap_sprites, clear_color, sort_layers, grid, gravity, audio_range, lighting, light_bands, ui_resolution }, path }",
                mutating: false,
                permission: Permission::Read,
            },
            project2d_get as Handler,
        ),
        (
            MethodSchema {
                name: "editor.project2d_set",
                tool: "project2d_set",
                description: "Edit the [game2d] table of the open project's Regia.toml: any subset of keys (null removes a key back to its default; no keys on a project without the table adds an empty one), or remove:true to delete the table. Every other table keeps its bytes, comments and order. One undo step; nothing is written when a value is refused.",
                params: SET_PARAMS,
                result: "{ config: { ...every key with its effective value }, written }",
                mutating: true,
                permission: Permission::EditScene,
            },
            project2d_set as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "# Demo project\n[project]\nname = \"demo\" # shown in the launcher\nid = \"com.example.demo\"\n\n\
        [game2d]\n  # pixel art at 320x180\n  virtual_resolution = [320, 180]\npixels_per_unit = 16 # source pixels\n\
        sort_layers = [\n  \"bg\",\n  \"world\", # comment in an array\n]\n\n# Packaging follows.\n\
        [package]\ntext = \"\"\"\n[game2d]\nnot = \"a table\"\n\"\"\"\n";

    fn edit(text: &str, changes: Value, remove: bool) -> String {
        let Value::Object(map) = changes else {
            panic!("an object");
        };
        let edits = key_edits(&map).expect("valid");
        splice(text, &edits, remove).expect("spliced")
    }

    fn outside(text: &str) -> (String, String) {
        let start = text.find("\n[game2d]\n").expect("header") + 1;
        let end = text.find("# Packaging follows.").expect("next table");
        (text[..start].to_owned(), text[end..].to_owned())
    }

    #[test]
    fn splice_replaces_inserts_and_removes_keys_inside_the_table_only() {
        let after = edit(
            MANIFEST,
            json!({"pixels_per_unit": 32, "sort_layers": ["bg"], "lighting": true, "virtual_resolution": null}),
            false,
        );
        assert_eq!(outside(&after), outside(MANIFEST), "other tables byte for byte");
        assert!(
            after.contains("pixels_per_unit = 32 # source pixels\n"),
            "{after}"
        );
        assert!(
            after.contains("sort_layers = [\"bg\"]\nlighting = true\n"),
            "{after}"
        );
        assert!(!after.contains("virtual_resolution"), "{after}");
        assert!(
            after.contains("  # pixel art at 320x180\n"),
            "comments in the table stay"
        );
        let (config, _) = Game2dConfig::from_manifest(&after)
            .expect("parses")
            .expect("table");
        assert_eq!(config.pixels_per_unit, 32.0);
        assert!(config.lighting);
        assert_eq!(config.sort_layers, ["bg".to_owned()]);
    }

    #[test]
    fn splice_adds_and_removes_the_table() {
        let plain = "[project]\nname = \"demo\"\n";
        let added = edit(plain, json!({"pixels_per_unit": 8}), false);
        assert_eq!(
            added,
            "[project]\nname = \"demo\"\n\n[game2d]\npixels_per_unit = 8\n"
        );
        assert_eq!(edit(&added, json!({}), true), plain);
        let removed = edit(MANIFEST, json!({}), true);
        assert!(!removed.contains("virtual_resolution"));
        assert!(removed.starts_with("# Demo project\n[project]\nname = \"demo\" # shown in the launcher\nid = \"com.example.demo\"\n\n# Packaging follows.\n"), "{removed}");
        assert!(removed.ends_with("[package]\ntext = \"\"\"\n[game2d]\nnot = \"a table\"\n\"\"\"\n"));
        assert_eq!(edit(plain, json!({}), true), plain, "nothing to remove");
    }

    #[test]
    fn splice_refuses_inline_and_dotted_tables() {
        for text in [
            "game2d = { pixels_per_unit = 4 }\n",
            "game2d.pixels_per_unit = 4\n",
        ] {
            let err = splice(text, &[("lighting", Some(toml::Value::Boolean(true)))], false);
            assert!(
                matches!(err, Err(Project2dError::BadParams(_))),
                "{text}: {err:?}"
            );
        }
    }

    #[test]
    fn key_edits_refuse_bad_values() {
        for bad in [
            json!({"virtual_resolution": [0, 180]}),
            json!({"pixels_per_unit": 0}),
            json!({"pixels_per_unit": -1.5}),
            json!({"sort_layers": ["a", ""]}),
            json!({"sort_layers": ["a", "a"]}),
            json!({"lighting": "yes"}),
            json!({"clear_color": {"r": 1}}),
            json!({"no_such_key": 1}),
        ] {
            let Value::Object(map) = bad.clone() else { panic!() };
            assert!(
                matches!(key_edits(&map), Err(Project2dError::BadParams(_))),
                "{bad}"
            );
        }
    }

    fn world_at(root: &Path) -> World {
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
        world.insert_resource(crate::command::UndoStack::default());
        crate::agent_ext::install(&mut world);
        world
    }

    fn try_call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
        let extension = world.resource::<regia_agent::extension::AgentExtension>().clone();
        let (_, handler) = extension.method(name).expect("registered method");
        handler(world, &params)
    }

    fn call(world: &mut World, name: &str, params: Value) -> Value {
        try_call(world, name, params).expect("method succeeds")
    }

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref().and_then(|data| data["code"].as_str())
    }

    fn depth(world: &World) -> usize {
        world.resource::<crate::command::UndoStack>().undo_depth()
    }

    fn project(tag: &str, manifest: &str) -> (PathBuf, PathBuf) {
        let root = regia_test_utils::unique_temp_dir(tag);
        std::fs::create_dir_all(&root).expect("root");
        let path = root.join(regia_core::brand::MANIFEST_FILE);
        std::fs::write(&path, manifest).expect("manifest");
        (root, path)
    }

    const PLAIN: &str = "# Demo project\r\n[project]\r\nname = \"demo\" # launcher name\r\n\r\n[package]\r\nicon = 'icon.png'\r\n";

    #[test]
    fn project2d_set_keeps_other_tables_byte_for_byte_in_one_undo_step() {
        let (root, path) = project("project2d-set", PLAIN);
        let mut world = world_at(&root);
        let get = call(&mut world, "editor.project2d_get", json!({}));
        assert_eq!(get["is_2d"], false);
        assert_eq!(get["path"], "Regia.toml");
        assert_eq!(get["config"]["pixels_per_unit"], 1.0);

        let set = call(
            &mut world,
            "editor.project2d_set",
            json!({"virtual_resolution": [320, 180], "pixels_per_unit": 16, "sort_layers": ["bg", "world"]}),
        );
        assert_eq!(set["written"], true);
        assert_eq!(set["config"]["pixel_art"], true);
        assert_eq!(
            set["config"]["audio_range"], 10.0,
            "160 px half width at 16 px per unit"
        );
        assert_eq!(depth(&world), 1, "one undo entry");
        let added = std::fs::read_to_string(&path).expect("read");
        assert_eq!(
            added,
            format!(
                "{PLAIN}\r\n[game2d]\r\nvirtual_resolution = [320, 180]\r\npixels_per_unit = 16\r\nsort_layers = [\"bg\", \"world\"]\r\n"
            ),
            "the other tables keep their bytes, line endings and comments"
        );
        assert!(is_2d(&root));
        assert!(is_2d_project(&mut world));

        let edited = call(
            &mut world,
            "editor.project2d_set",
            json!({"pixels_per_unit": 8, "virtual_resolution": null, "lighting": true}),
        );
        assert_eq!(edited["written"], true);
        assert_eq!(
            edited["config"]["pixel_art"], false,
            "derived again without a virtual size"
        );
        assert_eq!(depth(&world), 2);
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.starts_with(PLAIN), "{text:?}");

        let same = call(&mut world, "editor.project2d_set", json!({"pixels_per_unit": 8}));
        assert_eq!(same["written"], false, "an unchanged value writes nothing");
        assert_eq!(depth(&world), 2);

        assert!(crate::command::undo_world(&mut world));
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            added,
            "undo restores the file"
        );
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(std::fs::read_to_string(&path).expect("read"), PLAIN);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn project2d_set_remove_deletes_the_table_and_undo_brings_it_back() {
        let (root, path) = project("project2d-remove", MANIFEST);
        let mut world = world_at(&root);
        assert_eq!(call(&mut world, "editor.project2d_get", json!({}))["is_2d"], true);
        let removed = call(&mut world, "editor.project2d_set", json!({"remove": true}));
        assert_eq!(removed["written"], true);
        assert_eq!(removed["config"]["pixels_per_unit"], 1.0, "the defaults");
        assert_eq!(depth(&world), 1);
        let get = call(&mut world, "editor.project2d_get", json!({}));
        assert_eq!(get["is_2d"], false);
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("[package]\ntext = \"\"\"\n[game2d]\n"),
            "a string that looks like the table stays"
        );
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(std::fs::read_to_string(&path).expect("read"), MANIFEST);
        let again = call(&mut world, "editor.project2d_set", json!({"remove": true}));
        let none = call(&mut world, "editor.project2d_set", json!({"remove": true}));
        assert_eq!(
            (again["written"].clone(), none["written"].clone()),
            (json!(true), json!(false))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn project2d_errors_have_their_codes_and_write_nothing() {
        let (root, path) = project("project2d-errors", MANIFEST);
        let mut world = world_at(&root);
        for params in [
            json!({"virtual_resolution": [0, 180]}),
            json!({"pixels_per_unit": 0}),
            json!({"sort_layers": []}),
            json!({"sort_layers": ["bg", " "]}),
            json!({"sort_layers": ["bg", "bg"]}),
            json!({"filter": 3}),
            json!({"lighting": "on"}),
            json!({"remove": true, "lighting": true}),
            json!({"remove": "yes"}),
            json!({"bogus": 1}),
            json!([1, 2]),
        ] {
            let error = try_call(&mut world, "editor.project2d_set", params.clone()).expect_err("refused");
            assert_eq!(code(&error), Some(BAD_PARAMS), "{params}");
        }
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            MANIFEST,
            "nothing written"
        );
        assert_eq!(depth(&world), 0);

        let (bare, _) = project("project2d-no-manifest", "");
        std::fs::remove_file(bare.join(regia_core::brand::MANIFEST_FILE)).expect("remove");
        let mut no_manifest = world_at(&bare);
        for method in ["editor.project2d_get", "editor.project2d_set"] {
            let error = try_call(&mut no_manifest, method, json!({})).expect_err("no manifest");
            assert_eq!(code(&error), Some(NO_PROJECT), "{method}");
        }
        assert!(!is_2d(&bare));
        assert!(!is_2d_project(&mut no_manifest));

        let mut closed = World::new();
        crate::agent_ext::install(&mut closed);
        let error = try_call(&mut closed, "editor.project2d_get", json!({})).expect_err("no project");
        assert_eq!(code(&error), Some(NO_PROJECT));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&bare);
    }
}
