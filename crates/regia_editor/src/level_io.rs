// SPDX-License-Identifier: MPL-2.0
//! Open level, new level, save level: the File menu's level flow over `regia_scene`'s
//! `LevelManager` and canonical `.level.ron` files (`docs/specs/19-editor.md` § 8 M10).

use std::path::{Path, PathBuf};

use regia_core::id::Guid;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, PartialReflect, TypePath};
use regia_ecs::serialize::ReflectCodec;
use regia_scene::level::{open_level, snapshot_level};
use regia_scene::prelude::{Level, LevelId, LevelLibrary, LevelManager, LoadMode};

/// Which level is open and where it saves (`None` path = never saved / untitled).
#[derive(regia_ecs::prelude::Resource, Debug, Clone)]
pub struct OpenLevel {
    /// The level's asset identity.
    pub id: LevelId,
    /// Where the level was last saved.
    pub path: Option<PathBuf>,
}

/// Starts a clean editing session after a different level replaced the world: a new undo
/// history (old commands address entities and level ids of the level that is gone) and an empty
/// selection. The navigation preview of the old level goes too (a game's `NavMesh` stays). A running
/// reflection capture bake belongs to the level that is gone: it ends `cancelled` with
/// `bake_level_changed` (`crate::capture_bake::cancel_for_level_change`).
pub fn reset_edit_state(world: &mut World) {
    crate::capture_bake::cancel_for_level_change(world);
    crate::seq_curve_panel::clear_preview_players(world);
    crate::activity_panel::retain_commands(world);
    world.insert_resource(crate::command::UndoStack::new());
    // `Err` only for a game's mesh, which is not the editor's to drop.
    crate::nav_preview::clear(world).ok();
    crate::uv_editor::clear_all_level_previews(world);
    if let Some(mut selection) = world.get_resource_mut::<crate::selection::Selection>() {
        selection.clear();
    }
}

/// Creates a fresh untitled level in `world` (unloading the current one) and returns its state.
/// The editor-only sequence previews of the previous level close with it
/// (`crate::seq_curve_panel::clear_preview_players`).
pub fn new_level(world: &mut World) -> OpenLevel {
    // Session folders belong to the level being replaced. Prefab mode swaps levels through
    // `new_level_keeping_documents` and restores the stashed level, so only this switch clears them.
    crate::outliner_folders::clear_session_folders(world);
    let open = new_level_keeping_documents(world);
    crate::seq_curve_panel::clear_preview_players(world);
    open
}

/// [`new_level`] that leaves the editor documents living in the edit world open (the sequence
/// players the Sequence Curves panel opened). Prefab mode swaps levels under them and keeps them
/// out of the stash, so a preview close there would drop an open document.
pub(crate) fn new_level_keeping_documents(world: &mut World) -> OpenLevel {
    let id = LevelId(Guid::new_random());
    // The `Replace` open below unloads the current level itself. An unload here first would make
    // the manager promote a level opened beside the host to current, and the open would then
    // unload that one too (P-097: a prefab session's open and close dropped such levels).
    let level = Level {
        id,
        settings: Default::default(),
        scene: Default::default(),
    };
    world
        .get_resource_or_insert_with::<LevelLibrary>(LevelLibrary::new)
        .insert(level);
    if let Err(err) = open_level(world, id, LoadMode::Replace) {
        tracing::warn!(target: "regia_editor", "new level: {err}");
    }
    // A replace drops levels opened beside the previous host. Their session frames are not
    // level members, so the unload leaves them; drop the frames here (ADR-10467).
    reap_unloaded_beside_sessions(world);
    OpenLevel { id, path: None }
}

/// Opens a level, a `.level.ron` file or a `.level.d` directory, into `world` (Replace), with the
/// layer definitions it binds and the levels it places. Returns the open level on success.
///
/// # Errors
/// When the level cannot be read, parsed or spawned.
pub fn open_level_file(world: &mut World, path: &Path) -> Result<OpenLevel, String> {
    // A file can be opened before the editor extensions prepare the world.
    world.insert_resource(regia_scene::spawn::UnknownTypePolicyOption::Preserve);
    // Startup opens levels before agent extensions register editor authoring components.
    crate::blockout::register(world);
    let report = regia_framework::level_assets::load_level_source(world, path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let id = report
        .level
        .unwrap_or_else(|| regia_framework::level_assets::level_id_of(path));
    preload_level_prefabs(world, &report.levels);
    crate::outliner_folders::clear_session_folders(world);
    open_level(world, id, LoadMode::Replace).map_err(|e| format!("{}", e))?;
    crate::outliner_folders::absorb_saved_folders(world);
    // The replace unloaded every other level. Session frames are not level members (ADR-10467).
    reap_unloaded_beside_sessions(world);
    crate::seq_curve_panel::clear_preview_players(world);
    // From here on the edits to this level feed its dirty set (spec 37 § 3.4, ADR-7203).
    crate::level_dirty::begin_tracking(world, id, path);
    // The per-document feed starts from what is open now (ADR-7792).
    crate::level_dirty::resync_documents(world);
    // Extensions take back the state they kept for this level (ADR-14939).
    crate::extension::document_hooks::restore_states(world, path);
    Ok(OpenLevel {
        id,
        path: Some(path.to_path_buf()),
    })
}

/// Resolve project prefab references before spawning a freshly opened level. Missing assets keep
/// the scene loader's pending-prefab behavior; a valid variant registers its existing base chain.
pub(crate) fn preload_level_prefabs(world: &mut World, levels: &[LevelId]) {
    let Some(root) = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
    else {
        return;
    };
    let Some(library) = world.get_resource::<LevelLibrary>() else {
        return;
    };
    let assets: std::collections::BTreeSet<Guid> = levels
        .iter()
        .filter_map(|id| library.get(*id))
        .flat_map(|level| level.scene.entities.iter())
        .filter_map(|entity| {
            entity
                .prefab_instance
                .as_ref()
                .map(|instance| instance.prefab.guid())
        })
        .collect();
    for asset in assets {
        if world
            .get_resource::<regia_scene::prefab::PrefabLibrary>()
            .is_some_and(|library| library.contains(asset))
        {
            continue;
        }
        let Some(path) = crate::prefab_variant_edit::find_prefab_by_id(&root, asset) else {
            tracing::warn!(target: "regia_editor", %asset, "level prefab not found in project");
            continue;
        };
        if let Err(error) = crate::prefab_variant_edit::register_prefab_file(world, &path) {
            tracing::warn!(target: "regia_editor", %asset, "level prefab: {error}");
        }
    }
}

/// The first free `unsaved.level.ron`, `unsaved-2.level.ron`, … under `dir`: the dialog-free
/// save-on-close path must never overwrite an earlier untitled save.
#[must_use]
pub fn free_untitled_level_path(dir: &Path) -> PathBuf {
    let first = dir.join("unsaved.level.ron");
    if !first.exists() {
        return first;
    }
    (2u32..)
        .map(|n| dir.join(format!("unsaved-{n}.level.ron")))
        .find(|candidate| !candidate.exists())
        .unwrap_or(first)
}

/// Snapshots the open level's entities and settings to `path` atomically (temp file + rename).
///
/// # Errors
/// When the snapshot or the write fails.
pub fn save_level_file(world: &mut World, open: &OpenLevel, path: &Path) -> Result<(), String> {
    if crate::guarded_save::is_read_only(world) {
        crate::guarded_save::precheck(world).map_err(|e| e.to_string())?;
    }
    let session = world
        .get_resource::<crate::guarded_save::ProjectSession>()
        .filter(|s| s.authored_target(path))
        .cloned();
    crate::guarded_save::capture(session.as_ref(), || write_level_files(world, open, path))?;
    restart_tracking_after_save(world, open, path);
    Ok(())
}

/// Prepare a world for level editing before opening any project. The policy stays with
/// the world across replace, additive, recovery and co-editing loads.
pub fn prepare_level_world(world: &mut World) {
    world.insert_resource(regia_scene::spawn::UnknownTypePolicyOption::Preserve);
    crate::mesh_source::register_level_types(world);
    crate::blockout::register(world);
    crate::l10n::runtime::register(world);
}

fn write_level_files(world: &mut World, open: &OpenLevel, path: &Path) -> Result<(), String> {
    crate::viewport::gizmo_drag::LevelGizmoDrag::cancel_preview(world);
    // Runtime spawns (`scene.spawn`) join the open level before it is written (ADR-7382).
    adopt_runtime_spawns(world, open.id);
    // A level variant saves only its differences from the base (ADR-7823).
    if regia_scene::level_variant::is_level_variant_path(path) {
        return crate::level_variant::save_variant(world, open, path);
    }
    // Capture the dirty set before the stamp so an entity that already has a
    // CreationOrdinal is not rewritten just because the stamp ran (spec 37 § 3.4, ADR-7203).
    // Entities that receive an ordinal on this save are added after the snapshot: the feed
    // already ran, and restarting tracking moves the cursor past those inserts.
    let dir_dirty = if is_level_dir(path) {
        crate::level_dirty::dirty_set_for_save(world, open.id, path)
    } else {
        None
    };
    let stamped = if dir_dirty.is_some() {
        crate::outliner_columns::guids_missing_creation_ordinal(world, open.id)
    } else {
        std::collections::BTreeSet::new()
    };
    // The Outliner's creation order is saved with the entities (scene format v16, ADR-12507).
    crate::outliner_columns::stamp_creation_ordinals(world, open.id);
    // A running sequence preview's values never reach the file (ADR-9710).
    let mut level =
        crate::seq_tracks::with_preview_lifted(world, |world| snapshot_saved_level(world, open.id))
            .map_err(|e| format!("{}", e))?;
    keep_layer_binding(world, open.id, &mut level.scene);
    keep_nav_cook(world, open.id, &mut level.scene);
    if is_level_dir(path) {
        // Only the editor's dirty set is written when the tracking is complete for this
        // directory; otherwise every entity file whose bytes changed (spec 37 § 3.4, ADR-7203).
        // Empty outliner folders live in session state rather than an undo-tracked resource, so
        // include the header whenever its saved `LevelFolders` differs from disk (ADR-12507).
        // Existing directories preserve their recorded `entity_naming`; newly created directories
        // follow `vcs.level_entity_files` (ADR-14901).
        let naming =
            crate::level_storage::naming_for_level_dir_save(world, path).map_err(|e| e.to_string())?;
        // Placed effect-input overrides are a header resource (ADR-15125). The feed marks that
        // header; the compare still writes it when the change tick was already consumed.
        match dir_dirty {
            Some(mut dirty) => {
                // Only guids the snapshot still contains. A dirty guid absent from the
                // scene deletes its file, so a stamped entity the snapshot does not write
                // must stay out of the set.
                let saved: std::collections::BTreeSet<Guid> =
                    level.scene.entities.iter().map(|entity| entity.guid).collect();
                dirty.entities.extend(stamped.intersection(&saved).copied());
                if !dirty.header
                    && (header_folders_changed(path, &level.scene)
                        || header_effect_inputs_changed(path, &level.scene))
                {
                    dirty.header = true;
                }
                regia_scene::level_dir::write_level_dir_using(
                    path,
                    &level.scene,
                    Some(&dirty),
                    naming,
                    change_file,
                )
            }
            None => {
                regia_scene::level_dir::write_level_dir_using(path, &level.scene, None, naming, change_file)
            }
        }
        .map_err(|e| format!("{e}"))?;
        return Ok(());
    }
    let text = level.to_ron_string().map_err(|e| format!("{}", e))?;
    // At its own path, a level with layers in their own files writes each member to its layer
    // file (only the files whose bytes changed); any other path (an autosave's recovery copy, a
    // save-as) gets the whole level (ADR-7792).
    let separated = own_separated_layers(world, open, path);
    if separated.is_empty() {
        write_atomic(path, text.as_bytes())?;
    } else {
        regia_scene::layer_file::write_split_level_using(
            path,
            &text,
            &separated,
            &regia_scene::layer_file::SplitTarget::All,
            false,
            change_file,
        )
        .map_err(|e| format!("{e}"))?;
    }
    Ok(())
}

/// Whether `scene`'s saved [`regia_scene::level_folders::LevelFolders`] differs from the
/// `level.ron` header on disk under `path` (or the header cannot be read or parsed).
fn header_folders_changed(path: &Path, scene: &regia_scene::prelude::SceneFile) -> bool {
    let want = match regia_scene::level_folders::LevelFolders::from_scene(scene) {
        None => None,
        Some(Ok(folders)) => Some(folders),
        Some(Err(_)) => return true,
    };
    let header_path = path.join(regia_scene::level_dir::HEADER_FILE);
    let Ok(text) = regia_agent::confined_fs::read_to_string(&header_path) else {
        return true;
    };
    let Ok(header) = regia_scene::level_dir::parse_header(&header_path, &text) else {
        return true;
    };
    let on_disk = match header
        .resources
        .get(regia_scene::level_folders::LEVEL_FOLDERS_PATH)
    {
        None => None,
        Some(raw) => match ron::from_str::<regia_scene::level_folders::LevelFolders>(raw.get_ron()) {
            Ok(folders) => Some(folders),
            Err(_) => return true,
        },
    };
    want != on_disk
}

/// Whether `scene`'s saved [`regia_scene::effect_inputs::LevelEffectInputs`] differs from the
/// `level.ron` header on disk under `path` (or the header cannot be read or parsed).
///
/// The dirty feed marks the header from the resource's change tick. This compare still writes
/// the header when that tick was already consumed, so a directory save does not leave the
/// overrides only in the session.
fn header_effect_inputs_changed(path: &Path, scene: &regia_scene::prelude::SceneFile) -> bool {
    use regia_scene::effect_inputs::{LEVEL_EFFECT_INPUTS_PATH, LevelEffectInputs};
    let want = match LevelEffectInputs::from_scene(scene) {
        None => None,
        Some(Ok(level)) => Some(level),
        Some(Err(_)) => return true,
    };
    let header_path = path.join(regia_scene::level_dir::HEADER_FILE);
    let Ok(text) = regia_agent::confined_fs::read_to_string(&header_path) else {
        return true;
    };
    let Ok(header) = regia_scene::level_dir::parse_header(&header_path, &text) else {
        return true;
    };
    let on_disk = match header.resources.get(LEVEL_EFFECT_INPUTS_PATH) {
        None => None,
        Some(raw) => match ron::from_str::<LevelEffectInputs>(raw.get_ron()) {
            Ok(level) => Some(level),
            Err(_) => return true,
        },
    };
    want != on_disk
}

/// The layers of `open` stored in their own files when `path` is its own path.
fn own_separated_layers(
    world: &mut World,
    open: &OpenLevel,
    path: &Path,
) -> std::collections::BTreeSet<String> {
    if open.path.as_deref() != Some(path) {
        return Default::default();
    }
    sync_open_levels(world);
    world
        .get_resource::<OpenLevels>()
        .and_then(|model| model.separated.get(&open.id).cloned())
        .unwrap_or_default()
}

/// A snapshot carries the level's settings but not its layer binding (`LevelLayers`): the
/// binding is the one the level was loaded with (its [`LevelLibrary`] copy, the same source
/// play-in-editor uses), so a save writes it back instead of dropping it (ADR-7203).
pub fn keep_layer_binding(world: &World, level: LevelId, scene: &mut regia_scene::prelude::SceneFile) {
    let key = regia_scene::layers::LEVEL_LAYERS_PATH;
    if scene.resources.contains_key(key) {
        return;
    }
    if let Some(binding) = world
        .get_resource::<LevelLibrary>()
        .and_then(|library| library.get(level))
        .and_then(|loaded| loaded.scene.resources.get(key).cloned())
    {
        scene.resources.insert(key.to_string(), binding);
    }
}

/// A snapshot carries level settings but not `LevelStreaming`. The library copy is the one the
/// level was loaded with, so a save writes that raw text back. When the library has no copy, the
/// world resource is written only if streaming is on or a nav cook is set, so a stray default is
/// not invented (ADR-8431).
pub(crate) fn keep_nav_cook(world: &World, level: LevelId, scene: &mut regia_scene::prelude::SceneFile) {
    let key = regia_scene::streaming::LevelStreaming::type_path();
    if scene.resources.contains_key(key) {
        return;
    }
    if let Some(raw) = world
        .get_resource::<LevelLibrary>()
        .and_then(|library| library.get(level))
        .and_then(|loaded| loaded.scene.resources.get(key).cloned())
    {
        scene.resources.insert(key.to_string(), raw);
        return;
    }
    let Some(streaming) = world.get_resource::<regia_scene::streaming::LevelStreaming>() else {
        return;
    };
    if streaming.nav.is_none() && !streaming.enabled {
        return;
    }
    let Some(registry) = world.get_resource::<AppTypeRegistry>().cloned() else {
        return;
    };
    let registry = registry.read();
    let mut codec = ReflectCodec::new(&registry);
    let Ok(text) = codec.to_ron_typed(streaming.as_partial_reflect()) else {
        return;
    };
    let Ok(raw) = ron::value::RawValue::from_ron(text.trim_end()) else {
        return;
    };
    scene.resources.insert(key.to_string(), raw.to_owned());
}

/// A save to the open level's own path makes that path clean: the dirty set starts over. A save
/// elsewhere (an autosave's recovery copy, a save-as before the open path moves) leaves the
/// tracking alone.
fn restart_tracking_after_save(world: &mut World, open: &OpenLevel, path: &Path) {
    let own = open.path.as_deref().is_some_and(|own| {
        regia_scene::level_dir::level_paths(own).1 == regia_scene::level_dir::level_paths(path).1
    });
    if own {
        crate::level_dirty::begin_tracking(world, open.id, path);
        crate::level_dirty::mark_level_documents_saved(world, open.id);
    }
}

/// The level as it is saved: [`snapshot_level`] without the `EditorOnly` and `GltfEditorOnly`
/// entities and their descendants (`specs/19` § 1, [`crate::editor_only`]), with the Outliner's
/// empty folders ([`crate::outliner_folders::keep_saved_folders`], scene format v16) and the
/// placed effect-input overrides (`keep_saved_effect_inputs`).
///
/// Roots of a level opened beside the host that hang under that open's session frame are detached
/// for the snapshot and reattached after it, including when the snapshot fails, so the file keeps
/// their local transforms and the frame is not written (ADR-10467).
///
/// # Errors
/// When the snapshot fails.
pub fn snapshot_saved_level(
    world: &mut World,
    id: LevelId,
) -> Result<Level, regia_scene::spawn::SceneSpawnError> {
    let detached = detach_beside_roots(world, id);
    let result = snapshot_level(world, id);
    reattach_beside_roots(world, &detached);
    let mut level = result?;
    crate::editor_only::strip_scene(world, &mut level.scene);
    crate::outliner_folders::keep_saved_folders(world, &mut level.scene);
    crate::vfx_editor::input_agent::keep_saved_effect_inputs(world, &mut level.scene);
    Ok(level)
}

/// Saves the level and what the terrain tool edited: the re-cooked tiles of sculpted terrains,
/// the holes and the painted layer weights next to the level
/// ([`crate::terrain_tool::save_terrain_files`]). Every save a user asks for goes through here;
/// only the autosave stays [`save_level_file`] (it is a recovery copy of the level, and must not
/// touch the cooked heightfield or the level's holes).
///
/// # Errors
/// When the level or a terrain file cannot be written, or a prefab is open, in place or on its own
/// ([`crate::prefab_edit::level_save_refusal`]; nothing is written).
pub fn save_level_and_terrain(
    world: &mut World,
    open: &OpenLevel,
    path: &Path,
) -> Result<crate::terrain_tool::TerrainFilesSaved, String> {
    save_level_parts(world, open, path, false).map(|parts| parts.terrain)
}

/// Results of publishing the level and all its edited sidecars.
pub struct LevelSave {
    /// Terrain files and tiles committed alongside the level.
    pub terrain: crate::terrain_tool::TerrainFilesSaved,
    /// Path of the dirty tile map included in this save.
    pub tilemap: Option<PathBuf>,
}

impl LevelSave {
    /// Marks the level undo stack saved and describes the saved tile map for the status bar.
    pub fn mark_saved(&self, world: &mut World) -> String {
        world
            .get_resource_or_insert_with::<crate::command::UndoStack>(crate::command::UndoStack::new)
            .mark_saved();
        self.tilemap
            .as_ref()
            .map_or_else(String::new, |path| format!(" and {}", path.display()))
    }
}

/// Saves the level, terrain and dirty tile map in the same guarded revision.
pub fn save_level_documents(world: &mut World, open: &OpenLevel, path: &Path) -> Result<LevelSave, String> {
    save_level_parts(world, open, path, true)
}

fn save_level_parts(
    world: &mut World,
    open: &OpenLevel,
    path: &Path,
    include_tilemap: bool,
) -> Result<LevelSave, String> {
    crate::guarded_save::precheck(world).map_err(|e| e.to_string())?;
    // A prefab open in place: the level in the world carries the session's state (ADR-7835).
    if let Some(refusal) = crate::prefab_edit::level_save_refusal(world) {
        return Err(refusal.to_string());
    }
    // A level file someone else locks (git LFS) is never overwritten (ADR-7864).
    crate::vcs::locks::guard_level_save(world, path)?;
    // Extensions write the edits they hold outside the world first, so the file holds them
    // (ADR-14939); a failing flush is logged and does not stop the save.
    let _ = crate::extension::document_hooks::flush_all(world);
    let session = world
        .get_resource::<crate::guarded_save::ProjectSession>()
        .cloned();
    let guarded = session.as_ref().filter(|session| session.authored_target(path));
    let mut saved = crate::guarded_save::capture(guarded, || {
        write_level_files(world, open, path)?;
        let terrain = crate::terrain_tool::save_terrain_files(world, path)?;
        let tilemap = if include_tilemap && guarded.is_some() {
            crate::mode2d::stage_dirty_tilemap(world)
                .map_err(|e| format!("tile map save failed: {e}"))?
                .map(|(path, _)| path)
        } else {
            None
        };
        Ok::<_, String>(LevelSave { terrain, tilemap })
    })?;
    if saved.tilemap.is_some() {
        crate::mode2d::mark_tilemap_saved(world);
    } else if include_tilemap && guarded.is_none() {
        saved.tilemap = crate::mode2d::save_dirty_tilemap(world)
            .map_err(|e| format!("tile map save failed: {e}"))?
            .map(|(path, _)| path);
    }
    restart_tracking_after_save(world, open, path);
    crate::extension::document_hooks::save_states(world, path);
    // The save keeps a version in the project's history (ADR-7928).
    crate::version_history::note_level_saved(world, open, path);
    // The save trigger of the asset validators: a queue insert; the run happens on a later tick.
    crate::save_validation::note_saved(world, path);
    crate::extension::events::level_saved(world, path);
    Ok(saved)
}

/// Saves the edited level and its sidecars into a new project after a revision conflict.
pub(crate) fn save_level_copy(world: &mut World, dest: &Path) -> Result<u64, String> {
    let session = world
        .get_resource::<crate::guarded_save::ProjectSession>()
        .cloned()
        .ok_or("no open project")?;
    let changes = level_changes(world, &session)?;
    session.save_as(dest, &changes).map_err(String::from)
}

/// The project files a save of the open level and its sidecars would write, by project path. Writes nothing.
pub(crate) fn level_changes(
    world: &mut World,
    session: &crate::guarded_save::ProjectSession,
) -> Result<std::collections::BTreeMap<String, Option<Vec<u8>>>, String> {
    let open = world
        .get_resource::<OpenLevel>()
        .cloned()
        .ok_or("no open level")?;
    let path = open
        .path
        .clone()
        .unwrap_or_else(|| session.root().join("assets/levels/untitled.level.ron"));
    let (_, changes) = crate::guarded_save::collect(session, || {
        write_level_files(world, &open, &path)?;
        crate::terrain_tool::save_terrain_files(world, &path)?;
        crate::mode2d::stage_tilemap_copy(world).map_err(|e| e.to_string())?;
        Ok::<_, String>(())
    })?;
    Ok(changes)
}

/// Makes the user entities that belong to no level members of the open level `level` before it
/// is snapshotted ([`crate::visibility::adopt_into_level`], ADR-7382): an entity the runtime
/// methods `scene.spawn` / `scene.spawn_primitive` made is saved by the next save and autosave
/// whether or not a shell frame ran in between. Nothing happens in prefab edit mode (the open
/// level is the mode's scratch level; the prefab's contents are no level's) or when `level` is not
/// the current level. The sequence players the Sequence Curves panel opened stay out: they are
/// that panel's documents, saved to their own `.seq.ron`. Returns how many were adopted.
pub fn adopt_runtime_spawns(world: &mut World, level: LevelId) -> usize {
    if crate::prefab_edit::in_prefab_mode(world) {
        return 0;
    }
    let current = world
        .get_resource::<LevelManager>()
        .and_then(LevelManager::current);
    if current != Some(level) {
        return 0;
    }
    let keep = crate::seq_autosave::document_players(world);
    crate::visibility::adopt_into_level(world, level, &keep)
}

/// Whether `path` names a level in the directory form.
#[must_use]
pub fn is_level_dir(path: &Path) -> bool {
    path.to_string_lossy()
        .ends_with(regia_scene::level_dir::LEVEL_DIR_SUFFIX)
}

fn change_file(path: &Path, bytes: Option<&[u8]>) -> std::io::Result<()> {
    match bytes {
        Some(bytes) => write_atomic(path, bytes),
        None => crate::guarded_save::remove_file(path),
    }
    .map_err(std::io::Error::other)
}

/// Writes bytes atomically: temp file in the same directory, then rename. This is the
/// shared [`crate::atomic_write`] helper: a failed save (full disk, held or read-only
/// destination on Windows) never leaves a stale temp and a read-only destination is
/// cleared and retried instead of failing every save.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    crate::atomic_write::write_atomic(path, bytes)
}

// ---------------------------------------------------------------------------------------------
// Several open levels (`docs/specs/37-per-entity-levels-layers-instances.md` § 12, ADR-7792)

/// What an open document is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentKind {
    /// The host level (File ▸ Open; `OpenLevel`).
    Host,
    /// A level opened beside the host (additively).
    Level,
    /// A layer of an open level stored in its own file (`<level>.<layer>.layer.ron`).
    Layer(String),
}

/// One open document: a level or a layer file, with its own dirty state and Save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LevelDocument {
    /// The document id commands are tagged with: a level's own id, or [`layer_document_id`].
    pub id: u128,
    /// The level the document belongs to.
    pub level: LevelId,
    /// The level's path (`None` for an untitled host).
    pub path: Option<PathBuf>,
    /// What it is.
    pub kind: DocumentKind,
}

impl LevelDocument {
    /// The file a Save of this document writes.
    #[must_use]
    pub fn file(&self) -> Option<PathBuf> {
        let path = self.path.as_deref()?;
        Some(match &self.kind {
            DocumentKind::Layer(layer) => regia_scene::layer_file::layer_file_path(path, layer),
            _ => path.to_path_buf(),
        })
    }

    /// The id as text (a guid spelling), as the agent methods show it.
    #[must_use]
    pub fn id_text(&self) -> String {
        Guid::from_u128(self.id).to_string()
    }
}

/// The documents open beside the host and the active level (ADR-7792).
#[derive(regia_ecs::prelude::Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenLevels {
    /// Levels opened beside the host, in open order.
    pub extra: Vec<(LevelId, PathBuf)>,
    /// Where new entities go; `None` is the host.
    pub active: Option<LevelId>,
    /// Per open level, its layers stored in their own files.
    pub separated: std::collections::BTreeMap<LevelId, std::collections::BTreeSet<String>>,
    /// The host this model was last synchronized with.
    host: Option<(LevelId, Option<PathBuf>)>,
}

/// An error of the open-levels operations: a lowercase reason code and a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LevelsError {
    /// `no_host_level`, `level_already_open`, `level_not_open`, `host_level`, `level_dirty`,
    /// `level_untitled`, `layer_unknown`, `layer_not_separated`, `layer_file_needs_file_form`,
    /// `document_unknown` or a level reader's reason.
    pub code: &'static str,
    /// What happened.
    pub message: String,
}

impl From<crate::guarded_save::SaveError> for LevelsError {
    fn from(err: crate::guarded_save::SaveError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

impl LevelsError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for LevelsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// The document id of `layer` of `level`: FNV-1a (128-bit) of the level id's bytes and the
/// layer name, stable across sessions.
#[must_use]
pub fn layer_document_id(level: LevelId, layer: &str) -> u128 {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET;
    for byte in level.0.as_u128().to_le_bytes().iter().chain(layer.as_bytes()) {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// The separated layers of the level stored at `path` (none for the directory form, which the
/// editor never splits, or an unreadable directory).
fn separated_on_disk(path: &Path) -> std::collections::BTreeSet<String> {
    if is_level_dir(path) {
        return Default::default();
    }
    regia_scene::layer_file::separated_layers(path).unwrap_or_default()
}

/// Brings [`OpenLevels`] in line with the world: a new host (File ▸ Open, New) drops the levels
/// that are no longer loaded and reads the host's layer files; a level the manager unloaded leaves
/// the list and its session frame goes with it (ADR-10467). Cheap when nothing changed (no file
/// access).
pub fn sync_open_levels(world: &mut World) {
    let host = world
        .get_resource::<OpenLevel>()
        .map(|open| (open.id, open.path.clone()));
    let loaded: std::collections::BTreeSet<LevelId> = world
        .get_resource::<LevelManager>()
        .map(|manager| manager.levels().map(|(id, _)| id).collect())
        .unwrap_or_default();
    let mut model = world.remove_resource::<OpenLevels>().unwrap_or_default();
    if model.host != host {
        model.separated.clear();
        if let Some((id, Some(path))) = &host {
            model.separated.insert(*id, separated_on_disk(path));
        }
        model.host = host.clone();
    }
    model.extra.retain(|(id, _)| loaded.contains(id));
    let keep: std::collections::BTreeSet<LevelId> = model
        .extra
        .iter()
        .map(|(id, _)| *id)
        .chain(host.as_ref().map(|(id, _)| *id))
        .collect();
    model.separated.retain(|id, _| keep.contains(id));
    if model.active.is_some_and(|active| !keep.contains(&active)) {
        model.active = None;
    }
    world.insert_resource(model);
    reap_closed_beside_sessions(world, &loaded);
}

/// Every open document: the host, its layer files, then each level opened beside it and its
/// layer files.
pub fn documents(world: &mut World) -> Vec<LevelDocument> {
    sync_open_levels(world);
    let Some(host) = world.get_resource::<OpenLevel>().cloned() else {
        return Vec::new();
    };
    let model = world.get_resource::<OpenLevels>().cloned().unwrap_or_default();
    let mut out = Vec::new();
    let levels = std::iter::once((host.id, host.path.clone(), DocumentKind::Host)).chain(
        model
            .extra
            .iter()
            .map(|(id, path)| (*id, Some(path.clone()), DocumentKind::Level)),
    );
    for (level, path, kind) in levels {
        out.push(LevelDocument {
            id: level.0.as_u128(),
            level,
            path: path.clone(),
            kind,
        });
        for layer in model.separated.get(&level).into_iter().flatten() {
            out.push(LevelDocument {
                id: layer_document_id(level, layer),
                level,
                path: path.clone(),
                kind: DocumentKind::Layer(layer.clone()),
            });
        }
    }
    out
}

/// The level new entities land in: the active level while it is open, else the current (host)
/// level.
#[must_use]
pub fn spawn_target_level(world: &World) -> Option<LevelId> {
    let manager = world.get_resource::<LevelManager>();
    let active = world
        .get_resource::<OpenLevels>()
        .and_then(|model| model.active)
        .filter(|active| manager.is_some_and(|m| m.state(*active).is_some()));
    active.or_else(|| manager.and_then(LevelManager::current))
}

/// File meters a new root should store for a viewport point.
///
/// `point` is in the same space as a host root (the editor camera's target, or
/// `editor.create_entity`'s `translation`). When the level that root will join is open beside
/// the host under a session frame, that frame already carries the placement, so the file stores
/// the point in the frame's space. The root then draws at `point`, and a save writes the offset.
/// Any other level stores `point` unchanged (ADR-10648).
#[must_use]
pub(crate) fn file_meters_of_viewport_point(
    world: &World,
    point: regia_core::math::Vec3,
) -> regia_core::math::Vec3 {
    let Some(level) = spawn_target_level(world) else {
        return point;
    };
    let Some(frame) = world
        .get_resource::<BesideLevelSessions>()
        .and_then(|sessions| sessions.sessions.get(&level).map(|session| session.frame))
    else {
        return point;
    };
    if world.get_entity(frame).is_err() {
        return point;
    }
    let affine = crate::hierarchy_ops::world_affine(world, frame);
    // A collapsed axis has no inverse; keep the viewport point rather than write NaN.
    if affine.matrix3.determinant().abs() <= 1e-12 {
        return point;
    }
    let local = affine.inverse().transform_point3(point);
    if local.is_finite() { local } else { point }
}

/// Session parent of a level opened beside the host at the host's one inline placement of it
/// (ADR-10467). Not a level member, so unloading that level leaves it and the close despawns it.
/// No entity guid, so a save never writes it. Not editor-only (that strips descendants) and not
/// the prefab edit frame (prefab edit queries every one of those as the session's frame).
#[derive(Component, Clone, Copy, Debug)]
struct BesideLevelFrame;

/// An inline copy hidden for as long as the level it came from is open beside the host.
#[derive(Clone, Copy, Debug)]
struct HiddenPlacedMember {
    entity: Entity,
    had_editor_hidden: bool,
    visibility: Option<regia_scene::components::Visibility>,
}

/// One beside-open whose roots sit under a session frame.
#[derive(Clone, Debug)]
struct BesideSession {
    frame: Entity,
    /// Instances given a stand-in `PlacedSpawned` so the next inline fill does not spawn a second copy.
    suppressed: Vec<Entity>,
    hidden: Vec<HiddenPlacedMember>,
}

/// Session frames of levels opened beside the host, keyed by the opened level (ADR-10467).
/// Not a field of [`OpenLevels`]: adding one would break every struct literal of that resource.
#[derive(Resource, Clone, Debug, Default)]
struct BesideLevelSessions {
    sessions: std::collections::BTreeMap<LevelId, BesideSession>,
}

/// Whether `entity` is the session frame of a level opened beside the host at the host's one
/// inline placement of that level (ADR-10467).
///
/// The frame is editor-internal. The Outliner lists its children, the opened level's roots, as
/// roots, the same way it lists an in-place prefab frame's children.
#[must_use]
pub(crate) fn is_beside_level_frame(world: &World, entity: Entity) -> bool {
    world.get::<BesideLevelFrame>(entity).is_some()
}

/// Host-level inline placements of `opened`, in entity order.
fn inline_host_placements(world: &mut World, host: LevelId, opened: LevelId) -> Vec<Entity> {
    let mut query = QueryState::<(
        Entity,
        &regia_scene::placed::PlacedLevel,
        &regia_scene::prelude::LevelMember,
    )>::new(world);
    let mut found: Vec<Entity> = query
        .iter(world)
        .filter(|(_, placed, member)| {
            member.level() == host
                && placed.mode == regia_scene::placed::PlacedMode::Inline
                && placed.level_id() == Some(opened)
        })
        .map(|(entity, _, _)| entity)
        .collect();
    found.sort_unstable();
    found
}

/// Members of `level` whose parent is missing or belongs to another level: the roots a session
/// frame should carry.
fn opened_level_roots(world: &mut World, level: LevelId) -> Vec<Entity> {
    let mut query = QueryState::<(Entity, &regia_scene::prelude::LevelMember, Option<&ChildOf>)>::new(world);
    let mut roots = Vec::new();
    for (entity, member, parent) in query.iter(world) {
        if member.level() != level {
            continue;
        }
        let parent_in_level = parent.is_some_and(|link| {
            world
                .get::<regia_scene::prelude::LevelMember>(link.parent())
                .is_some_and(|member| member.level() == level)
        });
        if !parent_in_level {
            roots.push(entity);
        }
    }
    roots.sort_unstable();
    roots
}

/// Stops the host's inline copy of `opened` drawing beside the level that is now open.
///
/// No `PlacedSpawned` yet: insert a stand-in so the next fill skips the instance, and remember it
/// so the close takes the stand-in off. The stand-in carries [`regia_scene::placed::PlacedFillStandIn`]
/// so Break refuses it: `PlacedSpawned` alone is what Break treats as a filled inline instance,
/// and with no members that despawns the placement (ADR-10522). Already filled: hide that copy
/// (it is host content, with derived guids) and remember what was added so a break or the close
/// puts it back.
fn suppress_inline_copy(
    world: &mut World,
    instance: Entity,
    opened: LevelId,
) -> (Vec<Entity>, Vec<HiddenPlacedMember>) {
    if world
        .get::<regia_scene::placed::PlacedSpawned>(instance)
        .is_none()
    {
        if let Ok(mut entity) = world.get_entity_mut(instance) {
            entity.insert((
                regia_scene::placed::PlacedSpawned {
                    level: opened,
                    mode: regia_scene::placed::PlacedMode::Inline,
                    entities: 0,
                },
                regia_scene::placed::PlacedFillStandIn,
            ));
        }
        return (vec![instance], Vec::new());
    }
    let members: Vec<Entity> = {
        let mut query = QueryState::<(Entity, &regia_scene::placed::PlacedMember)>::new(world);
        query
            .iter(world)
            .filter(|(_, member)| member.instance == instance)
            .map(|(entity, _)| entity)
            .collect()
    };
    let mut hidden = Vec::with_capacity(members.len());
    for entity in members {
        let had_editor_hidden = world.get::<crate::visibility::EditorHidden>(entity).is_some();
        let visibility = world.get::<regia_scene::components::Visibility>(entity).copied();
        if let Ok(mut entry) = world.get_entity_mut(entity) {
            entry.insert((
                crate::visibility::EditorHidden,
                regia_scene::components::Visibility::Hidden,
            ));
        }
        hidden.push(HiddenPlacedMember {
            entity,
            had_editor_hidden,
            visibility,
        });
    }
    (Vec::new(), hidden)
}

/// Parents `opened`'s roots under a frame at `instance`'s world transform: the host's one inline
/// placement of that level, or the one the open named. `None` leaves the level at its own
/// coordinates. With a frame, every one of `placements` (the host's inline placements of the
/// level) has its inline copy held back for the session, so no copy draws beside the open level.
fn attach_beside_placement(
    world: &mut World,
    instance: Option<Entity>,
    placements: &[Entity],
    opened: LevelId,
) {
    let Some(instance) = instance else {
        return;
    };
    let affine = crate::hierarchy_ops::world_affine(world, instance);
    let roots = opened_level_roots(world, opened);
    let frame = world
        .spawn((
            regia_scene::prelude::Transform::from_affine(affine),
            BesideLevelFrame,
            crate::visibility::EditorHidden,
        ))
        .id();
    for root in &roots {
        if let Ok(mut entity) = world.get_entity_mut(*root) {
            entity.insert(ChildOf(frame));
        }
    }
    let mut suppressed = Vec::new();
    let mut hidden = Vec::new();
    let held_back = if placements.contains(&instance) {
        placements.to_vec()
    } else {
        vec![instance]
    };
    for placement in held_back {
        let (held, covered) = suppress_inline_copy(world, placement, opened);
        suppressed.extend(held);
        hidden.extend(covered);
    }
    let mut sessions = world.remove_resource::<BesideLevelSessions>().unwrap_or_default();
    sessions.sessions.insert(
        opened,
        BesideSession {
            frame,
            suppressed,
            hidden,
        },
    );
    world.insert_resource(sessions);
    // After the session exists, so a root spawned while this level is open (the shape
    // `editor.create_entity` inserts) is parented under the frame without baking the
    // placement into its stored translation (ADR-10522). The create path stores a viewport
    // point as file meters in this frame first (ADR-10648).
    install_beside_observers(world);
}

/// Installed once, on the first beside-open that has a session frame.
#[derive(Resource, Default)]
struct BesideObserversInstalled;

fn install_beside_observers(world: &mut World) {
    if world.contains_resource::<BesideObserversInstalled>() {
        return;
    }
    world.init_resource::<BesideObserversInstalled>();
    world.add_observer(parent_new_beside_root);
    world.add_observer(drop_session_hide_when_membership_ends);
    world.add_observer(hide_refilled_placed_member);
}

/// A `LevelMember` added while its level is open beside the host, and not already under that
/// level, hangs under the session frame. The stored translation is the file coordinate.
fn parent_new_beside_root(on: On<Add<regia_scene::prelude::LevelMember>>, mut commands: Commands) {
    let entity = on.event().entity;
    commands.queue(move |world: &mut World| {
        parent_beside_root(world, entity);
    });
}

fn parent_beside_root(world: &mut World, entity: Entity) {
    let Some(level) = world
        .get::<regia_scene::prelude::LevelMember>(entity)
        .map(|member| member.level())
    else {
        return;
    };
    let Some(frame) = world
        .get_resource::<BesideLevelSessions>()
        .and_then(|sessions| sessions.sessions.get(&level).map(|session| session.frame))
    else {
        return;
    };
    if world.get_entity(frame).is_err() {
        return;
    }
    // Already under the frame, or under another member of this level: leave it. A root, or an
    // entity whose parent is outside the level, is what `opened_level_roots` carries at open.
    // Copy the parent out first: the member lookup needs the world while the link is live.
    let parent = world.get::<ChildOf>(entity).map(ChildOf::parent);
    let parent_in_level = parent.is_some_and(|parent| {
        parent == frame
            || world
                .get::<regia_scene::prelude::LevelMember>(parent)
                .is_some_and(|member| member.level() == level)
    });
    if parent_in_level {
        return;
    }
    if let Ok(mut entry) = world.get_entity_mut(entity) {
        entry.insert(ChildOf(frame));
    }
}

/// A member of an inline copy spawned while its level is open beside the host joins the session
/// hide. Undo of a filled break despawns the members the open recorded, respawns the instance
/// and fills it; those new members would otherwise draw beside the level that is still open
/// (ADR-10648).
fn hide_refilled_placed_member(on: On<Add<regia_scene::placed::PlacedMember>>, mut commands: Commands) {
    let entity = on.event().entity;
    commands.queue(move |world: &mut World| {
        hide_copy_member(world, entity);
    });
}

/// Hides every inline-copy member of a level that is open beside the host, recording the
/// visibility a later break puts back. A member already recorded is left as it is.
pub(crate) fn cover_open_beside_copies(world: &mut World) {
    let open: Vec<LevelId> = world
        .get_resource::<BesideLevelSessions>()
        .map(|sessions| sessions.sessions.keys().copied().collect())
        .unwrap_or_default();
    if open.is_empty() {
        return;
    }
    let members: Vec<Entity> = {
        let mut query = QueryState::<(Entity, &regia_scene::placed::PlacedMember)>::new(world);
        query
            .iter(world)
            .filter(|(_, member)| {
                world
                    .get::<regia_scene::placed::PlacedLevel>(member.instance)
                    .and_then(regia_scene::placed::PlacedLevel::level_id)
                    .is_some_and(|level| open.contains(&level))
            })
            .map(|(entity, _)| entity)
            .collect()
    };
    for entity in members {
        hide_copy_member(world, entity);
    }
}

/// Records `entity` on the session of the level its instance places, then hides it. No session,
/// or a member that session already recorded, leaves the entity alone.
fn hide_copy_member(world: &mut World, entity: Entity) {
    let Some(instance) = world
        .get::<regia_scene::placed::PlacedMember>(entity)
        .map(|member| member.instance)
    else {
        return;
    };
    let Some(opened) = world
        .get::<regia_scene::placed::PlacedLevel>(instance)
        .and_then(regia_scene::placed::PlacedLevel::level_id)
    else {
        return;
    };
    let had_editor_hidden = world.get::<crate::visibility::EditorHidden>(entity).is_some();
    let visibility = world.get::<regia_scene::components::Visibility>(entity).copied();
    let recorded = {
        let Some(mut sessions) = world.get_resource_mut::<BesideLevelSessions>() else {
            return;
        };
        let Some(session) = sessions.sessions.get_mut(&opened) else {
            return;
        };
        if session.hidden.iter().any(|row| row.entity == entity) {
            true
        } else {
            session.hidden.push(HiddenPlacedMember {
                entity,
                had_editor_hidden,
                visibility,
            });
            false
        }
    };
    if recorded {
        return;
    }
    if let Ok(mut entry) = world.get_entity_mut(entity) {
        entry.insert((
            crate::visibility::EditorHidden,
            regia_scene::components::Visibility::Hidden,
        ));
    }
}

/// Break removes [`regia_scene::placed::PlacedMember`] and leaves the session hide. `Visibility`
/// is reflected, so a host save would write `Hidden`. Restore what the open recorded. A despawn
/// (`new_archetype` is absent) is taking the entity away; there is nothing to put back.
fn drop_session_hide_when_membership_ends(
    on: On<Remove<regia_scene::placed::PlacedMember>>,
    mut commands: Commands,
) {
    if on.trigger().new_archetype.is_none() {
        return;
    }
    let entity = on.event().entity;
    commands.queue(move |world: &mut World| {
        restore_broken_member(world, entity);
    });
}

fn restore_broken_member(world: &mut World, entity: Entity) {
    let hidden = {
        let Some(mut sessions) = world.get_resource_mut::<BesideLevelSessions>() else {
            return;
        };
        let mut found = None;
        for session in sessions.sessions.values_mut() {
            if let Some(index) = session.hidden.iter().position(|row| row.entity == entity) {
                found = Some(session.hidden.remove(index));
                break;
            }
        }
        found
    };
    if let Some(hidden) = hidden {
        restore_hidden_member(world, &hidden);
    }
}

/// Drops `level`'s session frame, unhides the inline copy it covered, and takes off a stand-in
/// fill marker so the placement can fill again.
fn end_beside_session(world: &mut World, level: LevelId) {
    let Some(mut sessions) = world.remove_resource::<BesideLevelSessions>() else {
        return;
    };
    let Some(session) = sessions.sessions.remove(&level) else {
        world.insert_resource(sessions);
        return;
    };
    world.insert_resource(sessions);
    if world.get_entity(session.frame).is_ok() {
        release_frame_children(world, session.frame);
        if let Ok(frame) = world.get_entity_mut(session.frame) {
            frame.despawn();
        }
    }
    for instance in session.suppressed {
        let Ok(mut entity) = world.get_entity_mut(instance) else {
            continue;
        };
        let ours = entity
            .get::<regia_scene::placed::PlacedSpawned>()
            .copied()
            .is_some_and(|spawned| {
                spawned.level == level
                    && spawned.mode == regia_scene::placed::PlacedMode::Inline
                    && spawned.entities == 0
            });
        if ours {
            entity.remove::<(
                regia_scene::placed::PlacedSpawned,
                regia_scene::placed::PlacedFillStandIn,
            )>();
        }
    }
    for hidden in session.hidden {
        restore_hidden_member(world, &hidden);
    }
}

/// Puts back the visibility a beside-open hid, and drops the editor hide when this open added it.
fn restore_hidden_member(world: &mut World, hidden: &HiddenPlacedMember) {
    let Ok(mut entity) = world.get_entity_mut(hidden.entity) else {
        return;
    };
    if !hidden.had_editor_hidden {
        entity.remove::<crate::visibility::EditorHidden>();
    }
    match hidden.visibility {
        Some(visibility) => {
            entity.insert(visibility);
        }
        None => {
            entity.remove::<regia_scene::components::Visibility>();
        }
    }
}

/// Unparents whatever still hangs under `frame` (a persistent member the unload kept) without
/// changing its local transform, then the caller despawns the frame.
fn release_frame_children(world: &mut World, frame: Entity) {
    let children: Vec<Entity> = world
        .get::<Children>(frame)
        .map(|children| children.iter().collect())
        .unwrap_or_default();
    for child in children {
        if let Ok(mut entity) = world.get_entity_mut(child) {
            entity.remove::<ChildOf>();
        }
    }
}

/// Drops session frames whose level is no longer loaded. `Replace` opens do not go through
/// `sync_open_levels`, and a frame is not a level member, so the unload would leave it.
fn reap_unloaded_beside_sessions(world: &mut World) {
    let loaded = world
        .get_resource::<LevelManager>()
        .map(|manager| manager.levels().map(|(id, _)| id).collect())
        .unwrap_or_default();
    reap_closed_beside_sessions(world, &loaded);
}

/// Removes the session frames of levels the manager no longer has loaded.
fn reap_closed_beside_sessions(world: &mut World, loaded: &std::collections::BTreeSet<LevelId>) {
    let stale: Vec<LevelId> = world
        .get_resource::<BesideLevelSessions>()
        .map(|sessions| {
            sessions
                .sessions
                .keys()
                .copied()
                .filter(|level| !loaded.contains(level))
                .collect()
        })
        .unwrap_or_default();
    for level in stale {
        end_beside_session(world, level);
    }
}

/// Detaches `level`'s roots from their session frame so a snapshot writes them as roots with their
/// local transforms. The pairs are what `reattach_beside_roots` puts back.
fn detach_beside_roots(world: &mut World, level: LevelId) -> Vec<(Entity, Entity)> {
    let Some(frame) = world
        .get_resource::<BesideLevelSessions>()
        .and_then(|sessions| sessions.sessions.get(&level).map(|session| session.frame))
    else {
        return Vec::new();
    };
    let children: Vec<Entity> = world
        .get::<Children>(frame)
        .map(|children| children.iter().collect())
        .unwrap_or_default();
    let mut detached = Vec::new();
    for child in children {
        let in_level = world
            .get::<regia_scene::prelude::LevelMember>(child)
            .is_some_and(|member| member.level() == level);
        if in_level && let Ok(mut entity) = world.get_entity_mut(child) {
            entity.remove::<ChildOf>();
            detached.push((child, frame));
        }
    }
    detached
}

/// Puts back the links `detach_beside_roots` removed.
fn reattach_beside_roots(world: &mut World, detached: &[(Entity, Entity)]) {
    for &(child, frame) in detached {
        if world.get_entity(frame).is_err() {
            continue;
        }
        if let Ok(mut entity) = world.get_entity_mut(child) {
            entity.insert(ChildOf(frame));
        }
    }
}

/// Opens the level at `path` beside the host (additively), with its own dirty state and Save.
///
/// When the host places that level exactly once, inline, the opened roots hang under a session
/// frame at that placement's world transform, so the level draws where the host put it. Those
/// roots stay in file meters: the frame is already in floating-origin space, and a root created
/// while the level is open is parented under the same frame without changing its stored
/// translation. A viewport point (`editor.create_entity`, Create ▸ Shape) is stored as the
/// offset from that frame first, so the new root draws at the point and a save writes the
/// offset (ADR-10648). An inline copy stays hidden for the whole session, including after undo
/// of a break refills it. The frame is not part of either level. No placement, or more than one,
/// leaves the level at its own coordinates. A save writes those coordinates; the frame is not in
/// the file (ADR-10467, ADR-10522).
///
/// # Errors
/// `no_host_level`, `level_already_open`, or the reader's reason when the level cannot be read.
pub fn open_level_document(world: &mut World, path: &Path) -> Result<LevelDocument, LevelsError> {
    open_level_document_at(world, path, None).map(|(document, _)| document)
}

/// What an open beside the host did with the host's inline placements of the opened level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BesidePlacements {
    /// Guids of the host's inline placements of the level, in entity order.
    pub placements: Vec<Guid>,
    /// The placement whose world transform frames the level, if any.
    pub framed_at: Option<Guid>,
}

/// [`open_level_document`], with `placement` naming which of the host's inline placements of
/// the level frames it. `None` frames at the one placement when there is exactly one, and
/// otherwise leaves the level at its own coordinates. A named placement frames the level even
/// when the host places it more than once; while the level is open every inline copy of it is
/// held back, as the one copy is when the host places it once.
///
/// # Errors
/// As [`open_level_document`], plus `placement_not_found` when `placement` is not one of the
/// host's inline placements of the level. That refusal leaves nothing open.
pub fn open_level_document_at(
    world: &mut World,
    path: &Path,
    placement: Option<Guid>,
) -> Result<(LevelDocument, BesidePlacements), LevelsError> {
    sync_open_levels(world);
    let host = world
        .get_resource::<OpenLevel>()
        .map(|open| open.id)
        .ok_or_else(|| LevelsError::new("no_host_level", "open a level first"))?;
    let id = regia_framework::level_assets::level_id_of(path);
    let open = |world: &World, id: LevelId| {
        id == host
            || world
                .get_resource::<OpenLevels>()
                .is_some_and(|model| model.extra.iter().any(|(other, _)| *other == id))
    };
    if open(world, id) {
        return Err(LevelsError::new(
            "level_already_open",
            format!("{} is already open", path.display()),
        ));
    }
    let report = regia_framework::level_assets::load_level_source(world, path)
        .map_err(|e| LevelsError::new(e.reason(), format!("cannot read {}: {e}", path.display())))?;
    let id = report.level.unwrap_or(id);
    if open(world, id) {
        return Err(LevelsError::new(
            "level_already_open",
            format!("{} is already open", path.display()),
        ));
    }
    preload_level_prefabs(world, &report.levels);
    // One inline placement: the spawn's roots will hang under a frame at that placement's
    // world transform, which already includes the host's floating-origin shift. Leave the
    // roots in file meters or the offset is applied twice (ADR-10522).
    let placements = inline_host_placements(world, host, id);
    let placement_guids: Vec<Guid> = placements
        .iter()
        .filter_map(|entity| {
            world
                .get::<regia_scene::prelude::EntityGuid>(*entity)
                .map(|g| g.0)
        })
        .collect();
    let frame_at = match placement {
        Some(wanted) => Some(
            placements
                .iter()
                .copied()
                .find(|entity| {
                    world
                        .get::<regia_scene::prelude::EntityGuid>(*entity)
                        .is_some_and(|g| g.0 == wanted)
                })
                .ok_or_else(|| {
                    LevelsError::new(
                        "placement_not_found",
                        format!(
                            "{wanted} is not an inline placement of {} in the host level",
                            path.display()
                        ),
                    )
                })?,
        ),
        None => match placements.as_slice() {
            [only] => Some(*only),
            _ => None,
        },
    };
    let framed_at =
        frame_at.and_then(|entity| world.get::<regia_scene::prelude::EntityGuid>(entity).map(|g| g.0));
    let beside_frame = frame_at.is_some();
    if beside_frame {
        world
            .get_resource_or_insert_with(regia_scene::level::UnshiftedLevelSpawn::default)
            .hold(id);
    }
    if let Err(err) = open_level(world, id, LoadMode::Additive) {
        if let Some(mut held) = world.get_resource_mut::<regia_scene::level::UnshiftedLevelSpawn>() {
            held.take(id);
        }
        return Err(LevelsError::new("level_invalid", err.to_string()));
    }
    {
        let mut model = world.get_resource_or_insert_with(OpenLevels::default);
        model.extra.push((id, path.to_path_buf()));
        model.separated.insert(id, separated_on_disk(path));
    }
    attach_beside_placement(world, frame_at, &placements, id);
    crate::level_dirty::resync_documents(world);
    Ok((
        LevelDocument {
            id: id.0.as_u128(),
            level: id,
            path: Some(path.to_path_buf()),
            kind: DocumentKind::Level,
        },
        BesidePlacements {
            placements: placement_guids,
            framed_at,
        },
    ))
}

/// Whether any document of `level` has unsaved edits.
pub fn level_has_unsaved_documents(world: &mut World, level: LevelId) -> bool {
    crate::level_dirty::feed_documents(world);
    let docs: Vec<u128> = documents(world)
        .into_iter()
        .filter(|doc| doc.level == level)
        .map(|doc| doc.id)
        .collect();
    world
        .get_resource::<crate::command::UndoStack>()
        .is_some_and(|stack| docs.iter().any(|doc| stack.is_document_dirty(*doc)))
}

/// Closes a level opened beside the host. Its unsaved edits refuse the close (`level_dirty`)
/// unless `discard`; other levels' edits never do. The session frame of this open, when it had
/// one, is removed, and an inline placement whose fill was held back can fill again (ADR-10467).
///
/// # Errors
/// `host_level`, `level_not_open`, `level_dirty`.
pub fn close_level_document(world: &mut World, level: LevelId, discard: bool) -> Result<(), LevelsError> {
    sync_open_levels(world);
    if world
        .get_resource::<OpenLevel>()
        .is_some_and(|open| open.id == level)
    {
        return Err(LevelsError::new(
            "host_level",
            "the host level closes with File ▸ Open or New",
        ));
    }
    let open = world
        .get_resource::<OpenLevels>()
        .is_some_and(|model| model.extra.iter().any(|(id, _)| *id == level));
    if !open {
        return Err(LevelsError::new("level_not_open", format!("{level} is not open")));
    }
    if !discard && level_has_unsaved_documents(world, level) {
        return Err(LevelsError::new(
            "level_dirty",
            format!("{level} has unsaved changes; save it or close with discard"),
        ));
    }
    let docs: Vec<u128> = documents(world)
        .into_iter()
        .filter(|doc| doc.level == level)
        .map(|doc| doc.id)
        .collect();
    if let Err(err) = regia_scene::level::unload_level(world, level) {
        tracing::warn!(target: "regia_editor", %level, "close level: {err}");
    }
    end_beside_session(world, level);
    if let Some(mut stack) = world.get_resource_mut::<crate::command::UndoStack>() {
        for doc in docs {
            stack.forget_document(doc);
        }
    }
    let mut model = world.get_resource_or_insert_with(OpenLevels::default);
    model.extra.retain(|(id, _)| *id != level);
    model.separated.remove(&level);
    if model.active == Some(level) {
        model.active = None;
    }
    crate::level_dirty::resync_documents(world);
    Ok(())
}

/// Makes `level` (`None`: the host) the level new entities land in.
///
/// # Errors
/// `level_not_open`.
pub fn set_active_level(world: &mut World, level: Option<LevelId>) -> Result<(), LevelsError> {
    sync_open_levels(world);
    let host = world.get_resource::<OpenLevel>().map(|open| open.id);
    let active = match level {
        Some(level) if Some(level) == host => None,
        Some(level) => {
            let open = world
                .get_resource::<OpenLevels>()
                .is_some_and(|model| model.extra.iter().any(|(id, _)| *id == level));
            if !open {
                return Err(LevelsError::new("level_not_open", format!("{level} is not open")));
            }
            Some(level)
        }
        None => None,
    };
    world.get_resource_or_insert_with(OpenLevels::default).active = active;
    Ok(())
}

/// The active level (the host when none is set).
pub fn active_level(world: &mut World) -> Option<LevelId> {
    sync_open_levels(world);
    world
        .get_resource::<OpenLevels>()
        .and_then(|model| model.active)
        .or_else(|| world.get_resource::<OpenLevel>().map(|open| open.id))
}

/// The canonical text of `level` as a save writes it (the host adopts runtime spawns first).
fn level_text_for_save(world: &mut World, level: LevelId, host: bool) -> Result<String, LevelsError> {
    if host {
        adopt_runtime_spawns(world, level);
    }
    crate::outliner_columns::stamp_creation_ordinals(world, level);
    let mut snapshot =
        crate::seq_tracks::with_preview_lifted(world, |world| snapshot_saved_level(world, level))
            .map_err(|e| LevelsError::new("level_invalid", e.to_string()))?;
    keep_layer_binding(world, level, &mut snapshot.scene);
    snapshot
        .to_ron_string()
        .map_err(|e| LevelsError::new("level_invalid", e.to_string()))
}

/// Saves one open document: a level writes only its own file (not its layer files), a layer
/// file writes only itself. The bytes of every other file stay as they are. Returns the files
/// written (none when the bytes were already the same).
///
/// # Errors
/// `prefab_in_place` / `prefab_open` while a prefab is open, `document_unknown`,
/// `level_untitled`, or a write error (`level_io_error`).
pub fn save_level_document(world: &mut World, document: u128) -> Result<Vec<PathBuf>, LevelsError> {
    crate::guarded_save::precheck(world)?;
    crate::viewport::gizmo_drag::LevelGizmoDrag::cancel_preview(world);
    // A prefab open (in place or on its own): the world holds the session, not the level.
    if let Some((reason, refusal)) = crate::prefab_edit::level_save_refusal_reason(world) {
        return Err(LevelsError::new(reason, refusal));
    }
    crate::level_dirty::feed_documents(world);
    let doc = documents(world)
        .into_iter()
        .find(|doc| doc.id == document)
        .ok_or_else(|| {
            LevelsError::new(
                "document_unknown",
                format!("{} is not open", Guid::from_u128(document)),
            )
        })?;
    let path = doc
        .path
        .clone()
        .ok_or_else(|| LevelsError::new("level_untitled", "save the host level with File ▸ Save As first"))?;
    let separated = world
        .get_resource::<OpenLevels>()
        .and_then(|model| model.separated.get(&doc.level).cloned())
        .unwrap_or_default();
    let host = doc.kind == DocumentKind::Host;
    let text = level_text_for_save(world, doc.level, host)?;
    let session = world
        .get_resource::<crate::guarded_save::ProjectSession>()
        .cloned();
    let written = crate::guarded_save::capture(session.as_ref(), || {
        Ok::<_, LevelsError>(if is_level_dir(&path) {
            let scene = regia_scene::prelude::SceneFile::from_ron_str(&text)
                .map_err(|e| LevelsError::new("level_invalid", e.to_string()))?;
            let (rest, _) = regia_scene::layer_file::split_layers(&scene, &separated);
            let naming = crate::level_storage::naming_for_level_dir_save(world, &path)
                .map_err(|e| LevelsError::new(e.code, e.message))?;
            regia_scene::level_dir::write_level_dir_using(&path, &rest, None, naming, change_file)
                .map_err(|e| LevelsError::new(e.reason(), e.to_string()))?
                .written
        } else {
            let target = match &doc.kind {
                DocumentKind::Layer(layer) => regia_scene::layer_file::SplitTarget::Layer(layer.clone()),
                _ => regia_scene::layer_file::SplitTarget::Level,
            };
            regia_scene::layer_file::write_split_level_using(
                &path,
                &text,
                &separated,
                &target,
                false,
                change_file,
            )
            .map_err(|e| LevelsError::new(e.reason(), e.to_string()))?
            .written
        })
    })?;
    let mut stack = world
        .remove_resource::<crate::command::UndoStack>()
        .unwrap_or_default();
    stack.mark_document_saved(document);
    world.insert_resource(stack);
    let all_clean = {
        let docs: Vec<u128> = documents(world).into_iter().map(|doc| doc.id).collect();
        world
            .get_resource::<crate::command::UndoStack>()
            .is_some_and(|stack| docs.iter().all(|doc| !stack.is_document_dirty(*doc)))
    };
    if all_clean && let Some(mut stack) = world.get_resource_mut::<crate::command::UndoStack>() {
        stack.mark_saved();
    }
    crate::level_dirty::resync_documents(world);
    crate::extension::events::level_saved(world, &path);
    Ok(written)
}

/// Moves `layer` of the host level into its own file (`separate`) or merges its file back into
/// the level. Works on the files on disk: unsaved edits stay in the world and a later save puts
/// them in the right file. Merging back an unchanged split gives the level's original bytes.
///
/// # Errors
/// `no_host_level`, `level_untitled`, `layer_file_needs_file_form`, `layer_unknown`,
/// `layer_not_separated`, or a reader or writer reason.
pub fn set_layer_file(
    world: &mut World,
    layer: &str,
    separate: bool,
) -> Result<regia_scene::layer_file::LayerFilesWritten, LevelsError> {
    sync_open_levels(world);
    let open = world
        .get_resource::<OpenLevel>()
        .cloned()
        .ok_or_else(|| LevelsError::new("no_host_level", "open a level first"))?;
    let path = open.path.clone().ok_or_else(|| {
        LevelsError::new(
            "level_untitled",
            "save the level before moving a layer to its own file",
        )
    })?;
    if is_level_dir(&path) {
        return Err(LevelsError::new(
            "layer_file_needs_file_form",
            "a level directory already stores one file per entity",
        ));
    }
    let mut separated = world
        .get_resource::<OpenLevels>()
        .and_then(|model| model.separated.get(&open.id).cloned())
        .unwrap_or_default();
    if separate {
        let known = world
            .get_resource::<regia_scene::layers::LayerTable>()
            .is_some_and(|table| table.contains(layer));
        if !known || !regia_scene::layers::valid_layer_name(layer) {
            return Err(LevelsError::new(
                "layer_unknown",
                format!("`{layer}` is not a layer of this level"),
            ));
        }
        separated.insert(layer.to_owned());
    } else if !separated.remove(layer) {
        return Err(LevelsError::new(
            "layer_not_separated",
            format!("`{layer}` is not stored in its own file"),
        ));
    }
    let whole = regia_scene::level_dir::read_level_as_stored(&path)
        .map_err(|e| LevelsError::new(e.reason(), e.to_string()))?;
    let text = whole
        .to_ron_string()
        .map_err(|e| LevelsError::new("level_invalid", e.to_string()))?;
    let session = world
        .get_resource::<crate::guarded_save::ProjectSession>()
        .cloned();
    let written = crate::guarded_save::capture(session.as_ref(), || {
        regia_scene::layer_file::write_split_level_using(
            &path,
            &text,
            &separated,
            &regia_scene::layer_file::SplitTarget::All,
            !separate,
            change_file,
        )
        .map_err(|e| LevelsError::new(e.reason(), e.to_string()))
    })?;
    world
        .get_resource_or_insert_with(OpenLevels::default)
        .separated
        .insert(open.id, separated);
    crate::level_dirty::resync_documents(world);
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::Vec3;

    /// A read-only `.level.ron`
    /// destination (Perforce-style sync) refuses the replacing rename on Windows; the save
    /// succeeds after the shared helper clears the attribute once. Runs on Windows:
    /// `cargo test -p regia_editor --lib level_io`.
    #[cfg(windows)]
    #[test]
    fn write_atomic_replaces_read_only_destination() {
        let dir = regia_test_utils::unique_temp_dir("level_io_readonly_dest");
        let path = dir.join("arena.level.ron");
        write_atomic(&path, b"first").expect("first write");
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).expect("mark read-only");
        write_atomic(&path, b"second").expect("rewrite over read-only");
        assert_eq!(std::fs::read(&path).expect("read"), b"second");
    }

    #[test]
    fn untitled_level_path_never_overwrites_an_earlier_save() {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("regia-untitled-{n}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        assert_eq!(free_untitled_level_path(&dir), dir.join("unsaved.level.ron"));
        std::fs::write(dir.join("unsaved.level.ron"), "marker").expect("marker");
        assert_eq!(free_untitled_level_path(&dir), dir.join("unsaved-2.level.ron"));
        std::fs::write(dir.join("unsaved-2.level.ron"), "marker").expect("marker");
        assert_eq!(free_untitled_level_path(&dir), dir.join("unsaved-3.level.ron"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn app_with_scene() -> (regia_app::App, PathBuf) {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        // A level with one entity, loaded Replace.
        let level_text = r#"
        (
            format_version: 1,
            entities: [
                (guid: "8b6f2a11-0000-4000-8000-000000000001", name: "Origin",
                 components: { "regia_scene::transform::Transform": () }),
            ],
        )
        "#;
        let id = LevelId(Guid::new_random());
        let level = Level::from_ron_str(id, level_text).expect("parse");
        app.world_mut().resource_mut::<LevelLibrary>().insert(level);
        open_level(app.world_mut(), id, LoadMode::Replace).expect("open");
        // Unique per call: tests run on parallel threads and must not share (and delete) one dir.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("regia-editor-level-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        (app, dir)
    }

    #[test]
    fn reset_edit_state_drops_history_and_selection() {
        use crate::command::{EditorCommand, UndoStack};
        struct Noop;
        impl EditorCommand for Noop {
            fn apply(&mut self, _world: &mut World) {}
            fn revert(&mut self, _world: &mut World) {}
            fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
                false
            }
            fn description(&self) -> String {
                "noop".to_string()
            }
        }
        let (mut app, _dir) = app_with_scene();
        let entity = app.world_mut().spawn_empty().id();
        let mut selection = crate::selection::Selection::default();
        selection.select(entity, crate::selection::SelectMode::Replace);
        app.world_mut().insert_resource(selection);
        let mut undo = UndoStack::new();
        undo.push(Box::new(Noop));
        app.world_mut().insert_resource(undo);

        reset_edit_state(app.world_mut());

        let undo = app.world().resource::<UndoStack>();
        assert_eq!(
            (undo.undo_depth(), undo.redo_depth(), undo.is_dirty()),
            (0, 0, false)
        );
        assert!(app.world().resource::<crate::selection::Selection>().is_empty());
    }

    #[test]
    fn save_and_open_round_trip() {
        let (mut app, dir) = app_with_scene();
        let open = OpenLevel {
            id: app.world().resource::<LevelManager>().current().expect("level"),
            path: None,
        };
        let path = dir.join("test.level.ron");
        save_level_file(app.world_mut(), &open, &path).expect("save");

        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("Origin"), "entity serialized: {text}");
        assert!(text.contains("LevelSettings"), "settings serialized");

        // Edit in memory, save again, reopen in a fresh world: both entities present.
        use regia_scene::prelude::Transform;
        app.world_mut().spawn((
            regia_scene::prelude::Name::new("Added"),
            Transform::default(),
            regia_scene::prelude::LevelMember::from_level(open.id),
            regia_scene::prelude::EntityGuid(Guid::new_random()),
        ));
        save_level_file(app.world_mut(), &open, &path).expect("save 2");

        let mut other = regia_app::App::new();
        other.add_plugins(regia_scene::ScenePlugin);
        let reopened = open_level_file(other.world_mut(), &path).expect("reopen");
        let names: Vec<String> = other
            .world_mut()
            .query::<&regia_scene::prelude::Name>()
            .iter(other.world())
            .map(|n| n.as_str().to_string())
            .collect();
        assert!(names.contains(&"Origin".to_string()), "{names:?}");
        assert!(
            names.contains(&"Added".to_string()),
            "the in-editor edit saved: {names:?}"
        );
        assert!(reopened.path.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_folders_and_creation_order_survive_a_save_and_reopen() {
        let (mut app, dir) = app_with_scene();
        let open = OpenLevel {
            id: app.world().resource::<LevelManager>().current().expect("level"),
            path: None,
        };
        let world = app.world_mut();
        world.spawn((
            regia_scene::prelude::Name::new("Added"),
            regia_scene::prelude::Transform::default(),
            regia_scene::prelude::LevelMember::from_level(open.id),
            regia_scene::prelude::EntityGuid(Guid::new_random()),
        ));
        crate::outliner_folders::create_folder(world, "Empty/Inner").expect("folder");
        let path = dir.join("folders.level.ron");
        save_level_file(world, &open, &path).expect("save");

        let mut other = regia_app::App::new();
        other.add_plugins(regia_scene::ScenePlugin);
        open_level_file(other.world_mut(), &path).expect("reopen");
        let reopened = other.world_mut();
        assert!(
            crate::outliner_folders::all_folders(reopened).contains("Empty/Inner"),
            "the empty folder is back"
        );
        let mut ordinals = std::collections::BTreeMap::new();
        let mut query = reopened.query::<(
            &regia_scene::prelude::Name,
            &regia_scene::components::CreationOrdinal,
        )>();
        for (name, ordinal) in query.iter(reopened) {
            ordinals.insert(name.as_str().to_string(), ordinal.0);
        }
        let origin = ordinals.get("Origin").copied().expect("Origin stamped");
        let added = ordinals.get("Added").copied().expect("Added stamped");
        assert!(
            origin < added,
            "made first sorts first after reload: {ordinals:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_folders_survive_tracked_level_dir_save_and_reopen() {
        let root = regia_test_utils::unique_temp_dir("level-dir-empty-folders");
        let level_dir = root.join("forest.level.d");
        let initial_text = format!(
            r#"SceneFile(format_version: {v}, entities: [
                (guid: "8b6f2a11-0000-4000-8000-000000000001", name: "Origin",
                 components: {{ "regia_scene::transform::Transform": () }}),
            ], resources: {{}})"#,
            v = regia_scene::format::SCENE_FORMAT_VERSION,
        );
        let initial = regia_scene::prelude::SceneFile::from_ron_str(&initial_text).expect("scene");
        regia_scene::level_dir::write_level_dir(&level_dir, &initial).expect("write initial");

        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(crate::command::UndoStack::new());
        let open = open_level_file(app.world_mut(), &level_dir).expect("open");
        assert!(
            app.world()
                .resource::<crate::level_dirty::LevelDirtyFeed>()
                .tracks(open.id, &level_dir),
            "open_level_file begins dirty tracking on the directory level"
        );

        crate::outliner_folders::create_folder(app.world_mut(), "Scratch").expect("create folder");
        // An undo-driven feed pass between folder creation and save must not lose the folder.
        app.world_mut()
            .resource_mut::<crate::command::UndoStack>()
            .mark_dirty();
        crate::level_dirty::feed_on_history_change(app.world_mut());

        // Origin has no CreationOrdinal on disk. Saving a second entity must still write
        // Origin's ordinal: the stamp runs after the dirty feed, and a tracked save that
        // skips Origin leaves the ordinal in memory only.
        let lamp_guid = Guid::from_u128(0x8b6f_2a11_0000_4000_8000_0000_0000_0002);
        app.world_mut().spawn((
            regia_scene::prelude::Name::new("Lamp"),
            regia_scene::prelude::Transform::default(),
            regia_scene::prelude::LevelMember::from_level(open.id),
            regia_scene::prelude::EntityGuid(lamp_guid),
        ));

        save_level_file(app.world_mut(), &open, &level_dir).expect("save");
        let header_path = level_dir.join(regia_scene::level_dir::HEADER_FILE);
        let header_text = std::fs::read_to_string(&header_path).expect("read level.ron");
        assert!(
            header_text.contains("Scratch"),
            "level.ron must contain the empty folder after tracked save: {header_text}"
        );
        let origin_guid = Guid::from_u128(0x8b6f_2a11_0000_4000_8000_0000_0000_0001);
        let origin_file = level_dir.join(regia_scene::level_dir::entity_rel_path(origin_guid));
        let origin_text = std::fs::read_to_string(&origin_file).expect("origin entity file");
        assert!(
            origin_text.contains("CreationOrdinal"),
            "Origin's creation ordinal is on disk after a tracked save of another entity: {origin_text}"
        );
        let lamp_file = level_dir.join(regia_scene::level_dir::entity_rel_path(lamp_guid));
        let lamp_text = std::fs::read_to_string(&lamp_file).expect("lamp entity file");
        assert!(
            lamp_text.contains("CreationOrdinal"),
            "the entity saved in the same pass is stamped: {lamp_text}"
        );

        let mut reopened = regia_app::App::new();
        reopened.add_plugins(regia_scene::ScenePlugin);
        reopened.insert_resource(crate::command::UndoStack::new());
        let open2 = open_level_file(reopened.world_mut(), &level_dir).expect("reopen");
        assert!(
            crate::outliner_folders::all_folders(reopened.world()).contains("Scratch"),
            "empty folder survives tracked .level.d save and reopen"
        );
        let mut ordinals = std::collections::BTreeMap::new();
        {
            let world = reopened.world_mut();
            let mut query = world.query::<(
                &regia_scene::prelude::Name,
                &regia_scene::components::CreationOrdinal,
            )>();
            for (name, ordinal) in query.iter(world) {
                ordinals.insert(name.as_str().to_string(), ordinal.0);
            }
        }
        let origin = ordinals
            .get("Origin")
            .copied()
            .expect("Origin ordinal after reopen");
        let lamp = ordinals.get("Lamp").copied().expect("Lamp ordinal after reopen");
        assert!(
            origin < lamp,
            "the entity that was already in the level sorts before the one saved with it: {ordinals:?}"
        );

        // Renaming and deleting empty folders on subsequent tracked saves update level.ron too.
        crate::outliner_folders::rename_folder(reopened.world_mut(), "Scratch", "Archive").expect("rename");
        crate::outliner_folders::create_folder(reopened.world_mut(), "Extra/Inner").expect("create nested");
        save_level_file(reopened.world_mut(), &open2, &level_dir).expect("save renamed");
        let header_text = std::fs::read_to_string(&header_path).expect("read level.ron 2");
        assert!(
            header_text.contains("Archive")
                && header_text.contains("Extra/Inner")
                && !header_text.contains("Scratch"),
            "level.ron must reflect renamed and added empty folders: {header_text}"
        );

        crate::outliner_folders::delete_folder(reopened.world_mut(), "Archive").expect("delete 1");
        crate::outliner_folders::delete_folder(reopened.world_mut(), "Extra/Inner").expect("delete 2");
        save_level_file(reopened.world_mut(), &open2, &level_dir).expect("save cleared");
        let header_text = std::fs::read_to_string(&header_path).expect("read level.ron 3");
        assert!(
            !header_text.contains("Archive")
                && !header_text.contains("Extra")
                && !header_text.contains("LevelFolders"),
            "level.ron drops LevelFolders once all empty folders are deleted: {header_text}"
        );

        let mut final_app = regia_app::App::new();
        final_app.add_plugins(regia_scene::ScenePlugin);
        open_level_file(final_app.world_mut(), &level_dir).expect("reopen cleared");
        assert!(
            crate::outliner_folders::all_folders(final_app.world()).is_empty(),
            "deleted empty folders stay gone on reopen: {:?}",
            crate::outliner_folders::all_folders(final_app.world())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn new_level_clears_the_world() {
        let (mut app, dir) = app_with_scene();
        let old = app.world().resource::<LevelManager>().current();
        let open = new_level(app.world_mut());
        let names: Vec<String> = app
            .world_mut()
            .query::<&regia_scene::prelude::Name>()
            .iter(app.world())
            .map(|n| n.as_str().to_string())
            .collect();
        assert!(
            !names.contains(&"Origin".to_string()),
            "replace cleared: {names:?}"
        );
        let current = app.world().resource::<LevelManager>().current();
        assert_ne!(current, old, "the old level is no longer current");
        assert_eq!(current, Some(open.id), "the new level is current");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A level opened beside the host, at the host's one inline placement (ADR-10467).
    // `open_level_document` opens additive and records the path; unless it reads the placement,
    // the assert below fails with the host origin (0, 0, 0).

    const HOST_ID: u128 = 0x8210_0001;
    const BESIDE_ID: u128 = 0x8210_0002;
    const MARKER: u128 = 0x8210_0010;
    const CHILD: u128 = 0x8210_0011;
    const PLACEMENT: u128 = 0x8210_0020;
    const PLACEMENT_2: u128 = 0x8210_0021;
    const CREATED: u128 = 0x8210_0030;

    fn level_record(
        guid: u128,
        name: &str,
        parent: Option<u128>,
        translation: (f32, f32, f32),
        extra: &str,
    ) -> String {
        let parent = parent
            .map(|id| format!("parent: Some(\"{}\"), ", Guid::from_u128(id)))
            .unwrap_or_default();
        let (x, y, z) = translation;
        format!(
            r#"(guid: "{}", name: "{name}", {parent}components: {{ "regia_scene::transform::Transform": (translation: ({x:?}, {y:?}, {z:?}), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0)), {extra} }}),"#,
            Guid::from_u128(guid)
        )
    }

    fn write_level(path: &std::path::Path, id: u128, records: &str) {
        let text = format!(
            "SceneFile(format_version: {}, entities: [{records}], resources: {{}})",
            regia_scene::format::SCENE_FORMAT_VERSION
        );
        std::fs::write(path, text).expect("level");
        let sidecar = regia_asset::MetaSidecar::new("level", regia_asset::AssetId(Guid::from_u128(id)));
        std::fs::write(
            regia_asset::meta_path_for(path),
            sidecar.to_ron_string().expect("meta"),
        )
        .expect("meta");
    }

    fn placement_record(guid: u128, translation: (f32, f32, f32)) -> String {
        let level = Guid::from_u128(BESIDE_ID);
        level_record(
            guid,
            "placement",
            None,
            translation,
            &format!(r#""regia_scene::placed::PlacedLevel": (level: "asset:{level}")"#),
        )
    }

    fn entity_by_guid(world: &mut World, guid: u128) -> Entity {
        let want = Guid::from_u128(guid);
        world
            .query::<(Entity, &regia_scene::prelude::EntityGuid)>()
            .iter(world)
            .find(|(_, g)| g.0 == want)
            .map(|(entity, _)| entity)
            .unwrap_or_else(|| panic!("no entity {want}"))
    }

    fn world_translation(world: &World, entity: Entity) -> regia_core::math::Vec3 {
        regia_core::math::Vec3::from(crate::hierarchy_ops::world_affine(world, entity).translation)
    }

    fn assert_near(got: regia_core::math::Vec3, expected: regia_core::math::Vec3, context: &str) {
        assert!(
            (got - expected).length() < 1e-3,
            "{context}: {got:?}, expected {expected:?}"
        );
    }

    fn open_host_and_beside(
        tag: &str,
        host_records: &str,
        beside_records: &str,
    ) -> (regia_app::App, regia_test_utils::TempDir, std::path::PathBuf) {
        let root = regia_test_utils::TempDir::new(tag);
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let host = assets.join("host.level.ron");
        let beside = assets.join("beside.level.ron");
        write_level(&host, HOST_ID, host_records);
        write_level(&beside, BESIDE_ID, beside_records);
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let open = open_level_file(app.world_mut(), &host).expect("open host");
        app.world_mut().insert_resource(open);
        open_level_document(app.world_mut(), &beside).expect("open beside");
        (app, root, beside)
    }

    #[test]
    fn a_level_opened_beside_one_placement_uses_that_translation() {
        let host = format!(
            "{}{}",
            level_record(0x8210_0003, "host_thing", None, (0.0, 0.0, 0.0), ""),
            placement_record(PLACEMENT, (100.0, 0.0, 40.0))
        );
        let beside = format!(
            "{}{}",
            level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), ""),
            level_record(CHILD, "child", Some(MARKER), (1.0, 0.0, 0.0), "")
        );
        let (mut app, _root, beside) = open_host_and_beside("beside-one-placement", &host, &beside);
        let world = app.world_mut();
        let marker = entity_by_guid(world, MARKER);
        let child = entity_by_guid(world, CHILD);
        let placed = Vec3::new(100.0, 0.0, 40.0);
        // The beside root's world translation is the placement at (100, 0, 40), not the host
        // origin (0, 0, 0).
        assert_near(
            world_translation(world, marker),
            placed,
            "beside root world translation; on 425b388676 this is the host origin (0, 0, 0), not the placement (100, 0, 40)",
        );
        assert_near(
            world_translation(world, child),
            Vec3::new(101.0, 0.0, 40.0),
            "child world translation",
        );
        let local = world
            .get::<regia_scene::prelude::Transform>(marker)
            .expect("local")
            .translation;
        assert_near(
            local,
            Vec3::ZERO,
            "the root's file-local translation is unchanged",
        );
        let frame = world.get::<ChildOf>(marker).expect("parent").parent();
        assert!(
            is_beside_level_frame(world, frame),
            "the root hangs under the session frame"
        );
        assert!(world.get::<crate::visibility::EditorHidden>(frame).is_some());
        assert!(world.get::<regia_scene::prelude::EntityGuid>(frame).is_none());
        assert!(world.get::<crate::editor_only::EditorOnly>(frame).is_none());
        assert!(world.get::<crate::prefab_edit::PrefabFrame>(frame).is_none());
        assert!(world.get::<regia_scene::prelude::LevelMember>(frame).is_none());

        // The inline fill must not spawn a second copy of the level on the next frame.
        app.update();
        let world = app.world_mut();
        let copies = world
            .query::<&regia_scene::prelude::EntityGuid>()
            .iter(world)
            .filter(|guid| guid.0 == Guid::from_u128(MARKER))
            .count();
        assert_eq!(copies, 1, "the placement does not draw a second marker");
        let marker = entity_by_guid(world, MARKER);
        assert_near(
            world_translation(world, marker),
            placed,
            "still at the placement after a frame",
        );

        let document = world
            .resource::<OpenLevels>()
            .extra
            .iter()
            .find(|(id, _)| *id == LevelId(Guid::from_u128(BESIDE_ID)))
            .map(|(id, _)| id.0.as_u128())
            .expect("beside document");
        save_level_document(world, document).expect("save beside");
        let marker = entity_by_guid(world, MARKER);
        assert_near(
            world_translation(world, marker),
            placed,
            "saving keeps the world translation",
        );
        assert_eq!(
            world.get::<ChildOf>(marker).map(ChildOf::parent),
            Some(frame),
            "the save puts the root back under the frame"
        );

        let mut fresh = regia_app::App::new();
        fresh.add_plugins(regia_scene::ScenePlugin);
        open_level_file(fresh.world_mut(), &beside).expect("reopen saved beside");
        let saved_marker = entity_by_guid(fresh.world_mut(), MARKER);
        let saved_child = entity_by_guid(fresh.world_mut(), CHILD);
        let saved_local = fresh
            .world()
            .get::<regia_scene::prelude::Transform>(saved_marker)
            .expect("saved local")
            .translation;
        assert_near(
            saved_local,
            Vec3::ZERO,
            "the file keeps the root at its own origin",
        );
        let saved_child_local = fresh
            .world()
            .get::<regia_scene::prelude::Transform>(saved_child)
            .expect("saved child")
            .translation;
        assert_near(
            saved_child_local,
            Vec3::X,
            "the file keeps the child's local translation",
        );
        assert!(
            fresh.world().get::<ChildOf>(saved_marker).is_none(),
            "the saved root is a root, not a child of the frame"
        );

        let world = app.world_mut();
        let placement = entity_by_guid(world, PLACEMENT);
        close_level_document(world, LevelId(Guid::from_u128(BESIDE_ID)), true).expect("close");
        assert!(
            world
                .query::<&regia_scene::prelude::EntityGuid>()
                .iter(world)
                .all(|guid| guid.0 != Guid::from_u128(MARKER)),
            "close despawns the opened level"
        );
        assert_eq!(world.query::<&BesideLevelFrame>().iter(world).count(), 0);
        assert!(
            world
                .get::<regia_scene::placed::PlacedSpawned>(placement)
                .is_none(),
            "close takes off the stand-in fill marker"
        );
        app.update();
        let world = app.world_mut();
        assert!(
            world
                .get::<regia_scene::placed::PlacedSpawned>(placement)
                .is_some(),
            "the placement can fill again once the beside level is closed"
        );
    }

    #[test]
    fn two_placements_leave_the_beside_level_at_its_own_coordinates() {
        let host = format!(
            "{}{}",
            placement_record(PLACEMENT, (100.0, 0.0, 40.0)),
            placement_record(PLACEMENT_2, (3.0, 0.0, 0.0))
        );
        let beside = level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), "");
        let (mut app, _root, _beside) = open_host_and_beside("beside-two-placements", &host, &beside);
        let world = app.world_mut();
        let marker = entity_by_guid(world, MARKER);
        assert_near(
            world_translation(world, marker),
            Vec3::ZERO,
            "two placements do not pick one transform",
        );
        assert_eq!(world.query::<&BesideLevelFrame>().iter(world).count(), 0);
    }

    #[test]
    fn no_placement_keeps_the_beside_level_s_authored_coordinates() {
        let host = level_record(0x8210_0003, "host_thing", None, (0.0, 0.0, 0.0), "");
        let beside = level_record(MARKER, "marker", None, (5.0, 0.0, 0.0), "");
        let (mut app, _root, _beside) = open_host_and_beside("beside-no-placement", &host, &beside);
        let world = app.world_mut();
        let marker = entity_by_guid(world, MARKER);
        assert_near(
            world_translation(world, marker),
            Vec3::new(5.0, 0.0, 0.0),
            "an unplaced level opens where its file puts it",
        );
        assert_eq!(world.query::<&BesideLevelFrame>().iter(world).count(), 0);
    }

    /// The host and the beside level on disk, the host open, the beside level not yet open.
    fn host_with_beside_file(
        tag: &str,
        host_records: &str,
        beside_records: &str,
    ) -> (regia_app::App, regia_test_utils::TempDir, std::path::PathBuf) {
        let root = regia_test_utils::TempDir::new(tag);
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let host = assets.join("host.level.ron");
        let beside = assets.join("beside.level.ron");
        write_level(&host, HOST_ID, host_records);
        write_level(&beside, BESIDE_ID, beside_records);
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let open = open_level_file(app.world_mut(), &host).expect("open host");
        app.world_mut().insert_resource(open);
        (app, root, beside)
    }

    fn levels_open(
        world: &mut World,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, regia_agent::protocol::RpcError> {
        let (_, handler) = crate::layers_panel::methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.levels_open")
            .expect("editor.levels_open is registered");
        handler(world, params)
    }

    /// PO-237: the agent's beside-open answer says how many inline placements of the level the
    /// host has and which one, if any, the level was framed at; `placement` picks one of many.
    #[test]
    fn po_237_the_beside_open_answer_reports_the_host_placements() {
        let guid = |id: u128| Guid::from_u128(id).to_string();
        let beside = level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), "");
        // (tag, host placements RON, picked placement, expected count, expected framing, expected origin)
        type Case = (&'static str, String, Option<u128>, usize, Option<u128>, Vec3);
        let cases: [Case; 4] = [
            (
                "po237-none",
                level_record(0x8210_0003, "host_thing", None, (0.0, 0.0, 0.0), ""),
                None,
                0,
                None,
                Vec3::ZERO,
            ),
            (
                "po237-one",
                placement_record(PLACEMENT, (100.0, 0.0, 40.0)),
                None,
                1,
                Some(PLACEMENT),
                Vec3::new(100.0, 0.0, 40.0),
            ),
            (
                "po237-two",
                format!(
                    "{}{}",
                    placement_record(PLACEMENT, (100.0, 0.0, 40.0)),
                    placement_record(PLACEMENT_2, (3.0, 0.0, 0.0))
                ),
                None,
                2,
                None,
                Vec3::ZERO,
            ),
            (
                "po237-two-pick",
                format!(
                    "{}{}",
                    placement_record(PLACEMENT, (100.0, 0.0, 40.0)),
                    placement_record(PLACEMENT_2, (3.0, 0.0, 0.0))
                ),
                Some(PLACEMENT_2),
                2,
                Some(PLACEMENT_2),
                Vec3::new(3.0, 0.0, 0.0),
            ),
        ];
        for (tag, host, pick, count, framed, at) in cases {
            let (mut app, _root, beside_path) = host_with_beside_file(tag, &host, &beside);
            let world = app.world_mut();
            let mut params = serde_json::json!({ "op": "open", "path": beside_path.display().to_string() });
            if let Some(pick) = pick {
                params["placement"] = serde_json::json!(guid(pick));
            }
            let out = levels_open(world, &params).unwrap_or_else(|e| panic!("{tag}: open: {e:?}"));
            // The open answer reports the placement count alongside the document list.
            assert_eq!(
                out["opened"]["placements"],
                serde_json::json!(count),
                "{tag}: the answer counts the host's inline placements: {out}"
            );
            assert_eq!(
                out["opened"]["framed_at"],
                framed.map_or(serde_json::Value::Null, |id| serde_json::json!(guid(id))),
                "{tag}: the answer names the placement the level was framed at: {out}"
            );
            assert_eq!(
                out["opened"]["level"],
                serde_json::json!(guid(BESIDE_ID)),
                "{tag}: {out}"
            );
            let reported = out["opened"]["placement_guids"]
                .as_array()
                .expect("placement guids");
            assert_eq!(reported.len(), count, "{tag}: every placement is listed");
            let expected: Vec<u128> = [PLACEMENT, PLACEMENT_2].into_iter().take(count).collect();
            for id in &expected {
                assert!(
                    reported.contains(&serde_json::json!(guid(*id))),
                    "{tag}: missing {id}"
                );
            }
            let marker = entity_by_guid(world, MARKER);
            assert_near(world_translation(world, marker), at, tag);
            if framed.is_some() {
                for id in &expected {
                    let entity = entity_by_guid(world, *id);
                    assert!(
                        world
                            .get::<regia_scene::placed::PlacedFillStandIn>(entity)
                            .is_some(),
                        "{tag}: every inline placement stays suppressed while framed open"
                    );
                }
            }
            levels_open(
                world,
                &serde_json::json!({ "op": "close", "level": guid(BESIDE_ID), "discard": true }),
            )
            .expect("close the beside document");
            for id in expected {
                let entity = entity_by_guid(world, id);
                assert!(
                    world
                        .get::<regia_scene::placed::PlacedFillStandIn>(entity)
                        .is_none(),
                    "{tag}: closing releases every inline placement for its next fill"
                );
            }
            assert_eq!(world.query::<&BesideLevelFrame>().iter(world).count(), 0);
        }

        let host = format!(
            "{}{}",
            placement_record(PLACEMENT, (100.0, 0.0, 40.0)),
            placement_record(PLACEMENT_2, (3.0, 0.0, 0.0))
        );
        let (mut app, _root, beside_path) = host_with_beside_file("po237-unknown", &host, &beside);
        let world = app.world_mut();
        let err = levels_open(
            world,
            &serde_json::json!({
                "op": "open",
                "path": beside_path.display().to_string(),
                "placement": guid(0x8210_0099),
            }),
        )
        .expect_err("a placement that is not an inline placement of the level is refused");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("placement_not_found"),
            "{err:?}"
        );
        let listed = levels_open(world, &serde_json::json!({})).expect("list");
        assert_eq!(
            listed["documents"].as_array().map(Vec::len),
            Some(1),
            "the refused open leaves only the host open: {listed}"
        );
        assert!(
            world
                .query::<&regia_scene::prelude::EntityGuid>()
                .iter(world)
                .all(|g| g.0 != Guid::from_u128(MARKER)),
            "the refused open spawns nothing"
        );
    }

    /// The open inserts `PlacedSpawned { entities: 0 }` so the inline fill skips the instance.
    /// `break_placed` treats every inline `PlacedSpawned` as a filled instance. With no members
    /// it despawns the placement, and a host save then drops the level reference.
    #[test]
    fn a_stand_in_break_keeps_the_placement() {
        let host = placement_record(PLACEMENT, (100.0, 0.0, 40.0));
        let beside = level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), "");
        let (mut app, _root, _beside) = open_host_and_beside("beside-stand-in-break", &host, &beside);
        let world = app.world_mut();
        let placement = entity_by_guid(world, PLACEMENT);
        let spawned = world
            .get::<regia_scene::placed::PlacedSpawned>(placement)
            .copied()
            .expect("the open inserts a stand-in fill marker");
        assert_eq!(spawned.entities, 0, "the marker is a stand-in, not a fill");
        let offered = crate::placed_break::can_break(world, placement);
        let broke = regia_scene::placed::break_placed(world, placement);
        let kept = world.get::<regia_scene::placed::PlacedLevel>(placement).is_some();
        assert!(
            !offered && broke.is_err() && kept,
            "breaking the stand-in this open inserted must refuse and keep the PlacedLevel; can_break={offered}, break={broke:?}, placement kept={kept}",
        );
    }

    /// ADR-10467: the session frame is `world_affine` of the placement, so a parented placement
    /// and the floating-origin frame agree. The open shifts the beside roots by `OriginOffset`,
    /// then parents those already-shifted locals under a frame that already includes the host
    /// root's one shift.
    #[test]
    fn a_beside_open_under_a_floating_origin_matches_the_placement() {
        let host = format!(
            "{}{}",
            level_record(0x8210_0003, "host_thing", None, (0.0, 0.0, 0.0), ""),
            placement_record(PLACEMENT, (100.0, 0.0, 40.0))
        );
        let beside = format!(
            "{}{}",
            level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), ""),
            level_record(CHILD, "child", Some(MARKER), (1.0, 0.0, 0.0), "")
        );
        let root = regia_test_utils::TempDir::new("beside-origin");
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let host_path = assets.join("host.level.ron");
        let beside_path = assets.join("beside.level.ron");
        write_level(&host_path, HOST_ID, &host);
        write_level(&beside_path, BESIDE_ID, &beside);
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        // Set before either open. Both the host roots and the beside roots pass through
        // `shift_new_roots_to_origin`.
        app.world_mut()
            .insert_resource(regia_scene::streaming::OriginOffset([1024.0, 0.0, 0.0]));
        let open = open_level_file(app.world_mut(), &host_path).expect("open host");
        app.world_mut().insert_resource(open);
        open_level_document(app.world_mut(), &beside_path).expect("open beside");
        let world = app.world_mut();
        let placement = entity_by_guid(world, PLACEMENT);
        let marker = entity_by_guid(world, MARKER);
        let at_placement = world_translation(world, placement);
        assert_near(
            at_placement,
            Vec3::new(100.0 - 1024.0, 0.0, 40.0),
            "setup: the host placement is in floating-origin local space",
        );
        // The beside root is authored at the placement's local origin, so it draws on the
        // placement. The inline fill parents the file-local root under the placement and does
        // not shift it again.
        assert_near(
            world_translation(world, marker),
            at_placement,
            "beside root world translation under a floating origin; the frame must agree with the placement, not apply OriginOffset a second time",
        );
    }

    /// `editor.create_entity` (and `SpawnEntities`) insert a `LevelMember` root. The session
    /// frame only parents roots that exist at open. The file coordinate stays the stored
    /// translation; the entity still has to draw at the placement.
    #[test]
    fn a_root_created_during_the_beside_open_draws_at_the_placement() {
        let host = placement_record(PLACEMENT, (100.0, 0.0, 40.0));
        let beside = level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), "");
        let (mut app, _root, _beside) = open_host_and_beside("beside-created-root", &host, &beside);
        let world = app.world_mut();
        let created = world
            .spawn((
                regia_scene::prelude::Name::new("created"),
                regia_scene::prelude::Transform {
                    translation: Vec3::new(1.0, 0.0, 0.0),
                    ..regia_scene::prelude::Transform::default()
                },
                regia_scene::prelude::LevelMember::from_level(LevelId(Guid::from_u128(BESIDE_ID))),
                regia_scene::prelude::EntityGuid(Guid::from_u128(CREATED)),
            ))
            .id();
        let local = world
            .get::<regia_scene::prelude::Transform>(created)
            .expect("local")
            .translation;
        assert_near(
            local,
            Vec3::X,
            "the new root's file coordinate stays the translation the editor stored",
        );
        assert_near(
            world_translation(world, created),
            Vec3::new(101.0, 0.0, 40.0),
            "a root created while the level is open beside the host draws at the placement",
        );
    }

    /// The frame picks up roots. A child spawned with its parent already set stays there, and
    /// its stored translation stays the file coordinate.
    #[test]
    fn a_child_created_during_the_beside_open_stays_under_its_parent() {
        let host = placement_record(PLACEMENT, (100.0, 0.0, 40.0));
        let beside = level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), "");
        let (mut app, _root, _beside) = open_host_and_beside("beside-created-child", &host, &beside);
        let world = app.world_mut();
        let marker = entity_by_guid(world, MARKER);
        let created = world
            .spawn((
                regia_scene::prelude::Name::new("created-child"),
                regia_scene::prelude::Transform {
                    translation: Vec3::new(2.0, 0.0, 0.0),
                    ..regia_scene::prelude::Transform::default()
                },
                regia_scene::prelude::LevelMember::from_level(LevelId(Guid::from_u128(BESIDE_ID))),
                regia_scene::prelude::EntityGuid(Guid::from_u128(0x8210_0031)),
                ChildOf(marker),
            ))
            .id();
        let local = world
            .get::<regia_scene::prelude::Transform>(created)
            .expect("local")
            .translation;
        assert_near(
            local,
            Vec3::new(2.0, 0.0, 0.0),
            "the child's file coordinate stays the stored translation",
        );
        assert_eq!(
            world.get::<ChildOf>(created).map(ChildOf::parent),
            Some(marker),
            "the child stays under its parent, not the session frame",
        );
        assert_near(
            world_translation(world, created),
            Vec3::new(102.0, 0.0, 40.0),
            "the child draws at the placement plus its local translation",
        );
    }

    /// The editor fills an inline placement on the first update, before a beside open. The open
    /// then hides those `PlacedMember`s with `Visibility::Hidden`. Break promotes them to plain
    /// entities and leaves the hide on. `Visibility` is reflected, so the next host save writes it.
    #[test]
    fn a_break_of_a_filled_placement_drops_the_session_hide() {
        let host = format!(
            "{}{}",
            level_record(0x8210_0003, "host_thing", None, (0.0, 0.0, 0.0), ""),
            placement_record(PLACEMENT, (100.0, 0.0, 40.0))
        );
        let beside = format!(
            "{}{}",
            level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), ""),
            level_record(CHILD, "child", Some(MARKER), (1.0, 0.0, 0.0), "")
        );
        let root = regia_test_utils::TempDir::new("beside-filled-break");
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let host_path = assets.join("host.level.ron");
        let beside_path = assets.join("beside.level.ron");
        write_level(&host_path, HOST_ID, &host);
        write_level(&beside_path, BESIDE_ID, &beside);
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let open = open_level_file(app.world_mut(), &host_path).expect("open host");
        app.world_mut().insert_resource(open);
        app.update();
        let world = app.world_mut();
        let placement = entity_by_guid(world, PLACEMENT);
        let spawned = world
            .get::<regia_scene::placed::PlacedSpawned>(placement)
            .copied();
        let error = world
            .get::<regia_scene::placed::PlacedError>(placement)
            .map(|error| format!("{} {}", error.reason, error.detail));
        assert!(
            spawned.is_some_and(|spawned| spawned.entities > 0),
            "setup: the placement fills before the beside open (spawned={spawned:?}, error={error:?})",
        );
        let members: Vec<Entity> = world
            .query::<(Entity, &regia_scene::placed::PlacedMember)>()
            .iter(world)
            .filter(|(_, member)| member.instance == placement)
            .map(|(entity, _)| entity)
            .collect();
        assert!(!members.is_empty(), "setup: the fill spawned placed members");
        open_level_document(world, &beside_path).expect("open beside");
        for entity in &members {
            assert_eq!(
                world.get::<regia_scene::components::Visibility>(*entity).copied(),
                Some(regia_scene::components::Visibility::Hidden),
                "setup: the beside open hides the filled copy",
            );
        }
        let broke = regia_scene::placed::break_placed(world, placement);
        assert!(broke.is_ok(), "a filled instance still breaks: {broke:?}");
        for entity in &members {
            assert!(world.get_entity(*entity).is_ok(), "break keeps the former member");
            let visibility = world.get::<regia_scene::components::Visibility>(*entity).copied();
            let editor_hidden = world.get::<crate::visibility::EditorHidden>(*entity).is_some();
            assert!(
                visibility != Some(regia_scene::components::Visibility::Hidden) && !editor_hidden,
                "former member {entity:?} keeps the session hide after break (visibility={visibility:?}, editor_hidden={editor_hidden}); Visibility is reflected, so a host save writes Hidden",
            );
        }
    }

    /// Create ▸ Shape (`editor.create_entity`) stores the viewport point as the entity's
    /// translation and, once the beside level is active, that entity joins the beside level.
    /// The session frame then parents it. The point is where the shape has to draw. The file
    /// coordinate is the same point in the placement's space, and a save writes that coordinate.
    #[test]
    fn a_shape_created_in_the_active_beside_level_draws_at_the_point() {
        let host = placement_record(PLACEMENT, (100.0, 0.0, 40.0));
        let beside = level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), "");
        let (mut app, _root, beside_path) = open_host_and_beside("beside-create-at-point", &host, &beside);
        let world = app.world_mut();
        set_active_level(world, Some(LevelId(Guid::from_u128(BESIDE_ID)))).expect("active beside");
        // One meter off the placement, in the same space the viewport uses for a host root.
        let point = Vec3::new(101.0, 0.0, 40.0);
        let created = crate::shapes::create_shape_at(world, "cuboid", Some(point)).expect("create");
        assert_eq!(
            world
                .get::<regia_scene::prelude::LevelMember>(created)
                .map(regia_scene::prelude::LevelMember::level),
            Some(LevelId(Guid::from_u128(BESIDE_ID))),
            "setup: the shape joins the active beside level",
        );
        let frame = world.get::<ChildOf>(created).expect("parent").parent();
        assert!(
            is_beside_level_frame(world, frame),
            "setup: the session frame parents the new root",
        );
        let drawn = world_translation(world, created);
        let stored = world
            .get::<regia_scene::prelude::Transform>(created)
            .expect("transform")
            .translation;
        let document = world
            .resource::<OpenLevels>()
            .extra
            .iter()
            .find(|(id, _)| *id == LevelId(Guid::from_u128(BESIDE_ID)))
            .map(|(id, _)| id.0.as_u128())
            .expect("beside document");
        save_level_document(world, document).expect("save beside");
        let mut fresh = regia_app::App::new();
        fresh.add_plugins(regia_scene::ScenePlugin);
        open_level_file(fresh.world_mut(), &beside_path).expect("reopen saved beside");
        let saved = fresh
            .world_mut()
            .query::<(&regia_scene::prelude::Name, &regia_scene::prelude::Transform)>()
            .iter(fresh.world())
            .find(|(name, _)| name.as_str() == "Cuboid")
            .map(|(_, transform)| transform.translation)
            .expect("the saved file has the cuboid");
        let file_offset = Vec3::X;
        assert!(
            (drawn - point).length() < 1e-3
                && (stored - file_offset).length() < 1e-3
                && (saved - file_offset).length() < 1e-3,
            "a shape created at {point:?} while the beside level is active must draw there and store the offset from the placement ({file_offset:?}); drawn={drawn:?}, stored={stored:?}, saved={saved:?}. The create stores the world point and the session frame parents it, so the draw is the placement applied twice and the save writes the world point as the file coordinate",
        );
    }

    /// KIB-020: a Content Browser drop joins the active beside-open level in file meters.
    /// Switching the viewport pane, then the active level, leaves that membership. Undo removes
    /// the drop and does not change the other level's members.
    #[test]
    fn kib_editor_layout_state_content_drop_targets_the_active_beside_level() {
        use crate::command::UndoStack;
        use crate::content::{ViewportDropAim, apply_content_drop};
        use crate::dnd::ContentKind;
        use crate::views::{ViewKind, ViewportLayout};
        use regia_scene::prelude::{LevelMember, Name, Transform};

        let host = placement_record(PLACEMENT, (100.0, 0.0, 40.0));
        let beside = level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), "");
        let (mut app, _root, _beside_path) = open_host_and_beside("beside-content-drop", &host, &beside);
        let world = app.world_mut();
        crate::mesh_source::register_level_types(world);
        set_active_level(world, Some(LevelId(Guid::from_u128(BESIDE_ID)))).expect("active beside");
        let host_before = level_guids(world, HOST_ID);
        let beside_before = level_guids(world, BESIDE_ID);
        world.insert_resource(ViewportDropAim {
            origin: Vec3::new(101.0, -5.0, 40.0),
            direction: Vec3::Y,
            target_depth: 5.0,
        });
        let point = crate::content::drop_position(world).0;
        let file = file_meters_of_viewport_point(world, point);
        assert!(
            (file - point).length() > 0.1,
            "setup: the beside frame must change file meters (point={point:?}, file={file:?})"
        );
        let mut open = world.get_resource::<OpenLevel>().cloned().expect("host document");
        let toast = apply_content_drop(
            world,
            &mut open,
            std::path::Path::new("/unused"),
            "assets/tone.wav",
            ContentKind::Other,
        );
        assert!(toast.starts_with("Spawned"), "{toast}");
        let mut dropped_query = world.query::<(Entity, &Name, &Transform, &LevelMember)>();
        let dropped = dropped_query
            .iter(world)
            .find(|(_, name, _, _)| name.as_str() == "tone")
            .map(|(entity, _, transform, member)| (entity, transform.translation, member.level()));
        let Some((entity, stored, level)) = dropped else {
            panic!("the drop did not spawn a named root");
        };
        assert_eq!(
            level,
            LevelId(Guid::from_u128(BESIDE_ID)),
            "the drop must join the active beside level, not the host"
        );
        assert!(
            (stored - file).length() < 1e-3,
            "the drop stores host meters {stored:?}, not the active level's file meters {file:?}"
        );
        let parent = world.get::<ChildOf>(entity).map(ChildOf::parent);
        assert!(
            parent.is_some_and(|parent| is_beside_level_frame(world, parent)),
            "the session frame parents the dropped root"
        );
        assert_eq!(
            level_guids(world, HOST_ID),
            host_before,
            "the host gains no member"
        );
        {
            let mut layout = world.get_resource_or_insert_with(ViewportLayout::default);
            layout.quad = true;
            layout.active = 2;
            layout.panes[0].kind = ViewKind::Top;
        }
        set_active_level(world, None).expect("host active again");
        assert_eq!(
            world.get::<LevelMember>(entity).map(LevelMember::level),
            Some(LevelId(Guid::from_u128(BESIDE_ID))),
            "a pane switch and a change of active level must leave the drop in the beside level"
        );
        assert_eq!(level_guids(world, HOST_ID), host_before);
        let mut stack = world
            .remove_resource::<UndoStack>()
            .expect("the drop is undoable");
        assert!(stack.undo(world), "undo the drop");
        world.insert_resource(stack);
        assert!(
            world.get_entity(entity).is_err(),
            "undo removes the dropped entity"
        );
        assert_eq!(
            level_guids(world, HOST_ID),
            host_before,
            "undo must not change the inactive host level"
        );
        assert_eq!(
            level_guids(world, BESIDE_ID),
            beside_before,
            "undo removes only the drop from the beside level"
        );
    }

    fn level_guids(world: &mut World, id: u128) -> std::collections::BTreeSet<u128> {
        let level = LevelId(Guid::from_u128(id));
        let mut found = std::collections::BTreeSet::new();
        let mut members = world.query::<(
            &regia_scene::prelude::EntityGuid,
            &regia_scene::prelude::LevelMember,
        )>();
        for (guid, member) in members.iter(world) {
            if member.level() == level {
                found.insert(guid.0.as_u128());
            }
        }
        found
    }

    /// Breaking a filled copy restores the hide, then undo puts the instance back and fills it
    /// again. The beside level is still open, so that copy has to stay hidden. The undo spawns
    /// new members and does not put the session hide back on them.
    #[test]
    fn an_undo_of_a_filled_break_hides_the_copy_again() {
        let host = format!(
            "{}{}",
            level_record(0x8210_0003, "host_thing", None, (0.0, 0.0, 0.0), ""),
            placement_record(PLACEMENT, (100.0, 0.0, 40.0))
        );
        let beside = level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), "");
        let root = regia_test_utils::TempDir::new("beside-undo-break");
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let host_path = assets.join("host.level.ron");
        let beside_path = assets.join("beside.level.ron");
        write_level(&host_path, HOST_ID, &host);
        write_level(&beside_path, BESIDE_ID, &beside);
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let open = open_level_file(app.world_mut(), &host_path).expect("open host");
        app.world_mut().insert_resource(open);
        app.update();
        let world = app.world_mut();
        let placement = entity_by_guid(world, PLACEMENT);
        let spawned = world
            .get::<regia_scene::placed::PlacedSpawned>(placement)
            .copied();
        assert!(
            spawned.is_some_and(|row| row.entities > 0),
            "setup: the placement fills before the beside open (spawned={spawned:?})",
        );
        open_level_document(world, &beside_path).expect("open beside");
        crate::placed_break::break_placed_undoable(world, placement).expect("break");
        let mut undo = world
            .remove_resource::<crate::command::UndoStack>()
            .expect("undo stack");
        undo.undo(world);
        world.insert_resource(undo);
        let placement = entity_by_guid(world, PLACEMENT);
        let members: Vec<Entity> = world
            .query::<(Entity, &regia_scene::placed::PlacedMember)>()
            .iter(world)
            .filter(|(_, member)| member.instance == placement)
            .map(|(entity, _)| entity)
            .collect();
        assert!(
            !members.is_empty(),
            "setup: undo respawns the instance and fills it",
        );
        for entity in &members {
            let visibility = world.get::<regia_scene::components::Visibility>(*entity).copied();
            let editor_hidden = world.get::<crate::visibility::EditorHidden>(*entity).is_some();
            assert!(
                visibility == Some(regia_scene::components::Visibility::Hidden) && editor_hidden,
                "undo of a break while the level is still open beside the host must hide the refilled copy; member {entity:?} visibility={visibility:?}, editor_hidden={editor_hidden}",
            );
        }
    }

    /// The hide recorded for a refilled copy is the visibility the member had before the hide.
    /// A later break of that copy drops the session hide, the same as the first break.
    #[test]
    fn an_undo_then_break_of_a_filled_copy_drops_the_session_hide() {
        let host = format!(
            "{}{}",
            level_record(0x8210_0003, "host_thing", None, (0.0, 0.0, 0.0), ""),
            placement_record(PLACEMENT, (100.0, 0.0, 40.0))
        );
        let beside = level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), "");
        let root = regia_test_utils::TempDir::new("beside-undo-then-break");
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let host_path = assets.join("host.level.ron");
        let beside_path = assets.join("beside.level.ron");
        write_level(&host_path, HOST_ID, &host);
        write_level(&beside_path, BESIDE_ID, &beside);
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let open = open_level_file(app.world_mut(), &host_path).expect("open host");
        app.world_mut().insert_resource(open);
        app.update();
        let world = app.world_mut();
        let placement = entity_by_guid(world, PLACEMENT);
        open_level_document(world, &beside_path).expect("open beside");
        crate::placed_break::break_placed_undoable(world, placement).expect("break");
        let mut undo = world
            .remove_resource::<crate::command::UndoStack>()
            .expect("undo stack");
        undo.undo(world);
        world.insert_resource(undo);
        let placement = entity_by_guid(world, PLACEMENT);
        let members: Vec<Entity> = world
            .query::<(Entity, &regia_scene::placed::PlacedMember)>()
            .iter(world)
            .filter(|(_, member)| member.instance == placement)
            .map(|(entity, _)| entity)
            .collect();
        assert!(!members.is_empty(), "setup: undo refills the placement");
        let broke = regia_scene::placed::break_placed(world, placement);
        assert!(broke.is_ok(), "the refilled copy still breaks: {broke:?}");
        for entity in &members {
            assert!(world.get_entity(*entity).is_ok(), "break keeps the former member");
            let visibility = world.get::<regia_scene::components::Visibility>(*entity).copied();
            let editor_hidden = world.get::<crate::visibility::EditorHidden>(*entity).is_some();
            assert!(
                visibility != Some(regia_scene::components::Visibility::Hidden) && !editor_hidden,
                "a break after undo must drop the session hide the refill recorded; member {entity:?} visibility={visibility:?}, editor_hidden={editor_hidden}",
            );
        }
    }

    /// The viewport point is in floating-origin space, the same space as the session frame.
    /// The file offset is meters from the placement, with the origin shift left on the frame.
    #[test]
    fn a_shape_created_under_a_floating_origin_stores_the_file_offset() {
        let host = format!(
            "{}{}",
            level_record(0x8210_0003, "host_thing", None, (0.0, 0.0, 0.0), ""),
            placement_record(PLACEMENT, (100.0, 0.0, 40.0))
        );
        let beside = level_record(MARKER, "marker", None, (0.0, 0.0, 0.0), "");
        let root = regia_test_utils::TempDir::new("beside-create-origin");
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let host_path = assets.join("host.level.ron");
        let beside_path = assets.join("beside.level.ron");
        write_level(&host_path, HOST_ID, &host);
        write_level(&beside_path, BESIDE_ID, &beside);
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.world_mut()
            .insert_resource(regia_scene::streaming::OriginOffset([1024.0, 0.0, 0.0]));
        let open = open_level_file(app.world_mut(), &host_path).expect("open host");
        app.world_mut().insert_resource(open);
        open_level_document(app.world_mut(), &beside_path).expect("open beside");
        let world = app.world_mut();
        set_active_level(world, Some(LevelId(Guid::from_u128(BESIDE_ID)))).expect("active beside");
        let point = Vec3::new(100.0 - 1024.0 + 1.0, 0.0, 40.0);
        let created = crate::shapes::create_shape_at(world, "cuboid", Some(point)).expect("create");
        let drawn = world_translation(world, created);
        let stored = world
            .get::<regia_scene::prelude::Transform>(created)
            .expect("transform")
            .translation;
        assert_near(
            drawn,
            point,
            "the shape draws at the viewport point under a floating origin",
        );
        assert_near(
            stored,
            Vec3::X,
            "the file translation is the offset from the placement, not the shifted viewport point",
        );
    }
}
