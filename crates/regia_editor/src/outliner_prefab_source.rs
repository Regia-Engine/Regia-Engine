// SPDX-License-Identifier: MPL-2.0
//! The Outliner's Prefab source cell and the prefab half of its Revision hover (ADR-13580): an
//! instance row names the prefab file it comes from, found by the file's `.meta` id.
//!
//! The id → file map comes from one bounded walk of `<project>/assets` that reads only the `.meta`
//! sidecars of `.prefab.ron` and `.variant.ron` files. It is kept per project root and Content
//! Browser index generation (a rename or a new prefab bumps the generation); an id missing from
//! the map walks again at most once per generation, so a frame of rows reads no files once the map
//! is built.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use regia_core::id::Guid;
use regia_ecs::prelude::*;
use regia_scene::prefab::PrefabInstance;

/// Most directory entries one walk looks at.
const MAX_WALK_ENTRIES: usize = 200_000;
/// Deepest folder one walk enters below `assets/`.
const MAX_WALK_DEPTH: usize = 24;
/// Project roots kept at once (a test run opens many temporary projects).
const MAX_ROOTS: usize = 8;

/// The id → file map of one project.
#[derive(Default)]
struct PathMap {
    /// The Content Browser index generation the map was built on (`None` inside: no index).
    stamp: Option<Option<u64>>,
    /// Asset id → project-relative path with `/` separators.
    paths: HashMap<Guid, String>,
    /// Whether a missing id already walked again at this stamp.
    walked_on_miss: bool,
    /// Walks so far.
    walks: u64,
}

impl PathMap {
    fn rebuild(&mut self, root: &Path) {
        self.paths = walk(root);
        self.walks += 1;
    }
}

fn maps() -> &'static Mutex<HashMap<PathBuf, PathMap>> {
    static MAPS: OnceLock<Mutex<HashMap<PathBuf, PathMap>>> = OnceLock::new();
    MAPS.get_or_init(Mutex::default)
}

/// The `.prefab.ron` and `.variant.ron` files under `<root>/assets` by `.meta` id. Two files with
/// one id: the smaller path wins, so the answer does not depend on directory order.
fn walk(root: &Path) -> HashMap<Guid, String> {
    let _span = tracing::info_span!(target: "regia_editor", "prefab_source_walk").entered();
    let mut out: HashMap<Guid, String> = HashMap::new();
    let mut seen = 0usize;
    let mut stack = vec![(root.join("assets"), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        paths.sort();
        for path in paths {
            seen += 1;
            if seen > MAX_WALK_ENTRIES {
                return out;
            }
            if path.is_dir() {
                let hidden = path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('.'));
                if !hidden && depth < MAX_WALK_DEPTH {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            let lower = path.to_string_lossy().to_ascii_lowercase();
            if !(lower.ends_with(".prefab.ron") || crate::prefab_variant_edit::is_variant_path(&path)) {
                continue;
            }
            let Ok(bytes) = std::fs::read(regia_asset::meta_path_for(&path)) else {
                continue;
            };
            let Ok(meta) = regia_asset::MetaSidecar::from_ron(&bytes) else {
                continue;
            };
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            out.entry(meta.id.0)
                .and_modify(|kept| {
                    if rel < *kept {
                        kept.clone_from(&rel);
                    }
                })
                .or_insert(rel);
        }
    }
    out
}

/// The project-relative path (`/` separators) of the prefab or variant file whose `.meta` id is
/// `id`, in the open project. `None` without a project or when no file under `assets/` has the id.
#[must_use]
pub fn prefab_file(world: &World, id: Guid) -> Option<String> {
    let root = crate::vcs::project_root(world)?;
    let stamp = world
        .get_resource::<crate::content_index::ContentIndex>()
        .map(|index| index.generation);
    let mut maps = maps().lock().unwrap_or_else(PoisonError::into_inner);
    if maps.len() >= MAX_ROOTS && !maps.contains_key(&root) {
        maps.clear();
    }
    let map = maps.entry(root.clone()).or_default();
    if map.stamp != Some(stamp) {
        map.rebuild(&root);
        map.stamp = Some(stamp);
        map.walked_on_miss = false;
    }
    if let Some(path) = map.paths.get(&id) {
        return Some(path.clone());
    }
    if !map.walked_on_miss {
        map.walked_on_miss = true;
        map.rebuild(&root);
    }
    map.paths.get(&id).cloned()
}

/// How many times the id → file map of the project at `root` was built (tests check that a
/// frame of rows does not walk the project).
#[must_use]
pub fn walks(root: &Path) -> u64 {
    maps()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(root)
        .map_or(0, |map| map.walks)
}

/// The file name of a project-relative path.
fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// The Prefab source cell of `entity`: the prefab file's name (`door.prefab.ron`), else the
/// prefab's id when no file under `assets/` has it. Empty for a row that is not an instance.
#[must_use]
pub fn source_cell(world: &World, entity: Entity) -> String {
    let Some(id) = world
        .get::<PrefabInstance>(entity)
        .map(PrefabInstance::prefab_guid)
    else {
        return String::new();
    };
    prefab_file(world, id).map_or_else(|| id.to_string(), |rel| file_name(&rel).to_string())
}

/// The hover of `entity`'s Prefab source cell: the prefab file's project path and the prefab's id,
/// or the id alone when no file has it. `None` for a row that is not an instance.
#[must_use]
pub fn source_hover(world: &World, entity: Entity) -> Option<String> {
    let id = world.get::<PrefabInstance>(entity)?.prefab_guid();
    Some(match prefab_file(world, id) {
        Some(rel) => tr!(
            "ed-outliner-prefab-source-prefab-path-id",
            "Prefab { $path } (id { $id })",
            path = rel,
            id = id.to_string()
        ),
        None => tr!(
            "ed-outliner-prefab-source-no-file-has-id",
            "Prefab id { $id }: no file under assets/ has this id",
            id = id.to_string()
        ),
    })
}

/// The revision state of a project-relative path, as the Content Browser shows it (`None`: clean
/// or no revision control).
fn state_of(world: &World, rel: &str) -> Option<String> {
    world
        .get_resource::<crate::content_actions::AssetRevisionStates>()?
        .state_of(rel)
        .map(str::to_string)
}

/// The hover of `entity`'s Revision cell. The cell shows the state of the file the row is saved
/// in (the open level, or the prefab being edited); for a prefab instance the hover adds the
/// state of the prefab asset, which a level save does not write. `None` for a row that is not an
/// instance and has an empty cell.
#[must_use]
pub fn revision_hover(world: &World, entity: Entity, cell: &str) -> Option<String> {
    let clean = || tr!("ed-outliner-prefab-source-clean", "unchanged");
    let row = if cell.is_empty() {
        clean()
    } else {
        cell.to_string()
    };
    let in_prefab_edit = world
        .get_resource::<crate::prefab_edit::PrefabEditMode>()
        .and_then(|mode| mode.path.as_deref())
        .is_some()
        && world.get::<crate::prefab_edit::PrefabContext>(entity).is_none();
    let entity_per_file = !in_prefab_edit
        && world
            .get_resource::<crate::level_io::OpenLevel>()
            .and_then(|open| open.path.as_deref())
            .is_some_and(crate::level_io::is_level_dir);
    let Some(id) = world
        .get::<PrefabInstance>(entity)
        .map(PrefabInstance::prefab_guid)
    else {
        return (!cell.is_empty()).then(|| {
            if entity_per_file {
                tr!(
                    "ed-outliner-prefab-source-saved-in-entity-file",
                    "Saved in entity file: { $state }",
                    state = row
                )
            } else {
                tr!(
                    "ed-outliner-prefab-source-saved-in-state",
                    "Saved in the level: { $state }",
                    state = row
                )
            }
        });
    };
    let prefab = match prefab_file(world, id) {
        Some(rel) => {
            let state = state_of(world, &rel).unwrap_or_else(clean);
            tr!(
                "ed-outliner-prefab-source-prefab-asset-state",
                "prefab { $path }: { $state }",
                path = rel,
                state = state
            )
        }
        None => tr!(
            "ed-outliner-prefab-source-prefab-asset-unknown",
            "prefab id { $id }: no file",
            id = id.to_string()
        ),
    };
    Some(if entity_per_file {
        tr!(
            "ed-outliner-prefab-source-entity-file-and-prefab",
            "Saved in entity file: { $state }; { $prefab }",
            state = row,
            prefab = prefab
        )
    } else {
        tr!(
            "ed-outliner-prefab-source-level-and-prefab",
            "Saved in the level: { $state }; { $prefab }",
            state = row,
            prefab = prefab
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_takes_the_last_component() {
        assert_eq!(file_name("assets/prefabs/door.prefab.ron"), "door.prefab.ron");
        assert_eq!(file_name("door.prefab.ron"), "door.prefab.ron");
    }
}
