// SPDX-License-Identifier: MPL-2.0
//! Document lifecycle hooks (ADR-14939): an extension that keeps edits of its own outside the
//! world (a text buffer, a graph being dragged) registers a [`DocumentHookDesc`] so that
//!
//! - a level save first asks it to write those edits into the world ([`flush_all`], called by
//!   [`crate::level_io::save_level_and_terrain`] before the level file is written), so the save
//!   holds them;
//! - the Save All dialog and the close prompt list it while it reports unsaved state
//!   ([`unsaved`]): closing the editor with a pending extension edit asks first, and Save on its
//!   row flushes it and saves the level;
//! - it can keep opaque state per level ([`DocumentHookDesc::save_state`] /
//!   [`DocumentHookDesc::restore_state`]): written beside every level save and handed back when
//!   the level opens. The bytes live in the project's user-local `.regia/extension_state/`
//!   folder, the extension decides their content, and the level file is unchanged.
//!
//! Every hook call runs under `catch_unwind`; a panicking or failing flush logs a warning,
//! records the error ([`DocumentHookState`]) and does not stop the save.
//!
//! The agent surface is `editor.extension_document_hooks` and `editor.extension_flush`
//! (`book/agents/editor-extensions.md`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_framework::extension::ExtensionRegistry;
use regia_framework::extension::registry::RegistrationKind;
use serde_json::{Value, json};

use super::browser::guarded;
use super::context::EditorExtensions;

/// Writes the extension's pending edits into the world (an `Err` says why it could not).
pub type FlushFn = Arc<dyn Fn(&mut World) -> Result<(), String> + Send + Sync>;
/// What the extension has not saved, in a short sentence, or `None` when it has nothing.
pub type UnsavedFn = Arc<dyn Fn(&World) -> Option<String> + Send + Sync>;
/// The extension's state for the open level, as bytes it reads back itself (`None`: nothing).
pub type SaveStateFn = Arc<dyn Fn(&World) -> Option<Vec<u8>> + Send + Sync>;
/// Takes back what [`SaveStateFn`] wrote for the level that just opened.
pub type RestoreStateFn = Arc<dyn Fn(&mut World, &[u8]) -> Result<(), String> + Send + Sync>;

/// Largest per-level state one hook may keep, in bytes.
pub const MAX_STATE_BYTES: usize = 16 * 1024 * 1024;

/// The project folder per-level extension state lives in.
pub const STATE_DIR: &str = ".regia/extension_state";

/// One extension's document lifecycle hooks. Every callback is optional.
#[derive(Clone, Default)]
pub struct DocumentHookDesc {
    /// `<ext>.<name>`.
    pub id: String,
    /// What the hook's document is ("Dialogue script"), shown in the Save All and close lists.
    pub title: String,
    /// Called before every level save and by Save on the hook's Save All row.
    pub flush: Option<FlushFn>,
    /// Asked whenever the editor lists unsaved documents.
    pub unsaved: Option<UnsavedFn>,
    /// Called after every level save.
    pub save_state: Option<SaveStateFn>,
    /// Called after a level opens, when state was saved for it.
    pub restore_state: Option<RestoreStateFn>,
}

impl std::fmt::Debug for DocumentHookDesc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocumentHookDesc")
            .field("id", &self.id)
            .field("title", &self.title)
            .field("flush", &self.flush.is_some())
            .field("unsaved", &self.unsaved.is_some())
            .field("save_state", &self.save_state.is_some())
            .field("restore_state", &self.restore_state.is_some())
            .finish()
    }
}

/// The last outcome of each hook this session (an edit-world resource).
#[derive(Resource, Default, Debug)]
pub struct DocumentHookState {
    /// `hook id -> last error` (cleared by the hook's next clean call).
    pub errors: BTreeMap<String, String>,
    /// Flushes run this session.
    pub flushes: u64,
}

/// Every live hook, `(owner, hook)`, in id order.
#[must_use]
pub fn hooks(world: &World) -> Vec<(String, DocumentHookDesc)> {
    let (Some(editor), Some(registry)) = (
        world.get_resource::<EditorExtensions>(),
        world.get_resource::<ExtensionRegistry>(),
    ) else {
        return Vec::new();
    };
    editor
        .document_hooks
        .iter()
        .filter(|(id, (owner, _))| {
            registry.owner_of(RegistrationKind::DocumentHook, id) == Some(owner.as_str())
        })
        .map(|(_, (owner, desc))| (owner.clone(), desc.clone()))
        .collect()
}

fn note(world: &mut World, id: &str, outcome: Result<(), String>) -> Result<(), String> {
    let mut state = world.get_resource_or_insert_with(DocumentHookState::default);
    match &outcome {
        Ok(()) => {
            state.errors.remove(id);
        }
        Err(error) => {
            tracing::warn!(target: "regia_editor", "document hook {id}: {error}");
            state.errors.insert(id.to_owned(), error.clone());
        }
    }
    outcome
}

/// Runs one hook's flush. Returns `Ok(true)` when a flush callback ran and succeeded, `Ok(false)`
/// when the hook has no flush callback (there was nothing to write into the world), and `Err` when
/// it failed.
fn flush_one(world: &mut World, owner: &str, desc: &DocumentHookDesc) -> Result<bool, String> {
    let Some(flush) = desc.flush.clone() else {
        return Ok(false);
    };
    world
        .get_resource_or_insert_with(DocumentHookState::default)
        .flushes += 1;
    let outcome = match guarded(|| super::origin::with_extension(world, owner, |world| flush(world))) {
        Ok(result) => result,
        Err(panic) => Err(format!("the flush panicked: {panic}")),
    };
    note(world, &desc.id, outcome).map(|()| true)
}

/// Asks every live hook to write its pending edits into the world, in id order. Returns the
/// failures `(hook id, error)`; a failure does not stop the others or the save that called this.
pub fn flush_all(world: &mut World) -> Vec<(String, String)> {
    let hooks = hooks(world);
    if hooks.is_empty() {
        return Vec::new();
    }
    let _span = tracing::info_span!(target: "regia_editor", "extension_document_flush").entered();
    hooks
        .into_iter()
        .filter_map(|(owner, desc)| flush_one(world, &owner, &desc).err().map(|e| (desc.id, e)))
        .collect()
}

/// Flushes the live hook `id`. `Ok(true)` when a flush callback ran and succeeded, `Ok(false)`
/// when the hook has no flush callback (nothing was written).
///
/// # Errors
///
/// When no live hook is called `id`, or its flush failed.
pub fn flush(world: &mut World, id: &str) -> Result<bool, String> {
    let (owner, desc) = hooks(world)
        .into_iter()
        .find(|(_, desc)| desc.id == id)
        .ok_or_else(|| format!("no loaded extension registers the document hook `{id}`"))?;
    flush_one(world, &owner, &desc)
}

/// One hook that reports unsaved state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsavedHook {
    /// The hook id.
    pub id: String,
    /// The owning extension's id.
    pub owner: String,
    /// The hook's title.
    pub title: String,
    /// What it has not saved.
    pub detail: String,
}

/// The live hooks that report unsaved state, in id order. A panicking report counts as
/// unsaved (with the panic text), so a close still asks.
#[must_use]
pub fn unsaved(world: &World) -> Vec<UnsavedHook> {
    hooks(world)
        .into_iter()
        .filter_map(|(owner, desc)| {
            let ask = desc.unsaved.as_ref()?;
            let detail = match guarded(|| ask(world)) {
                Ok(found) => found?,
                Err(panic) => format!("could not report its state: {panic}"),
            };
            Some(UnsavedHook {
                id: desc.id,
                owner,
                title: desc.title,
                detail,
            })
        })
        .collect()
}

/// `text` under an injective encoding to one plain file name: ASCII letters, digits, `_` and `-`
/// stay; every other character (`.`, `/`, space, `~`, and any non-ASCII) becomes `~` followed by
/// the four lowercase hexadecimal digits of its Unicode scalar value. The result still contains no
/// separator character and no bare `~`, and because each character maps to a distinct fixed-length
/// token two different strings can never encode to the same name (so distinct levels never share
/// one state file).
fn file_key(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
            out.push(c);
        } else {
            out.push('~');
            out.push_str(&format!("{:04x}", c as u32));
        }
    }
    out
}

/// The file `hook`'s state for the level at `level` lives in, under the project at `root`.
#[must_use]
pub fn state_path(root: &Path, level: &Path, hook: &str) -> PathBuf {
    let relative = level.strip_prefix(root).unwrap_or(level);
    let key = file_key(&relative.to_string_lossy());
    root.join(STATE_DIR)
        .join(file_key(hook))
        .join(format!("{key}.bin"))
}

fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
}

/// Writes each live hook's state for the level just saved to `level`. A hook that returns
/// `None` has its old state for the level removed.
pub fn save_states(world: &mut World, level: &Path) {
    let Some(root) = project_root(world) else {
        return;
    };
    for (_, desc) in hooks(world) {
        let Some(save) = desc.save_state.clone() else {
            continue;
        };
        let path = state_path(&root, level, &desc.id);
        let outcome = match guarded(|| save(world)) {
            Err(panic) => Err(format!("saving its level state panicked: {panic}")),
            Ok(None) => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            },
            Ok(Some(bytes)) if bytes.len() > MAX_STATE_BYTES => Err(format!(
                "its level state is {} bytes, over the {MAX_STATE_BYTES}-byte limit",
                bytes.len()
            )),
            // A crash or full disk mid-write must not leave a partial `.bin` for restore_states to
            // hand a hook, so the write is atomic (tmp next to the target, then rename), as the
            // ADR-14939 decision and the provenance row promise.
            Ok(Some(bytes)) => crate::atomic_write::write_atomic(&path, &bytes)
                .map_err(|e| format!("cannot write {}: {e}", path.display())),
        };
        let _ = note(world, &desc.id, outcome);
    }
}

/// Hands each live hook the state it saved for the level just opened from `level`.
pub fn restore_states(world: &mut World, level: &Path) {
    let Some(root) = project_root(world) else {
        return;
    };
    for (owner, desc) in hooks(world) {
        let Some(restore) = desc.restore_state.clone() else {
            continue;
        };
        let path = state_path(&root, level, &desc.id);
        let bytes = match regia_agent::confined_fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                let _ = note(
                    world,
                    &desc.id,
                    Err(format!("cannot read {}: {e}", path.display())),
                );
                continue;
            }
        };
        let outcome =
            match guarded(|| super::origin::with_extension(world, &owner, |world| restore(world, &bytes))) {
                Ok(result) => result,
                Err(panic) => Err(format!("restoring its level state panicked: {panic}")),
            };
        let _ = note(world, &desc.id, outcome);
    }
}

// ---------------------------------------------------------------------------------------------
// Agent protocol

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn extension_document_hooks(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let pending = unsaved(world);
    let errors = world
        .get_resource::<DocumentHookState>()
        .map(|s| s.errors.clone())
        .unwrap_or_default();
    let rows: Vec<Value> = hooks(world)
        .into_iter()
        .map(|(owner, desc)| {
            let detail = pending.iter().find(|u| u.id == desc.id).map(|u| u.detail.clone());
            json!({
                "id": desc.id,
                "title": desc.title,
                "owner": owner,
                "extension": super::actions::display_name(world, &owner),
                "flush": desc.flush.is_some(),
                "reports_unsaved": desc.unsaved.is_some(),
                "level_state": desc.save_state.is_some() || desc.restore_state.is_some(),
                "unsaved": detail.is_some(),
                "unsaved_detail": detail,
                "last_error": errors.get(&desc.id),
            })
        })
        .collect();
    Ok(json!({ "hooks": rows }))
}

fn extension_flush(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let ids: Vec<String> = match params.get("id") {
        None | Some(Value::Null) => hooks(world).into_iter().map(|(_, d)| d.id).collect(),
        Some(Value::String(id)) => {
            if !hooks(world).iter().any(|(_, d)| d.id == *id) {
                return Err(crate::asset_ops_agent::reasoned(
                    "document_hook_unknown",
                    format!("no loaded extension registers the document hook `{id}`"),
                ));
            }
            vec![id.clone()]
        }
        Some(_) => {
            return Err(crate::asset_ops_agent::reasoned(
                "document_hook_bad_params",
                "`id` is a document hook id",
            ));
        }
    };
    let mut flushed = Vec::new();
    let mut failed = Vec::new();
    for id in ids {
        match flush(world, &id) {
            // A hook with no `flush` callback writes nothing: it is not reported as `flushed`, so
            // an agent never treats its buffer as written.
            Ok(true) => flushed.push(id),
            Ok(false) => {}
            Err(error) => failed.push(json!({ "id": id, "error": error })),
        }
    }
    let still: Vec<String> = unsaved(world).into_iter().map(|u| u.id).collect();
    Ok(json!({ "flushed": flushed, "failed": failed, "unsaved": still }))
}

/// The agent methods of the document lifecycle hooks.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.extension_document_hooks",
                tool: "editor_extension_document_hooks",
                description: "Lists the document lifecycle hooks loaded extensions register: which callbacks each has \
                    (flush before save, unsaved report, per-level state), whether it reports unsaved edits now (and \
                    what), and its last error. A hook with unsaved edits is a row in the Save All dialog and makes \
                    closing the editor ask.",
                params: &[],
                result: "{ hooks: [{ id, title, owner, extension, flush, reports_unsaved, level_state, unsaved, unsaved_detail, last_error }] }",
                mutating: false,
                permission: Permission::Read,
            },
            extension_document_hooks as Handler,
        ),
        (
            MethodSchema {
                name: "editor.extension_flush",
                tool: "editor_extension_flush",
                description: "Asks one document hook (or every one) to write its pending edits into the open level, \
                    as a level save does first. The flushed edits are level edits (they go on the undo stack as the \
                    extension makes them); the level file is not written.",
                params: &[ParamSchema {
                    name: "id",
                    kind: "string",
                    required: false,
                    description: "The hook id; every live hook when omitted.",
                }],
                result: "{ flushed: [id], failed: [{ id, error }], unsaved: [id] }",
                mutating: true,
                permission: Permission::Assets,
            },
            extension_flush as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_paths_stay_inside_the_state_folder() {
        let root = Path::new("/p");
        let path = state_path(root, Path::new("/p/levels/a b/main.level.ron"), "quests.log");
        // The level path and the hook id keep no separator character: each '/' becomes `~002f`,
        // space `~0020`, '.' `~002e`. The result still lies directly in the hook's folder.
        assert_eq!(
            path,
            Path::new(
                "/p/.regia/extension_state/quests~002elog/levels~002fa~0020b~002fmain~002elevel~002eron.bin"
            )
        );
        let outside = state_path(root, Path::new("../x/../y.level.ron"), "q.h");
        assert_eq!(
            outside.parent(),
            Some(root.join(STATE_DIR).join("q~002eh").as_path()),
            "a level path with `..` still names one file in the hook's folder"
        );
        let hook = state_path(root, Path::new("/p/a.level.ron"), "../x");
        assert_eq!(
            hook,
            root.join(STATE_DIR)
                .join("~002e~002e~002fx")
                .join("a~002elevel~002eron.bin"),
            "a hook id with a path separator names one file in its own folder"
        );
    }

    #[test]
    fn distinct_level_paths_never_share_a_state_file() {
        // `/`, a space, `~` and a non-ASCII character each encode distinctly, so two different
        // level paths always map to different state files (the old encoding collapsed `/`, space
        // and `~` to one `~`, making `assets/a b.level.ron` and `assets/a/b.level.ron` collide).
        let a = file_key("assets/a b.level.ron");
        let b = file_key("assets/a/b.level.ron");
        assert_ne!(a, b, "a space and a `/` must not share one encoding: {a} vs {b}");
        assert!(!a.contains('/'), "the file name still holds no separator: {a}");
        assert!(!b.contains('/'), "the file name still holds no separator: {b}");

        // The encoding is injective: equal names imply equal inputs.
        let inputs = [
            "a b.level.ron",
            "a/b.level.ron",
            "a~b.level.ron",
            "a\u{e9}b.level.ron",
            "A level.level",
            "a.level.ron",
            "",
            ".",
            "a.b.c/d",
        ];
        for i in 0..inputs.len() {
            for j in (i + 1)..inputs.len() {
                if inputs[i] != inputs[j] {
                    let (ki, kj) = (file_key(inputs[i]), file_key(inputs[j]));
                    assert_ne!(
                        ki, kj,
                        "`{}` and `{}` must encode differently",
                        inputs[i], inputs[j]
                    );
                }
            }
        }
    }
}
