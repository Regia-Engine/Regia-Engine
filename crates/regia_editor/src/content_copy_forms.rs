// SPDX-License-Identifier: MPL-2.0
//! The Content Browser's Copy submenu (`book/agents/content-browser.md`, ADR-14936): an asset's
//! project path, disk path, asset id or reference text, one line per asset for a multi-selection.
//!
//! - **Project path**: `assets/...` with forward slashes on every OS.
//! - **Disk path**: the absolute path with the OS's own separators.
//! - **Asset id**: the id in the asset's `.meta` sidecar.
//! - **Reference**: `asset:<id>`, the text form saved levels, prefabs and game code already use for
//!   an asset by id, so a pasted reference keeps working after the file moves.
//!
//! Lines come out in path order, whatever order the assets were selected in. A folder has no id,
//! so it offers the two path forms only. [`resolve_reference`] turns pasted text back into a
//! project path for an asset field: an `asset:<id>` resolves by id, a plain project path is taken
//! as it is, and an asset of the wrong kind for the field is refused.

use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::data_panels::PanelError;
use crate::viewport_agent::{Handler, str_param};

const HINT: &str = "see book/agents/content-browser.md";

/// The prefix of the reference text form.
pub const REFERENCE_PREFIX: &str = "asset:";

/// What the Copy submenu puts on the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CopyForm {
    /// `assets/...`, forward slashes.
    ProjectPath,
    /// The absolute path, the OS's separators.
    DiskPath,
    /// The `.meta` id.
    AssetId,
    /// `asset:<id>`.
    Reference,
}

impl CopyForm {
    /// Every form, in menu order.
    pub const ALL: [Self; 4] = [Self::ProjectPath, Self::DiskPath, Self::AssetId, Self::Reference];

    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ProjectPath => "project_path",
            Self::DiskPath => "disk_path",
            Self::AssetId => "id",
            Self::Reference => "reference",
        }
    }

    /// The form a protocol name names.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|form| form.name() == name)
    }

    /// Whether a folder offers this form (a folder has no id).
    #[must_use]
    pub fn folder_ok(self) -> bool {
        matches!(self, Self::ProjectPath | Self::DiskPath)
    }

    /// The menu label in the editor's language.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::ProjectPath => tr!("ed-content-copy-forms-project-path", "Copy project path"),
            Self::DiskPath => tr!("ed-content-copy-forms-disk-path", "Copy disk path"),
            Self::AssetId => tr!("ed-content-copy-forms-asset-id", "Copy asset id"),
            Self::Reference => tr!("ed-content-copy-forms-reference", "Copy reference"),
        }
    }
}

/// Why a copy or a paste failed: a stable code and a sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyError {
    /// `asset_copy_*` or `asset_reference_*`.
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
}

impl CopyError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// `rel` (`assets/...`) as an absolute path with the OS's separators.
#[must_use]
pub fn disk_path(root: &Path, rel: &str) -> PathBuf {
    let native: String = rel
        .trim_matches('/')
        .chars()
        .map(|c| if c == '/' || c == '\\' { MAIN_SEPARATOR } else { c })
        .collect();
    let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    root.join(native)
}

/// The id in the `.meta` sidecar of `rel`, when it has one.
#[must_use]
pub fn asset_id(root: &Path, rel: &str) -> Option<String> {
    let bytes = std::fs::read(regia_asset::meta_path_for(&root.join(rel))).ok()?;
    regia_asset::MetaSidecar::from_ron(&bytes)
        .ok()
        .map(|meta| meta.id.to_string())
}

/// One line of `form` for `rel`.
///
/// # Errors
///
/// `asset_copy_folder` for an id or reference of a folder, `asset_copy_no_id` when the asset has
/// no `.meta` id.
pub fn copy_line(root: &Path, rel: &str, form: CopyForm) -> Result<String, CopyError> {
    let rel = rel.replace('\\', "/");
    let rel = rel.trim_end_matches('/');
    match form {
        CopyForm::ProjectPath => return Ok(rel.to_string()),
        CopyForm::DiskPath => return Ok(disk_path(root, rel).display().to_string()),
        CopyForm::AssetId | CopyForm::Reference => {}
    }
    if root.join(rel).is_dir() {
        return Err(CopyError::new(
            "asset_copy_folder",
            format!("{rel} is a folder: copy its project path or disk path"),
        ));
    }
    let id = asset_id(root, rel).ok_or_else(|| {
        CopyError::new(
            "asset_copy_no_id",
            format!("{rel} has no .meta id yet (import it first)"),
        )
    })?;
    Ok(match form {
        CopyForm::Reference => format!("{REFERENCE_PREFIX}{id}"),
        _ => id,
    })
}

/// The clipboard text of `form` for `paths`: one line per asset in path order, duplicates once.
///
/// # Errors
///
/// `asset_copy_empty` for no paths, else the first line's error ([`copy_line`]).
pub fn copy_text(root: &Path, paths: &[String], form: CopyForm) -> Result<String, CopyError> {
    let mut sorted: Vec<String> = paths.iter().map(|p| p.replace('\\', "/")).collect();
    sorted.sort();
    sorted.dedup();
    if sorted.is_empty() {
        return Err(CopyError::new("asset_copy_empty", "no asset to copy"));
    }
    let lines = sorted
        .iter()
        .map(|rel| copy_line(root, rel, form))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(lines.join("\n"))
}

/// Whether `text` is in the reference form (`asset:<id>`).
#[must_use]
pub fn is_reference(text: &str) -> bool {
    text.trim().starts_with(REFERENCE_PREFIX)
}

/// The project path of the asset whose `.meta` id is `id`, among `candidates` (project-relative
/// paths; the content index's list when the editor has one).
fn path_of_id<'a>(root: &Path, id: &str, candidates: impl Iterator<Item = &'a str>) -> Option<String> {
    let id = id.trim().to_ascii_lowercase();
    candidates
        .filter(|rel| !rel.ends_with(".meta"))
        .find(|rel| asset_id(root, rel).is_some_and(|found| found.to_ascii_lowercase() == id))
        .map(str::to_string)
}

/// Every file under `root/assets`, project-relative (the fallback when no content index exists).
fn walk_assets(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.join("assets")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

/// The asset `text` names, checked against an asset field's `filter` (`@AssetFilter`): an
/// `asset:<id>` resolves by id; any other text is a project path that must exist. An empty filter
/// takes any kind.
///
/// # Errors
///
/// `asset_reference_unknown` when no asset has the id or the path does not exist,
/// `asset_reference_wrong_kind` ("wrong asset kind: ...") when the asset does not fit the field.
pub fn resolve_reference(world: &World, root: &Path, text: &str, filter: &str) -> Result<String, CopyError> {
    let text = text.trim();
    let rel = if let Some(id) = text.strip_prefix(REFERENCE_PREFIX) {
        let found = match world.get_resource::<crate::content_index::ContentIndex>() {
            Some(index) if !index.assets().is_empty() => {
                let assets = index.assets();
                path_of_id(root, id, assets.iter().map(|(rel, _)| rel.as_str()))
            }
            _ => {
                let assets = walk_assets(root);
                path_of_id(root, id, assets.iter().map(String::as_str))
            }
        };
        found.ok_or_else(|| {
            CopyError::new(
                "asset_reference_unknown",
                format!("no asset in the project has the id {id}"),
            )
        })?
    } else {
        let rel = text.replace('\\', "/");
        let rel = if rel.starts_with("assets/") {
            rel
        } else {
            format!("assets/{rel}")
        };
        if !root.join(&rel).is_file() {
            return Err(CopyError::new(
                "asset_reference_unknown",
                format!("{rel} does not exist in the project"),
            ));
        }
        rel
    };
    if !filter.trim().is_empty() {
        crate::inspector::impls::asset_drop_verdict(filter, &rel, crate::dnd::kind_of_path(&rel)).map_err(
            |reason| {
                CopyError::new(
                    "asset_reference_wrong_kind",
                    format!("wrong asset kind: {reason}"),
                )
            },
        )?;
    }
    Ok(rel)
}

fn rpc(error: &CopyError) -> RpcError {
    PanelError::new(error.code, error.message.clone()).rpc(HINT)
}

/// `editor.asset_copy`: the exact text the Copy submenu puts on the clipboard.
fn asset_copy(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = crate::content_collections::library(world)
        .ok_or_else(|| rpc(&CopyError::new("asset_copy_no_project", "no project is open")))?;
    let form_name = str_param(params, "form").unwrap_or("project_path");
    let form = CopyForm::from_name(form_name).ok_or_else(|| {
        rpc(&CopyError::new(
            "asset_copy_bad_params",
            format!("unknown form {form_name}: project_path, disk_path, id or reference"),
        ))
    })?;
    let list = |key: &str| -> Result<Vec<String>, RpcError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str().map(str::to_string).ok_or_else(|| {
                        rpc(&CopyError::new(
                            "asset_copy_bad_params",
                            format!("`{key}` holds strings only"),
                        ))
                    })
                })
                .collect(),
            Some(_) => Err(rpc(&CopyError::new(
                "asset_copy_bad_params",
                format!("`{key}` is an array of strings"),
            ))),
        }
    };
    let mut paths = list("paths")?;
    for id in list("ids")? {
        let rel =
            resolve_reference(world, &root, &format!("{REFERENCE_PREFIX}{id}"), "").map_err(|e| rpc(&e))?;
        paths.push(rel);
    }
    let text = copy_text(&root, &paths, form).map_err(|e| rpc(&e))?;
    Ok(json!({
        "form": form.name(),
        "lines": text.lines().count(),
        "text": text,
    }))
}

/// `editor.asset_reference_resolve`: what pasting `text` into an asset field takes.
fn asset_reference_resolve(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = crate::content_collections::library(world)
        .ok_or_else(|| rpc(&CopyError::new("asset_copy_no_project", "no project is open")))?;
    let text = str_param(params, "text").ok_or_else(|| {
        rpc(&CopyError::new(
            "asset_copy_bad_params",
            "`text` (a string) is required",
        ))
    })?;
    let filter = str_param(params, "filter").unwrap_or("");
    let path = resolve_reference(world, &root, text, filter).map_err(|e| rpc(&e))?;
    Ok(json!({ "path": path, "by_id": is_reference(text) }))
}

/// The agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.asset_copy",
                tool: "asset_copy",
                description: "The text the Content Browser's Copy submenu puts on the clipboard for assets: one line \
                    per asset in path order. form is project_path (assets/..., forward slashes), disk_path (absolute, \
                    the OS's separators), id (the .meta id) or reference (asset:<id>). Folders take the two path \
                    forms only.",
                params: &[
                    ParamSchema {
                        name: "paths",
                        kind: "array",
                        required: false,
                        description: "Project-relative paths (assets/...).",
                    },
                    ParamSchema {
                        name: "ids",
                        kind: "array",
                        required: false,
                        description: "Asset ids, resolved to their paths.",
                    },
                    ParamSchema {
                        name: "form",
                        kind: "string",
                        required: false,
                        description: "project_path (default), disk_path, id or reference.",
                    },
                ],
                result: "{ form, lines, text }",
                mutating: false,
                permission: Permission::Read,
            },
            asset_copy as Handler,
        ),
        (
            MethodSchema {
                name: "editor.asset_reference_resolve",
                tool: "asset_reference_resolve",
                description: "The asset that pasting text into an asset field takes: asset:<id> resolves by id, other \
                    text is a project path that must exist. With filter (the field's @AssetFilter) an asset of \
                    another kind is refused with asset_reference_wrong_kind.",
                params: &[
                    ParamSchema {
                        name: "text",
                        kind: "string",
                        required: true,
                        description: "asset:<id> or a project path.",
                    },
                    ParamSchema {
                        name: "filter",
                        kind: "string",
                        required: false,
                        description: "The field's asset filter (texture, mesh, *.ogg, ...); empty takes any kind.",
                    },
                ],
                result: "{ path, by_id }",
                mutating: false,
                permission: Permission::Read,
            },
            asset_reference_resolve as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(tag: &str) -> (PathBuf, String) {
        let root = regia_test_utils::unique_temp_dir(tag);
        for rel in [
            "assets/props/rock.glb",
            "assets/tex/moss.png",
            "assets/tex/bark.png",
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            regia_test_utils::write_atomic(&path, b"x").expect("write");
        }
        let id = regia_asset::AssetId::new_random();
        for (rel, importer) in [("assets/tex/moss.png", "png"), ("assets/props/rock.glb", "gltf")] {
            let meta = regia_asset::MetaSidecar::new(
                importer,
                if importer == "png" {
                    id
                } else {
                    regia_asset::AssetId::new_random()
                },
            );
            regia_test_utils::write_atomic(
                &regia_asset::meta_path_for(&root.join(rel)),
                meta.to_ron_string().expect("ron").as_bytes(),
            )
            .expect("meta");
        }
        (root, id.to_string())
    }

    fn world_for(root: &Path) -> World {
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
        world
    }

    #[test]
    fn copy_forms_put_each_form_on_one_line_per_asset_in_path_order() {
        let (root, id) = project("copy_forms");
        let picked = vec![
            "assets/tex/moss.png".to_string(),
            "assets/props/rock.glb".to_string(),
        ];
        let text = copy_text(&root, &picked, CopyForm::ProjectPath).expect("paths");
        assert_eq!(
            text, "assets/props/rock.glb\nassets/tex/moss.png",
            "sorted, forward slashes"
        );
        let disk = copy_text(&root, &picked[..1], CopyForm::DiskPath).expect("disk");
        assert!(Path::new(&disk).is_absolute(), "{disk}");
        assert!(disk.ends_with(&format!("tex{MAIN_SEPARATOR}moss.png")), "{disk}");
        assert_eq!(copy_text(&root, &picked[..1], CopyForm::AssetId).expect("id"), id);
        assert_eq!(
            copy_text(&root, &picked[..1], CopyForm::Reference).expect("reference"),
            format!("asset:{id}")
        );
        assert_eq!(
            copy_text(&root, &picked, CopyForm::AssetId)
                .expect("ids")
                .lines()
                .count(),
            2
        );
        let no_meta = copy_text(&root, &["assets/tex/bark.png".to_string()], CopyForm::AssetId)
            .expect_err("an asset without a .meta has no id");
        assert_eq!(no_meta.code, "asset_copy_no_id");
    }

    #[test]
    fn copying_ten_thousand_paths_stays_under_two_hundred_ms() {
        let (root, _) = project("copy_forms_many");
        let picked: Vec<String> = (0..10_000)
            .rev()
            .map(|i| format!("assets/many/a{i:05}.png"))
            .collect();
        for form in [CopyForm::ProjectPath, CopyForm::DiskPath] {
            let start = std::time::Instant::now();
            let text = copy_text(&root, &picked, form).expect("copy");
            let took = start.elapsed();
            assert_eq!(text.lines().count(), 10_000, "{form:?}");
            assert!(
                text.lines().next().is_some_and(|l| l.ends_with("a00000.png")),
                "sorted: {form:?}"
            );
            assert!(took.as_millis() <= 200, "{form:?} took {took:?}");
        }
    }

    #[test]
    fn copy_forms_give_a_folder_its_paths_only() {
        let (root, _) = project("copy_forms_folder");
        let folder = vec!["assets/tex".to_string()];
        assert_eq!(
            copy_text(&root, &folder, CopyForm::ProjectPath).expect("path"),
            "assets/tex"
        );
        assert!(copy_text(&root, &folder, CopyForm::DiskPath).is_ok());
        for form in [CopyForm::AssetId, CopyForm::Reference] {
            assert!(!form.folder_ok());
            assert_eq!(
                copy_text(&root, &folder, form)
                    .expect_err("a folder has no id or reference")
                    .code,
                "asset_copy_folder"
            );
        }
    }

    #[test]
    fn a_pasted_reference_resolves_to_the_same_asset_and_refuses_the_wrong_kind() {
        let (root, _) = project("copy_forms_paste");
        let world = world_for(&root);
        let reference =
            copy_text(&root, &["assets/tex/moss.png".to_string()], CopyForm::Reference).expect("ref");
        assert_eq!(
            resolve_reference(&world, &root, &reference, "texture").expect("resolves"),
            "assets/tex/moss.png"
        );
        assert_eq!(
            resolve_reference(&world, &root, "assets/props/rock.glb", "mesh").expect("path"),
            "assets/props/rock.glb"
        );
        let wrong =
            resolve_reference(&world, &root, &reference, "mesh").expect_err("a texture is not a mesh");
        assert_eq!(wrong.code, "asset_reference_wrong_kind");
        assert!(wrong.message.starts_with("wrong asset kind"), "{}", wrong.message);
        let unknown = resolve_reference(&world, &root, "asset:00000000000000000000000000000000", "")
            .expect_err("an unknown id does not resolve");
        assert_eq!(unknown.code, "asset_reference_unknown");
        // The reference names the id, so it still resolves after the asset and its sidecar move.
        let from = root.join("assets/tex/moss.png");
        let to = root.join("assets/moved/lichen.png");
        std::fs::create_dir_all(to.parent().expect("parent")).expect("dirs");
        std::fs::rename(regia_asset::meta_path_for(&from), regia_asset::meta_path_for(&to)).expect("meta");
        std::fs::rename(&from, &to).expect("move");
        assert_eq!(
            resolve_reference(&world, &root, &reference, "texture").expect("resolves after a move"),
            "assets/moved/lichen.png"
        );
    }

    #[test]
    fn asset_copy_returns_the_exact_clipboard_text() {
        let (root, id) = project("copy_forms_agent");
        let mut world = world_for(&root);
        let out = asset_copy(
            &mut world,
            &json!({ "paths": ["assets/tex/moss.png", "assets/props/rock.glb"], "form": "project_path" }),
        )
        .expect("copy");
        assert_eq!(out["text"], "assets/props/rock.glb\nassets/tex/moss.png");
        assert_eq!(out["lines"], 2);
        let out = asset_copy(&mut world, &json!({ "ids": [id], "form": "reference" })).expect("by id");
        assert_eq!(out["text"], format!("asset:{id}"));
        let bad = asset_copy(&mut world, &json!({ "paths": ["assets/tex"], "form": "id" }))
            .expect_err("a folder has no id");
        assert!(bad.message.contains("folder"), "{}", bad.message);
        let resolved = asset_reference_resolve(
            &mut world,
            &json!({ "text": format!("asset:{id}"), "filter": "texture" }),
        )
        .expect("resolve");
        assert_eq!(resolved["path"], "assets/tex/moss.png");
        assert_eq!(resolved["by_id"], true);
    }
}
