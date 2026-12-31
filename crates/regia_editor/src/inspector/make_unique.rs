// SPDX-License-Identifier: MPL-2.0
//! **Make unique** (spec addendum § 7.11, ADR-7786): an asset field whose asset other files also
//! use gets its own copy. The asset file is copied to a new file next to the open level (next to
//! the asset when the level is unsaved or outside `assets/`) and the field is pointed at the copy
//! as one undo step. The copy gets no `.meta`: the importer gives it its own asset id, so it never
//! shares the original's identity.
//!
//! The new name is `<stem>_unique.<extensions>` (`rock.material.ron` → `rock_unique.material.ron`),
//! then `_unique2`, `_unique3`, … while the name is taken. Undo points the field back; the copied
//! file stays (delete it from the Content Browser).
//!
//! **Embedded** ([`make_unique_embedded`], ADR-13349): the copy is stored inside the entity
//! instead, in its `EmbeddedAssets` component (`regia_scene::entity_data`), and the field holds
//! `embedded:<name>`. No file is written; the copy is saved with the level and belongs to that
//! entity only. A mesh's material override (`MeshSource.material`) holding a standard
//! `.material.ron` embeds; the embedded entry and the field change are one undo step.

use std::path::{Path, PathBuf};

use regia_ecs::prelude::*;

use crate::data_panels::PanelError;

/// What a make-unique did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MadeUnique {
    /// The asset the field held (project-relative).
    pub from: String,
    /// The copy the field holds now (project-relative).
    pub to: String,
    /// The value written to the field (the same form as the old value: with or without `assets/`).
    pub value: String,
    /// Undo entries after the edit.
    pub undoable: usize,
    /// The copy is embedded in the entity (`to` is its embedded name), not a file.
    pub embedded: bool,
}

/// `rock.material.ron` → (`rock`, `.material.ron`); `noext` → (`noext`, ``).
fn split_name(name: &str) -> (&str, &str) {
    match name.find('.') {
        Some(0) | None => (name, ""),
        Some(dot) => name.split_at(dot),
    }
}

/// The project-relative path of the copy: in `folder` (project-relative), named after `asset`'s
/// file, the first `_unique`, `_unique2`, … name `exists` says is free.
#[must_use]
pub fn unique_name(folder: &str, asset: &str, exists: impl Fn(&str) -> bool) -> String {
    let file = asset.rsplit('/').next().unwrap_or(asset);
    let (stem, extensions) = split_name(file);
    let folder = folder.trim_end_matches('/');
    (1..)
        .map(|n| {
            let suffix = if n == 1 { String::new() } else { n.to_string() };
            format!("{folder}/{stem}_unique{suffix}{extensions}")
        })
        .find(|candidate| !exists(candidate))
        .unwrap_or_default()
}

/// The folder (project-relative) the copy goes to: the open level's folder when the level is
/// saved under `<root>/assets`, else the asset's own folder.
fn destination_folder(root: &Path, level: Option<&Path>, asset_rel: &str) -> String {
    let assets = root.join("assets");
    if let Some(folder) = level.and_then(Path::parent)
        && let Ok(rel) = folder.strip_prefix(root)
        && folder.starts_with(&assets)
    {
        return rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
    }
    asset_rel
        .rsplit_once('/')
        .map_or_else(|| "assets".to_owned(), |(folder, _)| folder.to_owned())
}

/// Copies `from` to `to` through a temporary file in the same folder, then a rename, so a reader
/// never sees half a file.
fn copy_atomic(from: &Path, to: &Path) -> std::io::Result<()> {
    crate::atomic_write::guard_direct_write_io(to)?;
    let bytes = regia_agent::confined_fs::read(from)?;
    let tmp = to.with_extension(format!("tmp-{}", std::process::id()));
    regia_agent::confined_fs::write(&tmp, bytes)?;
    regia_agent::confined_fs::rename(&tmp, to).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Makes the asset of field `path` of `component` on `entity` unique (see the module docs).
///
/// # Errors
///
/// `make_unique_not_asset` (the field holds no asset path), `make_unique_builtin` (a built-in
/// primitive has no file), `make_unique_embedded` (the field holds a copy embedded in the entity),
/// `make_unique_no_project`, `make_unique_missing` (the asset file is not there), `make_unique_io`
/// (the copy failed), or the edit's own code (`entity_missing`, …).
pub fn make_unique(
    world: &mut World,
    entity: Entity,
    component: &str,
    path: &str,
) -> Result<MadeUnique, PanelError> {
    let value = asset_value(world, entity, component, path)?;
    let (root, normalized, from, source) = asset_file(world, &value)?;
    let level: Option<PathBuf> = world
        .get_resource::<crate::level_io::OpenLevel>()
        .and_then(|open| open.path.clone());
    let folder = destination_folder(&root, level.as_deref(), &from);
    let to = unique_name(&folder, &from, |candidate| root.join(candidate).exists());
    let target = root.join(&to);
    copy_atomic(&source, &target)
        .map_err(|e| PanelError::new("make_unique_io", format!("copy {from} to {to}: {e}")))?;
    let written = if normalized.starts_with("assets/") {
        to.clone()
    } else {
        to.strip_prefix("assets/").unwrap_or(&to).to_owned()
    };
    let report = super::multi::edit_value(world, &[entity], component, path, Box::new(written.clone()))
        .map_err(|e| {
            let _ = std::fs::remove_file(&target);
            PanelError::new(e.code, e.message)
        })?;
    crate::content_index::note_changed(world, &[target]);
    Ok(MadeUnique {
        from,
        to,
        value: written,
        undoable: report.undo_depth,
        embedded: false,
    })
}

/// The asset string of field `path`: a non-empty string.
fn asset_value(world: &World, entity: Entity, component: &str, path: &str) -> Result<String, PanelError> {
    let current = crate::command::read_property(world, entity, component, path)
        .map_err(|e| PanelError::new("make_unique_not_asset", e.to_string()))?;
    current
        .try_downcast_ref::<String>()
        .cloned()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            PanelError::new(
                "make_unique_not_asset",
                format!("`{component}.{path}` holds no asset path"),
            )
        })
}

/// Resolves an asset field value to its project file: `(root, normalized value, project-relative
/// path, absolute path)`. Refuses built-ins, embedded copies and missing files.
fn asset_file(world: &World, value: &str) -> Result<(PathBuf, String, String, PathBuf), PanelError> {
    if value.starts_with("builtin:") {
        return Err(PanelError::new(
            "make_unique_builtin",
            format!("{value} is a built-in primitive, not a file"),
        ));
    }
    if regia_scene::entity_data::is_embedded(value) {
        return Err(PanelError::new(
            "make_unique_embedded",
            format!("{} is already a copy embedded in this entity", value.trim()),
        ));
    }
    let root = crate::mesh_source::project_root(world)
        .ok_or_else(|| PanelError::new("make_unique_no_project", "no project is open"))?;
    let normalized = value.trim().replace('\\', "/");
    let from = if normalized.starts_with("assets/") {
        normalized.clone()
    } else {
        format!("assets/{normalized}")
    };
    let source = root.join(&from);
    if !source.is_file() {
        return Err(PanelError::new(
            "make_unique_missing",
            format!("{from} is not a file in the project"),
        ));
    }
    Ok((root, normalized, from, source))
}

/// Whether field `path` of `component` reads `embedded:` values: a mesh's material override.
fn field_reads_embedded(world: &World, component: &str, path: &str) -> bool {
    let mesh_source = <regia_render::MeshSource as regia_ecs::reflect::TypePath>::type_path();
    path == "material" && super::multi::full_type_path(world, component).as_deref() == Some(mesh_source)
}

/// Whether the Inspector offers **Embed a copy** for `value` in field `path` of the component with
/// full type path `component`: a mesh's material override naming a standard material file.
pub(super) fn offers_embed(component: &str, path: &str, value: &str) -> bool {
    let mesh_source = <regia_render::MeshSource as regia_ecs::reflect::TypePath>::type_path();
    component == mesh_source
        && path == "material"
        && !regia_scene::entity_data::is_embedded(value)
        && value.trim().to_ascii_lowercase().ends_with(".material.ron")
}

/// Makes the asset of field `path` of `component` on `entity` unique by embedding a copy in the
/// entity (see the module docs): the asset file's text becomes an `EmbeddedAssets` entry and the
/// field holds `embedded:<name>`, as one undo step. Writes no file.
///
/// # Errors
///
/// The codes of [`make_unique`] (except `make_unique_io`), `make_unique_embedded` (the field
/// already holds an embedded copy), `make_unique_embed_unsupported` (the field does not read
/// embedded copies, or the asset is not a standard `.material.ron`), `make_unique_unreadable`
/// (the file is not UTF-8 text), or the edit's own code.
pub fn make_unique_embedded(
    world: &mut World,
    entity: Entity,
    component: &str,
    path: &str,
) -> Result<MadeUnique, PanelError> {
    use regia_scene::entity_data::{EMBEDDED_PREFIX, EmbeddedAsset, EmbeddedAssets};
    let value = asset_value(world, entity, component, path)?;
    let (_, _, from, source) = asset_file(world, &value)?;
    if !field_reads_embedded(world, component, path) {
        return Err(PanelError::new(
            "make_unique_embed_unsupported",
            format!("`{component}.{path}` does not read embedded copies (a mesh's material does)"),
        ));
    }
    if !from.to_ascii_lowercase().ends_with(".material.ron") {
        return Err(PanelError::new(
            "make_unique_embed_unsupported",
            format!("{from} is not a standard material (.material.ron); only those embed"),
        ));
    }
    let text = regia_agent::confined_fs::read_to_string(&source)
        .map_err(|e| PanelError::new("make_unique_unreadable", format!("read {from}: {e}")))?;
    let mut embedded = world.get::<EmbeddedAssets>(entity).cloned().unwrap_or_default();
    let name = embedded.free_name(&from);
    embedded.assets.push(EmbeddedAsset {
        name: name.clone(),
        text,
    });
    let written = format!("{EMBEDDED_PREFIX}{name}");
    // Both changes are checked before either applies: the component add is captured first (the
    // field edit does not touch `EmbeddedAssets`), then the field edit checks the entity, the
    // component and the value and fails with nothing applied. The embedded entry then joins the
    // field edit's undo entry.
    let embedded_path = <EmbeddedAssets as regia_ecs::reflect::TypePath>::type_path();
    let mut add = crate::command::AddComponent::capture(world, entity, embedded_path, Box::new(embedded))
        .map_err(|e| PanelError::new("make_unique_embed_unsupported", e.to_string()))?;
    super::multi::edit_value(world, &[entity], component, path, Box::new(written.clone()))
        .map_err(|e| PanelError::new(e.code, e.message))?;
    crate::command::EditorCommand::apply_or_unwind(&mut add, world);
    let undoable = {
        let mut stack = world.get_resource_or_insert_with(crate::command::UndoStack::new);
        stack.join_top(Box::new(add));
        stack.undo_depth()
    };
    Ok(MadeUnique {
        from,
        to: name,
        value: written,
        undoable,
        embedded: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_names_keep_compound_extensions_and_count_up() {
        let taken = ["assets/levels/rock_unique.material.ron"];
        assert_eq!(
            unique_name("assets/levels", "assets/m/rock.material.ron", |c| taken
                .contains(&c)),
            "assets/levels/rock_unique2.material.ron"
        );
        assert_eq!(
            unique_name("assets/m/", "assets/m/noext", |_| false),
            "assets/m/noext_unique"
        );
        assert_eq!(split_name(".hidden"), (".hidden", ""));
    }

    #[test]
    fn the_copy_goes_next_to_a_level_under_assets_else_next_to_the_asset() {
        let root = Path::new("/p");
        assert_eq!(
            destination_folder(
                root,
                Some(Path::new("/p/assets/levels/a.level.ron")),
                "assets/m/x.png"
            ),
            "assets/levels"
        );
        assert_eq!(
            destination_folder(root, Some(Path::new("/elsewhere/a.level.ron")), "assets/m/x.png"),
            "assets/m"
        );
        assert_eq!(destination_folder(root, None, "assets/m/x.png"), "assets/m");
    }
}
