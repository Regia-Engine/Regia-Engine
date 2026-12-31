// SPDX-License-Identifier: MPL-2.0
//! Resolve startup instances from the same assets as their level.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_app::prelude::World;
use regia_asset::AssetManifest;
use regia_core::id::Guid;
use regia_ecs::reflect::AppTypeRegistry;
use regia_platform::{DirMount, MountPoint, Vfs, VfsPath};
use regia_scene::format::{PrefabInstanceData, SceneFile};
use regia_scene::level::{LevelId, LevelLibrary};
use regia_scene::level_dir::is_upgrade_stage_dir_name;
use regia_scene::prefab::{PrefabLibrary, PrefabTemplate};
use regia_scene::prefab_variant::{PREFAB_VARIANT_SUFFIX, PrefabVariant, PrefabVariantFile};

fn references(instance: &PrefabInstanceData, pending: &mut Vec<Guid>) {
    pending.push(instance.prefab.guid());
    for child in &instance.added_children {
        if let Some(nested) = &child.prefab_instance {
            references(nested, pending);
        }
    }
}

/// The prefab and prefab variant sidecars under `assets`, as (path below it, id). Sidecars of
/// other asset types are never read. One that does not read is skipped with a warning; one whose
/// source is gone is skipped, so it cannot take the id of the file that was moved.
fn scan_sidecars(assets: &Path) -> Vec<(String, Guid)> {
    let mut found = Vec::new();
    let mut stack = vec![assets.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                tracing::warn!(target: "regia_framework", dir = %dir.display(), "folder skipped: {err}");
                continue;
            }
        };
        for entry in entries.flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            let name = name.to_string_lossy();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if !is_upgrade_stage_dir_name(&name) {
                    stack.push(path);
                }
                continue;
            }
            let Some(source) = name.strip_suffix(".meta").filter(|source| is_prefab(source)) else {
                continue;
            };
            // `._*` files hold another system's file attributes, not a sidecar. The mount refuses
            // links, so a linked source is as good as none.
            let regular = std::fs::symlink_metadata(path.with_file_name(source)).is_ok_and(|m| m.is_file());
            if !kind.is_file() || name.starts_with("._") || !regular {
                continue;
            }
            let Some(rel) = path.strip_prefix(assets).ok().and_then(Path::to_str) else {
                tracing::warn!(target: "regia_framework", path = %path.display(), "sidecar skipped: the path is not UTF-8");
                continue;
            };
            let rel = rel.trim_end_matches(".meta").replace('\\', "/");
            if let Some(id) = super::read_meta_id(&path) {
                found.push((rel, id));
            }
        }
    }
    found
}

fn is_prefab(path: &str) -> bool {
    path.ends_with(".prefab.ron") || path.ends_with(PREFAB_VARIANT_SUFFIX)
}

/// The prefabs and variants in `found` by id. An id two files share keeps the first path in
/// sorted order, whatever order they were found in, and a warning names both.
fn paths_by_id(mut found: Vec<(String, Guid)>) -> BTreeMap<Guid, String> {
    found.retain(|(path, _)| is_prefab(path));
    found.sort();
    let mut paths = BTreeMap::new();
    for (path, id) in found {
        match paths.entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(path);
            }
            Entry::Occupied(entry) => tracing::warn!(
                target: "regia_framework",
                guid = %id,
                kept = %entry.get(),
                dropped = %path,
                "duplicate prefab id: keeping the first path"
            ),
        }
    }
    paths
}

fn package_assets(_world: &World, _path: &Path) -> Option<PathBuf> {
    #[cfg(any(feature = "client", feature = "media"))]
    if let Some(dir) = _world
        .get_resource::<crate::packaged_config::PackagedConfig>()
        .and_then(|config| config.directory())
        && _path.starts_with(dir.join("assets"))
    {
        return Some(dir.join("assets"));
    }
    None
}

pub(super) fn preload(
    world: &mut World,
    levels: &[LevelId],
    path: &Path,
    mounted: Option<(&Vfs, AssetManifest)>,
) -> Result<(), String> {
    let levels_in_memory = world.resource::<LevelLibrary>();
    let mut pending = Vec::new();
    for level in levels.iter().filter_map(|id| levels_in_memory.get(*id)) {
        for instance in level
            .scene
            .entities
            .iter()
            .filter_map(|row| row.prefab_instance.as_ref())
        {
            references(instance, &mut pending);
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    let existing = world.get_resource::<PrefabLibrary>();
    if existing.is_some_and(|library| pending.iter().all(|id| library.first_missing(*id).is_none())) {
        return Ok(());
    }

    let package = package_assets(world, path);
    let packaged = package.is_some() || mounted.is_some();
    let mut files = Vfs::new();
    let mut found = Vec::new();
    let (vfs, sources) = if let Some(mounted) = mounted {
        mounted
    } else {
        let root = package.unwrap_or_else(|| super::assets_root_of(path));
        files.mount(MountPoint::Assets, DirMount::read_only(&root).without_symlinks());
        let sources = super::packaged_sources(&files)?;
        if sources.entries.is_empty() && !packaged && root.ends_with("assets") {
            // In a source project the ids still live in the original sidecars.
            found = scan_sidecars(&root);
        }
        (&files, sources)
    };
    found.extend(sources.entries.into_iter().map(|entry| (entry.path, entry.id.0)));
    let paths = paths_by_id(found);

    let registry = world.resource::<AppTypeRegistry>().0.clone();
    // Publish the new templates together only after the entire dependency chain reads.
    let mut library = existing.cloned().unwrap_or_default();
    let mut seen = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        // Keep game-provided registrations and follow their nested references too.
        if !library.contains(id) {
            let Some(rel) = paths.get(&id) else {
                if packaged {
                    return Err(format!("startup prefab {id} is missing from the package index"));
                }
                // A source launch can still fill pending instances asynchronously.
                continue;
            };
            let key = VfsPath::new(MountPoint::Assets, rel).map_err(|err| format!("{rel}: {err}"))?;
            let bytes = vfs.read_sync(&key).map_err(|err| err.to_string())?;
            let text = std::str::from_utf8(&bytes).map_err(|err| format!("{key}: {err}"))?;
            if rel.ends_with(PREFAB_VARIANT_SUFFIX) {
                let file = PrefabVariantFile::from_ron_str(text).map_err(|err| format!("{key}: {err}"))?;
                library.insert_variant(
                    PrefabVariant::from_file(id, &file).map_err(|err| format!("{key}: {err}"))?,
                );
            } else {
                let scene = SceneFile::from_ron_str(text).map_err(|err| format!("{key}: {err}"))?;
                let template = PrefabTemplate::from_scene_file(id, &scene, &registry.read())
                    .map_err(|err| format!("{key}: {err}"))?;
                for warning in &template.warnings {
                    tracing::warn!(target: "regia_framework", "startup prefab {key}: {warning}");
                }
                library.insert(template);
            }
        }
        if let Some(variant) = library.variant(id) {
            references(&variant.edits, &mut pending);
        } else if let Some(template) = library.get(id) {
            for nested in template.entities.iter().filter_map(|row| row.nested.as_ref()) {
                references(&nested.instance, &mut pending);
            }
        }
    }
    world.insert_resource(library);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use regia_app::prelude::App;
    use regia_asset::{AssetId, MetaSidecar, meta_path_for};
    use regia_scene::components::Name;
    use regia_scene::format::{SceneAssetRef, SceneEntity};
    use regia_scene::level::LevelManager;

    use super::*;
    use crate::start_level::{StartLevel, open_start_level};

    const LAMP: Guid = Guid::from_u128(11);

    /// The `tracing` output of one scoped subscriber.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("sink").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Writes a prefab of one entity called `name`, with the sidecar id `id`.
    fn prefab(assets: &Path, rel: &str, name: &str, id: Guid) {
        let path = assets.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        let mut scene = SceneFile::new();
        scene.entities.push(SceneEntity {
            guid: Guid::from_u128(20),
            name: Some(name.to_owned()),
            ..Default::default()
        });
        std::fs::write(&path, scene.to_ron_string().expect("ron")).expect("prefab");
        let meta = MetaSidecar::new("prefab_ron", AssetId(id));
        std::fs::write(meta_path_for(&path), meta.to_ron_string().expect("ron")).expect("sidecar");
    }

    /// A project whose start level instantiates `props/lamp.prefab.ron`.
    fn project(name: &str) -> (PathBuf, PathBuf) {
        let root = regia_test_utils::unique_temp_dir(name);
        let assets = root.join("assets");
        prefab(&assets, "props/lamp.prefab.ron", "lamp", LAMP);
        let mut level = SceneFile::new();
        level.entities.push(SceneEntity {
            guid: Guid::from_u128(10),
            prefab_instance: Some(PrefabInstanceData::plain(SceneAssetRef(LAMP))),
            ..Default::default()
        });
        std::fs::write(
            assets.join("start.level.ron"),
            level.to_ron_string().expect("ron"),
        )
        .expect("level");
        (root, assets)
    }

    /// Opens the project's start level: the names it spawned and the warnings on the way.
    fn open(assets: &Path) -> (Vec<String>, String) {
        let mut app = App::new();
        app.add_plugins(regia_scene::ScenePlugin)
            .insert_resource(StartLevel::new(assets.join("start.level.ron")));
        let sink = Sink::default();
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || open_start_level(app.world_mut()));
        let log = String::from_utf8(sink.0.lock().expect("sink").clone()).expect("utf-8");
        app.update();
        assert!(
            app.world().resource::<LevelManager>().current().is_some(),
            "the start level did not open: {log}"
        );
        let world = app.world_mut();
        let mut query = world.query::<&Name>();
        let names = query.iter(world).map(|name| name.as_str().to_owned());
        (names.collect(), log)
    }

    /// A copied prefab with its sidecar gives two files one id, needed by the level or not.
    #[test]
    fn a_doubled_prefab_id_opens_with_the_first_path_and_one_warning() {
        let (root, assets) = project("start_prefabs_doubled");
        prefab(&assets, "a_copy/lamp.prefab.ron", "first", LAMP);
        for rel in ["props/tree.prefab.ron", "scratch/tree.prefab.ron"] {
            prefab(&assets, rel, "tree", Guid::from_u128(99));
        }
        let (names, log) = open(&assets);
        assert_eq!(names, ["first"]);
        for (kept, dropped) in [
            ("a_copy/lamp.prefab.ron", "props/lamp.prefab.ron"),
            ("props/tree.prefab.ron", "scratch/tree.prefab.ron"),
        ] {
            let named = |line: &&str| line.contains(kept) && line.contains(dropped);
            assert_eq!(log.lines().filter(named).count(), 1, "{log}");
        }
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    /// Only the sidecars of prefabs are read, a broken one is skipped by name, and one left
    /// behind by a moved prefab does not stand for it.
    #[test]
    fn an_unrelated_sidecar_never_keeps_the_start_level_from_opening() {
        let (root, assets) = project("start_prefabs_unrelated");
        for (rel, meta) in [
            ("textures/wip.png", "not a sidecar"),
            ("props/broken.prefab.ron", "not a sidecar"),
        ] {
            let path = assets.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
            std::fs::write(&path, "wip").expect("source");
            std::fs::write(meta_path_for(&path), meta).expect("sidecar");
        }
        prefab(&assets, "a_moved/lamp.prefab.ron", "moved", LAMP);
        std::fs::remove_file(assets.join("a_moved/lamp.prefab.ron")).expect("move the source");
        let (names, log) = open(&assets);
        assert_eq!(names, ["lamp"]);
        let named = |line: &&str| line.contains("broken.prefab.ron.meta");
        assert_eq!(log.lines().filter(named).count(), 1, "{log}");
        assert!(!log.contains("wip.png") && !log.contains("a_moved"), "{log}");
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}
