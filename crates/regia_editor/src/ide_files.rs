// SPDX-License-Identifier: MPL-2.0
//! IDE hand-off (ADR-13414, `book/agents/ide-files.md`): writes the workspace and debug-launch
//! files of the common desktop IDEs into the open project, so the IDE builds the game and starts
//! it under its debugger in one step, or attaches to a running one.
//!
//! The game target is the project's binary: the `[[bin]]` (else the package) of the root
//! `Cargo.toml`'s `[package]`, else of `launcher/Cargo.toml` — the package the editor's launch
//! builds. Three IDE families:
//!
//! - `vscode` (Visual Studio Code and editors that read its `.vscode` folder):
//!   `.vscode/launch.json` gets a build-and-debug entry and an attach entry for the CodeLLDB
//!   debugger, plus a Visual Studio debugger entry on Windows hosts; `.vscode/tasks.json` gets the
//!   cargo build task that entry runs first; `.vscode/extensions.json` recommends the Rust and
//!   debugger extensions.
//! - `zed`: `.zed/debug.json` gets a build-and-debug scenario.
//! - `jetbrains` (IDEs with the Rust plugin): `.run/regia-<binary>.run.xml`, a cargo run
//!   configuration that the IDE's Debug button starts under its debugger.
//!
//! JSON files are merged: entries this module owns are found by their `name` (or `label`) and
//! replaced, everything else in the file is kept as it was. A file with comments is left alone
//! unless `overwrite` is given (the merged file is written without its comments); a file that is
//! not JSON is left alone unless `overwrite` is given (then replaced). A file whose merged text is
//! what it already holds is not written. Writes are atomic. None of this is a document edit: it
//! never goes on the undo stack.

use std::path::{Path, PathBuf};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Map, Value, json};

use crate::viewport_agent::Handler;

/// The IDE families, in the order files are written.
pub const IDES: &[&str] = &["vscode", "zed", "jetbrains"];

/// Error reasons of `editor.ide_files`.
pub mod codes {
    /// No project is open.
    pub const NO_PROJECT: &str = "no_project";
    /// Neither the root nor `launcher/Cargo.toml` names a game package.
    pub const NO_GAME: &str = "ide_files_no_game";
    /// An `ides` entry is not one of [`super::IDES`].
    pub const UNKNOWN_IDE: &str = "ide_files_unknown_ide";
    /// A file could not be written.
    pub const WRITE_FAILED: &str = "ide_files_write_failed";
}

/// The package and binary the IDE builds and debugs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameTarget {
    /// The cargo package (`cargo build --package`).
    pub package: String,
    /// The binary target (`--bin`), the executable's file stem.
    pub binary: String,
    /// The manifest that named it, relative to the project root (`Cargo.toml` or
    /// `launcher/Cargo.toml`).
    pub manifest: String,
}

/// Finds the game target of the project at `root` (see the module docs).
///
/// # Errors
///
/// Why no manifest names a usable package.
pub fn game_target(root: &Path) -> Result<GameTarget, String> {
    for manifest in ["Cargo.toml", "launcher/Cargo.toml"] {
        let Ok(text) = std::fs::read_to_string(root.join(manifest)) else {
            continue;
        };
        let Ok(doc) = toml::from_str::<toml::Value>(&text) else {
            continue;
        };
        let Some(package) = doc
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
        else {
            continue;
        };
        let binary = doc
            .get("bin")
            .and_then(toml::Value::as_array)
            .and_then(|bins| bins.first())
            .and_then(|bin| bin.get("name"))
            .and_then(toml::Value::as_str)
            .unwrap_or(package);
        // The names go into command lines and file names.
        let plain = |name: &str| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };
        if !plain(package) || !plain(binary) {
            return Err(format!(
                "{manifest} names a package or binary with characters cargo does not allow"
            ));
        }
        return Ok(GameTarget {
            package: package.to_owned(),
            binary: binary.to_owned(),
            manifest: manifest.to_owned(),
        });
    }
    Err("neither Cargo.toml nor launcher/Cargo.toml has a [package] (is this a Regia Engine project?)".into())
}

/// What writing one file did (or, for a dry run, would do).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAction {
    /// The file did not exist.
    Created,
    /// The file's own entries were replaced or added, the rest kept.
    Merged,
    /// The file was replaced whole (`overwrite` on a file that is not JSON, or an XML file that
    /// differed).
    Replaced,
    /// The file already held exactly this.
    Unchanged,
    /// The file was left alone (see the reason).
    Skipped,
}

impl FileAction {
    /// The action's name in the method's answer.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Merged => "merged",
            Self::Replaced => "replaced",
            Self::Unchanged => "unchanged",
            Self::Skipped => "skipped",
        }
    }
}

/// One file of the hand-off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOutcome {
    /// The path relative to the project root, `/`-separated.
    pub path: String,
    /// The IDE family ([`IDES`]).
    pub ide: &'static str,
    /// What happened.
    pub action: FileAction,
    /// Why it was skipped, or what the merge dropped.
    pub reason: Option<String>,
    /// The text written (or that would be written); empty when skipped or unchanged.
    pub text: String,
}

/// How [`plan`] treats files that already exist.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Merge files with comments (dropping them) and replace files that are not JSON or differ.
    pub overwrite: bool,
    /// Write the Windows debugger entries and `.exe` program paths.
    pub windows: bool,
}

/// The name of the build-and-debug entry.
fn run_name(target: &GameTarget) -> String {
    format!("Regia: debug {}", target.binary)
}

/// The name of the attach entry.
fn attach_name(target: &GameTarget) -> String {
    format!("Regia: attach to {}", target.binary)
}

/// The label of the build task.
fn build_label(target: &GameTarget) -> String {
    format!("Regia: build {}", target.binary)
}

fn build_args(target: &GameTarget) -> Vec<String> {
    vec![
        "build".into(),
        "--package".into(),
        target.package.clone(),
        "--bin".into(),
        target.binary.clone(),
    ]
}

fn exe(target: &GameTarget, options: Options) -> String {
    if options.windows {
        format!("{}.exe", target.binary)
    } else {
        target.binary.clone()
    }
}

/// The entries `.vscode/launch.json` gets (its `configurations`).
#[must_use]
pub fn vscode_launch_entries(target: &GameTarget, options: Options) -> Vec<Value> {
    let mut entries = vec![
        json!({
            "name": run_name(target),
            "type": "lldb",
            "request": "launch",
            "cargo": {
                "args": build_args(target),
                "filter": { "name": target.binary, "kind": "bin" },
            },
            "args": [],
            "cwd": "${workspaceFolder}",
        }),
        json!({
            "name": attach_name(target),
            "type": "lldb",
            "request": "attach",
            "program": format!("${{workspaceFolder}}/target/debug/{}", exe(target, options)),
            "pid": "${command:pickMyProcess}",
        }),
    ];
    if options.windows {
        entries.push(json!({
            "name": format!("{} (Visual Studio debugger)", run_name(target)),
            "type": "cppvsdbg",
            "request": "launch",
            "program": format!("${{workspaceFolder}}/target/debug/{}", exe(target, options)),
            "args": [],
            "cwd": "${workspaceFolder}",
            "preLaunchTask": build_label(target),
        }));
    }
    entries
}

/// The entries `.vscode/tasks.json` gets (its `tasks`).
#[must_use]
pub fn vscode_task_entries(target: &GameTarget) -> Vec<Value> {
    vec![json!({
        "label": build_label(target),
        "type": "shell",
        "command": "cargo",
        "args": build_args(target),
        "options": { "cwd": "${workspaceFolder}" },
        "problemMatcher": ["$rustc"],
        "group": "build",
    })]
}

/// The extensions `.vscode/extensions.json` recommends.
pub const VSCODE_EXTENSIONS: &[&str] = &["rust-lang.rust-analyzer", "vadimcn.vscode-lldb"];

/// The scenarios `.zed/debug.json` gets.
#[must_use]
pub fn zed_debug_entries(target: &GameTarget, options: Options) -> Vec<Value> {
    vec![json!({
        "label": run_name(target),
        "adapter": "CodeLLDB",
        "request": "launch",
        "build": { "command": "cargo", "args": build_args(target), "cwd": "$ZED_WORKTREE_ROOT" },
        "program": format!("$ZED_WORKTREE_ROOT/target/debug/{}", exe(target, options)),
        "cwd": "$ZED_WORKTREE_ROOT",
    })]
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The text of `.run/regia-<binary>.run.xml`.
#[must_use]
pub fn jetbrains_run_config(target: &GameTarget) -> String {
    format!(
        "<component name=\"ProjectRunConfigurationManager\">\n  \
         <configuration default=\"false\" name=\"{name}\" type=\"CargoCommandRunConfiguration\" factoryName=\"Cargo Command\">\n    \
         <option name=\"command\" value=\"run --package {package} --bin {binary}\" />\n    \
         <option name=\"workingDirectory\" value=\"file://$PROJECT_DIR$\" />\n    \
         <envs />\n    \
         <method v=\"2\">\n      \
         <option name=\"CARGO.BUILD_TASK_PROVIDER\" enabled=\"true\" />\n    \
         </method>\n  \
         </configuration>\n\
         </component>\n",
        name = xml_escape(&run_name(target)),
        package = xml_escape(&target.package),
        binary = xml_escape(&target.binary),
    )
}

/// Removes `//` and `/* */` comments outside strings and commas before a closing `]` or `}`
/// (the JSON-with-comments the IDEs accept); whether anything was removed.
fn strip_jsonc(text: &str) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut stripped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            ('/', Some('/')) => {
                stripped = true;
                for skipped in chars.by_ref() {
                    if skipped == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                stripped = true;
                chars.next();
                let mut last = '\0';
                for skipped in chars.by_ref() {
                    if last == '*' && skipped == '/' {
                        break;
                    }
                    last = skipped;
                }
            }
            (']' | '}', _) => {
                let trimmed = out.trim_end().len();
                if out[..trimmed].ends_with(',') {
                    out.truncate(trimmed - 1);
                    stripped = true;
                }
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    (out, stripped)
}

/// Replaces the entries of `list` whose `key` matches one of `ours` (in place) and appends the
/// rest.
fn merge_entries(list: &mut Vec<Value>, key: &str, ours: Vec<Value>) {
    for entry in ours {
        let name = entry.get(key).cloned();
        match list
            .iter_mut()
            .find(|e| name.is_some() && e.get(key) == name.as_ref())
        {
            Some(slot) => *slot = entry,
            None => list.push(entry),
        }
    }
}

/// How one JSON file is shaped: an object with an array under `field`, or a bare array.
#[derive(Clone, Copy)]
enum Shape {
    Object {
        field: &'static str,
        header: Option<(&'static str, &'static str)>,
    },
    Array,
}

/// The entries a JSON file gets and how they merge.
enum Entries {
    Named { key: &'static str, values: Vec<Value> },
    Strings(Vec<&'static str>),
}

fn merge_json(existing: Option<Value>, shape: Shape, entries: Entries) -> Option<Value> {
    let mut root = match (existing, shape) {
        (Some(Value::Object(map)), Shape::Object { .. }) => Value::Object(map),
        (Some(Value::Array(list)), Shape::Array) => Value::Array(list),
        (Some(_), _) => return None,
        (None, Shape::Object { header, .. }) => {
            let mut map = Map::new();
            if let Some((key, value)) = header {
                map.insert(key.to_owned(), json!(value));
            }
            Value::Object(map)
        }
        (None, Shape::Array) => Value::Array(Vec::new()),
    };
    let list = match (&mut root, shape) {
        (Value::Object(map), Shape::Object { field, .. }) => {
            let slot = map.entry(field.to_owned()).or_insert_with(|| json!([]));
            if !slot.is_array() {
                return None;
            }
            slot.as_array_mut()?
        }
        (Value::Array(list), Shape::Array) => list,
        _ => return None,
    };
    match entries {
        Entries::Named { key, values } => merge_entries(list, key, values),
        Entries::Strings(values) => {
            for value in values {
                if !list.iter().any(|v| v.as_str() == Some(value)) {
                    list.push(json!(value));
                }
            }
        }
    }
    Some(root)
}

fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.push('\n');
    text
}

/// Plans one JSON file: reads what `path` holds and answers the outcome with the text to write.
fn plan_json(
    root: &Path,
    rel: &str,
    ide: &'static str,
    shape: Shape,
    entries: Entries,
    options: Options,
) -> FileOutcome {
    let path = root.join(rel);
    let outcome = |action, reason: Option<String>, text: String| FileOutcome {
        path: rel.to_owned(),
        ide,
        action,
        reason,
        text,
    };
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return outcome(
                FileAction::Skipped,
                Some(format!("cannot read it: {e}")),
                String::new(),
            );
        }
    };
    let Some(existing) = existing else {
        return match merge_json(None, shape, entries) {
            Some(value) => outcome(FileAction::Created, None, pretty(&value)),
            None => outcome(
                FileAction::Skipped,
                Some("internal shape mismatch".into()),
                String::new(),
            ),
        };
    };
    let (clean, had_comments) = strip_jsonc(&existing);
    let parsed = serde_json::from_str::<Value>(&clean).ok();
    match parsed {
        Some(value) => {
            let Some(merged) = merge_json(Some(value), shape, entries) else {
                return if options.overwrite {
                    outcome(FileAction::Replaced, Some(REPLACED.into()), String::new())
                } else {
                    outcome(
                        FileAction::Skipped,
                        Some(
                            "its JSON is not shaped as this IDE reads it; pass overwrite to replace it"
                                .into(),
                        ),
                        String::new(),
                    )
                };
            };
            let text = pretty(&merged);
            if text == existing {
                outcome(FileAction::Unchanged, None, String::new())
            } else if had_comments && !options.overwrite {
                outcome(
                    FileAction::Skipped,
                    Some(
                        "it has comments, which a rewrite would drop; pass overwrite to merge without them"
                            .into(),
                    ),
                    String::new(),
                )
            } else {
                let reason = had_comments.then(|| "comments dropped".to_owned());
                outcome(FileAction::Merged, reason, text)
            }
        }
        None if options.overwrite => outcome(FileAction::Replaced, Some(REPLACED.into()), String::new()),
        None => outcome(
            FileAction::Skipped,
            Some("it is not JSON; pass overwrite to replace it".into()),
            String::new(),
        ),
    }
}

/// The reason of a replaced JSON file; [`plan`] fills in its text.
const REPLACED: &str = "the old file was not JSON shaped as this IDE reads it";

/// Plans the files of `ides` for `target` in the project at `root`: what each write would do and
/// the text it would write. Nothing is written.
#[must_use]
pub fn plan(root: &Path, target: &GameTarget, ides: &[&'static str], options: Options) -> Vec<FileOutcome> {
    let mut out = Vec::new();
    // A replaced file holds only this module's entries.
    let fresh = |shape: Shape, entries: Entries| {
        merge_json(None, shape, entries)
            .map(|v| pretty(&v))
            .unwrap_or_default()
    };
    for ide in IDES.iter().copied().filter(|ide| ides.contains(ide)) {
        match ide {
            "vscode" => {
                let launch = Shape::Object {
                    field: "configurations",
                    header: Some(("version", "0.2.0")),
                };
                let tasks = Shape::Object {
                    field: "tasks",
                    header: Some(("version", "2.0.0")),
                };
                let extensions = Shape::Object {
                    field: "recommendations",
                    header: None,
                };
                let launch_entries = || Entries::Named {
                    key: "name",
                    values: vscode_launch_entries(target, options),
                };
                let task_entries = || Entries::Named {
                    key: "label",
                    values: vscode_task_entries(target),
                };
                let extension_entries = || Entries::Strings(VSCODE_EXTENSIONS.to_vec());
                for (rel, shape, entries) in [
                    (
                        ".vscode/launch.json",
                        launch,
                        &launch_entries as &dyn Fn() -> Entries,
                    ),
                    (".vscode/tasks.json", tasks, &task_entries),
                    (".vscode/extensions.json", extensions, &extension_entries),
                ] {
                    let mut file = plan_json(root, rel, ide, shape, entries(), options);
                    if file.action == FileAction::Replaced {
                        file.text = fresh(shape, entries());
                    }
                    out.push(file);
                }
            }
            "zed" => {
                let entries = || Entries::Named {
                    key: "label",
                    values: zed_debug_entries(target, options),
                };
                let mut file = plan_json(root, ".zed/debug.json", ide, Shape::Array, entries(), options);
                if file.action == FileAction::Replaced {
                    file.text = fresh(Shape::Array, entries());
                }
                out.push(file);
            }
            _ => {
                let rel = format!(".run/regia-{}.run.xml", target.binary);
                let text = jetbrains_run_config(target);
                let (action, reason, text) = match std::fs::read_to_string(root.join(&rel)) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (FileAction::Created, None, text),
                    Err(e) => (
                        FileAction::Skipped,
                        Some(format!("cannot read it: {e}")),
                        String::new(),
                    ),
                    Ok(existing) if existing == text => (FileAction::Unchanged, None, String::new()),
                    Ok(_) if options.overwrite => (FileAction::Replaced, None, text),
                    Ok(_) => (
                        FileAction::Skipped,
                        Some("it was changed since it was written; pass overwrite to replace it".into()),
                        String::new(),
                    ),
                };
                out.push(FileOutcome {
                    path: rel,
                    ide,
                    action,
                    reason,
                    text,
                });
            }
        }
    }
    out
}

/// Writes the planned files that change something (created, merged, replaced).
///
/// # Errors
///
/// The first file that could not be written, with the reason; files before it are written.
pub fn write(root: &Path, files: &[FileOutcome]) -> Result<(), String> {
    for file in files {
        if matches!(
            file.action,
            FileAction::Created | FileAction::Merged | FileAction::Replaced
        ) {
            let path: PathBuf = root.join(&file.path);
            crate::atomic_write::write_atomic(&path, file.text.as_bytes())
                .map_err(|e| format!("{}: {e}", file.path))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Agent surface

/// An `invalid_params` (F0002) refusal with the stable machine-readable `data.reason`.
fn bad(reason: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    let mut err = RpcError::new(INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(reason.to_owned()));
    }
    err
}

/// The IDE files of the open project: plans and (unless `dry_run`) writes them; the method's
/// answer. The Tools menu item calls it with the defaults.
///
/// # Errors
///
/// No project, no game target, an unknown IDE, or a failed write.
pub fn run(world: &World, ides: &[&'static str], options: Options, dry_run: bool) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "ide_files").entered();
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .ok_or_else(|| {
            bad(
                codes::NO_PROJECT,
                "no project is open",
                "open one with editor.open_project",
            )
        })?;
    let target = game_target(&root).map_err(|e| {
        bad(
            codes::NO_GAME,
            e,
            "the project needs a Cargo.toml or launcher/Cargo.toml with a [package]",
        )
    })?;
    let files = plan(&root, &target, ides, options);
    if !dry_run {
        write(&root, &files).map_err(|e| {
            let mut err = RpcError::new(
                regia_agent::protocol::INTERNAL_ERROR,
                "F0001",
                e,
                "check the project folder is writable",
            );
            if let Some(Value::Object(data)) = err.data.as_mut() {
                data.insert("reason".into(), Value::String(codes::WRITE_FAILED.to_owned()));
            }
            err
        })?;
    }
    let files: Vec<Value> = files
        .iter()
        .map(|f| {
            json!({
                "path": f.path,
                "ide": f.ide,
                "action": f.action.as_str(),
                "reason": f.reason,
            })
        })
        .collect();
    Ok(json!({
        "package": target.package,
        "binary": target.binary,
        "manifest": target.manifest,
        "debug_entry": run_name(&target),
        "attach_entry": attach_name(&target),
        "dry_run": dry_run,
        "files": files,
    }))
}

/// `editor.ide_files { ides?, overwrite?, dry_run? }`.
fn editor_ide_files(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let ides: Vec<&'static str> = match params.get("ides") {
        None | Some(Value::Null) => IDES.to_vec(),
        Some(Value::Array(list)) => {
            let mut ides = Vec::new();
            for item in list {
                let name = item
                    .as_str()
                    .ok_or_else(|| RpcError::wrong_type("ides", "an array of strings"))?;
                let known = IDES.iter().copied().find(|ide| *ide == name).ok_or_else(|| {
                    bad(
                        codes::UNKNOWN_IDE,
                        format!("no IDE family is called {name:?}"),
                        format!("one of {}", IDES.join(", ")),
                    )
                })?;
                ides.push(known);
            }
            ides
        }
        Some(_) => return Err(RpcError::wrong_type("ides", "an array of strings")),
    };
    let flag = |name: &str| match params.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(on)) => Ok(*on),
        Some(_) => Err(RpcError::wrong_type(name, "a boolean")),
    };
    let options = Options {
        overwrite: flag("overwrite")?,
        windows: cfg!(windows),
    };
    run(world, &ides, options, flag("dry_run")?)
}

/// The IDE hand-off method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.ide_files",
            tool: "ide_files",
            description: "Writes IDE workspace and debug-launch files into the open project so the IDE builds the \
                game and starts it under its debugger in one step, or attaches to a running one: vscode \
                (.vscode/launch.json, tasks.json, extensions.json; CodeLLDB, plus the Visual Studio debugger on \
                Windows), zed (.zed/debug.json) and jetbrains (.run/regia-<binary>.run.xml). The game is the \
                root or launcher/Cargo.toml package and binary. JSON files are merged by entry name, keeping \
                the user's entries; a file with comments or that is not JSON is skipped unless overwrite. \
                Each file answers created, merged, replaced, unchanged or skipped (with a reason). Not a \
                document edit: never on the undo stack. no_project, ide_files_no_game, ide_files_unknown_ide, \
                ide_files_write_failed.",
            params: &[
                ParamSchema {
                    name: "ides",
                    kind: "array",
                    required: false,
                    description: "IDE families to write: vscode, zed, jetbrains (default all).",
                },
                ParamSchema {
                    name: "overwrite",
                    kind: "boolean",
                    required: false,
                    description: "Merge files with comments (dropping the comments) and replace files that are \
                        not JSON or were changed.",
                },
                ParamSchema {
                    name: "dry_run",
                    kind: "boolean",
                    required: false,
                    description: "Answer what would be written, write nothing.",
                },
            ],
            result: "{ package, binary, manifest, debug_entry, attach_entry, dry_run, files: [{ path, ide, action, \
                reason: string | null }] }",
            mutating: true,
            permission: Permission::Build,
        },
        editor_ide_files as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::TempDir;

    fn project(tag: &str) -> (TempDir, World) {
        let dir = TempDir::new(tag);
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"launcher\"]\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir_all(dir.path().join("launcher")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            dir.path().join("launcher/Cargo.toml"),
            "[package]\nname = \"g_launcher\"\nversion = \"0.1.0\"\n\n[[bin]]\nname = \"g\"\npath = \"src/main.rs\"\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.path().to_path_buf()),
        });
        (dir, world)
    }

    fn read(dir: &TempDir, rel: &str) -> Value {
        let text = std::fs::read_to_string(dir.path().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{rel}: {e}"))
    }

    fn actions(out: &Value) -> Vec<(String, String)> {
        out["files"]
            .as_array()
            .map(|files| {
                files
                    .iter()
                    .map(|f| {
                        (
                            f["path"].as_str().unwrap_or_default().to_owned(),
                            f["action"].as_str().unwrap_or_default().to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn cod02_writes_every_ide_file_for_the_launcher_binary_and_is_stable_on_rerun() {
        let (dir, mut world) = project("cod02-create");
        let out = editor_ide_files(&mut world, &json!({})).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(out["package"], "g_launcher");
        assert_eq!(out["binary"], "g");
        assert_eq!(out["manifest"], "launcher/Cargo.toml");
        let created = actions(&out);
        assert_eq!(
            created.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            [
                ".vscode/launch.json",
                ".vscode/tasks.json",
                ".vscode/extensions.json",
                ".zed/debug.json",
                ".run/regia-g.run.xml"
            ]
        );
        assert!(created.iter().all(|(_, a)| a == "created"), "{created:?}");
        let launch = read(&dir, ".vscode/launch.json");
        let debug = &launch["configurations"][0];
        assert_eq!(debug["name"], "Regia: debug g");
        assert_eq!(debug["request"], "launch");
        assert_eq!(
            debug["cargo"]["args"],
            json!(["build", "--package", "g_launcher", "--bin", "g"])
        );
        assert_eq!(launch["configurations"][1]["request"], "attach");
        let tasks = read(&dir, ".vscode/tasks.json");
        assert_eq!(tasks["tasks"][0]["label"], "Regia: build g");
        let zed = read(&dir, ".zed/debug.json");
        assert_eq!(zed[0]["build"]["args"][2], "g_launcher");
        let xml = std::fs::read_to_string(dir.path().join(".run/regia-g.run.xml")).unwrap_or_default();
        assert!(xml.contains("run --package g_launcher --bin g"), "{xml}");

        let again = editor_ide_files(&mut world, &json!({})).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(actions(&again).iter().all(|(_, a)| a == "unchanged"), "{again}");
    }

    #[test]
    fn cod02_merges_into_user_files_keeping_their_entries() {
        let (dir, mut world) = project("cod02-merge");
        std::fs::create_dir_all(dir.path().join(".vscode")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            dir.path().join(".vscode/launch.json"),
            r#"{"version":"0.2.0","configurations":[{"name":"Mine","type":"lldb","request":"launch"},{"name":"Regia: debug g","type":"old"}],"compounds":[]}"#,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let out =
            editor_ide_files(&mut world, &json!({ "ides": ["vscode"] })).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            actions(&out)[0],
            (".vscode/launch.json".to_owned(), "merged".to_owned())
        );
        assert_eq!(actions(&out).len(), 3, "only the vscode files");
        let launch = read(&dir, ".vscode/launch.json");
        let configs = launch["configurations"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            configs.len(),
            3,
            "the user's entry, ours replaced in place, the attach entry"
        );
        assert_eq!(configs[0]["name"], "Mine");
        assert_eq!(configs[1]["name"], "Regia: debug g");
        assert_eq!(configs[1]["type"], "lldb");
        assert_eq!(launch["compounds"], json!([]), "other keys kept");
    }

    #[test]
    fn cod02_files_with_comments_or_not_json_are_skipped_unless_overwrite() {
        let (dir, mut world) = project("cod02-skip");
        std::fs::create_dir_all(dir.path().join(".vscode")).unwrap_or_else(|e| panic!("{e}"));
        let commented = "{\n  // mine\n  \"version\": \"2.0.0\",\n  \"tasks\": [],\n}\n";
        std::fs::write(dir.path().join(".vscode/tasks.json"), commented).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.path().join(".vscode/extensions.json"), "not json")
            .unwrap_or_else(|e| panic!("{e}"));
        let out =
            editor_ide_files(&mut world, &json!({ "ides": ["vscode"] })).unwrap_or_else(|e| panic!("{e:?}"));
        let got = actions(&out);
        assert_eq!(got[1].1, "skipped");
        assert_eq!(got[2].1, "skipped");
        assert!(
            out["files"][1]["reason"]
                .as_str()
                .is_some_and(|r| r.contains("comments"))
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".vscode/tasks.json")).unwrap_or_default(),
            commented,
            "a skipped file is not touched"
        );
        let out = editor_ide_files(&mut world, &json!({ "ides": ["vscode"], "overwrite": true }))
            .unwrap_or_else(|e| panic!("{e:?}"));
        let got = actions(&out);
        assert_eq!(got[1].1, "merged");
        assert_eq!(got[2].1, "replaced");
        assert_eq!(
            read(&dir, ".vscode/tasks.json")["tasks"][0]["label"],
            "Regia: build g"
        );
        assert_eq!(
            read(&dir, ".vscode/extensions.json")["recommendations"],
            json!(VSCODE_EXTENSIONS)
        );
    }

    #[test]
    fn cod02_dry_run_writes_nothing_and_errors_are_named() {
        let (dir, mut world) = project("cod02-dry");
        let out = editor_ide_files(&mut world, &json!({ "dry_run": true, "ides": ["zed"] }))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            actions(&out),
            [(".zed/debug.json".to_owned(), "created".to_owned())]
        );
        assert!(!dir.path().join(".zed").exists());
        let err = editor_ide_files(&mut world, &json!({ "ides": ["notepad"] }));
        assert!(err.is_err_and(|e| format!("{e:?}").contains(codes::UNKNOWN_IDE)));
        std::fs::remove_file(dir.path().join("launcher/Cargo.toml")).unwrap_or_else(|e| panic!("{e}"));
        let err = editor_ide_files(&mut world, &json!({}));
        assert!(err.is_err_and(|e| format!("{e:?}").contains(codes::NO_GAME)));
        let err = editor_ide_files(&mut World::new(), &json!({}));
        assert!(err.is_err_and(|e| format!("{e:?}").contains(codes::NO_PROJECT)));
    }

    #[test]
    fn cod02_jsonc_stripping_keeps_strings_intact() {
        let (clean, stripped) = strip_jsonc("{\"a\": \"// not a comment\", /* x */ \"b\": [1,],}");
        assert!(stripped);
        let value: Value = serde_json::from_str(&clean).unwrap_or_else(|e| panic!("{clean}: {e}"));
        assert_eq!(value, json!({ "a": "// not a comment", "b": [1] }));
    }
}
