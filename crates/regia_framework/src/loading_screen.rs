// SPDX-License-Identifier: MPL-2.0
//! The project's loading-screen prefab (spec 14 § A4, ADR-7263).
//!
//! `Regia.toml` names it under `[project]`:
//!
//! ```toml
//! [project]
//! loading_screen = "ui/loading.prefab.ron"   # a path under assets/, or "asset:<guid>"
//! ```
//!
//! A path is a `.prefab.ron` under `assets/` (no absolute path, no `..`): when the app's plugins
//! finish (before the first frame's `Startup`, so before a game opens its first level)
//! [`LoadingScreenPlugin`] bakes it into the [`PrefabLibrary`] under its `.meta` id (a packaged
//! build without sidecars uses an id derived from the path) and sets
//! [`LevelManager::loading_screen`]; an app driven by `update` without `run` gets the same step
//! as a `Startup` system. `asset:<guid>` (or a bare guid) names a prefab or variant the
//! game registers itself. A game that set `loading_screen` itself keeps its own. A packaged game
//! has no `Regia.toml`: `regia package` writes the key into `build_info.json`, and the prefab is
//! read from the package's `assets/`, or from the `assets://` mount where it is no host file (the
//! APK, a mounted pak).
//!
//! While a `Replace` open waits for its data, the [`LevelManager`] keeps one instance of the
//! prefab alive, its root marked [`LoadingScreen`], and despawns it when the load completes,
//! fails or is unloaded. Each `PreUpdate`, after the level lifecycle, [`update_loading_screen`]
//! writes the level's load progress ([`crate::level_progress::level_load_progress`]) into
//! [`LoadingScreen::progress`]; the shown value never goes down for one level (a load set that
//! grows does not move a progress bar back). The prefab's own systems or scripts read it, and
//! the agent method `level.status` names the entity.

use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_scene::level::{LevelManager, LoadingScreen};
use regia_scene::prefab::{PrefabLibrary, PrefabTemplate};

/// The `[project]` key in `Regia.toml` naming the loading-screen prefab.
pub const LOADING_SCREEN_KEY: &str = "loading_screen";

/// Where the loading-screen prefab comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadingScreenSource {
    /// A `.prefab.ron` under the project's `assets/`, registered at startup.
    File(PathBuf),
    /// A prefab (or variant) the game registers in the [`PrefabLibrary`] itself.
    Asset(Guid),
}

/// The loading screen this run's `Regia.toml` names (inserted by [`install_loading_screen`]).
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct LoadingScreenSetting {
    /// The prefab.
    pub source: LoadingScreenSource,
}

/// Reads `Regia.toml`'s `[project] loading_screen` and keeps the loading screen's progress up to
/// date (part of `regia::DefaultPlugins`). Without the key it only adds the progress system,
/// which is idle while no loading screen is up.
#[derive(Debug, Default)]
pub struct LoadingScreenPlugin;

impl Plugin for LoadingScreenPlugin {
    fn build(&self, app: &mut App) {
        let root = regia_asset::detect_project_root();
        install_loading_screen(app, &root);
    }

    fn finish(&self, app: &mut App) {
        // Every plugin is built (the scene types are registered): register the prefab before
        // any `Startup` system can open a level.
        apply_loading_screen_setting(app.world_mut());
    }
}

/// What [`LoadingScreenPlugin`] does with the project at `project_root` (tests and tools call it
/// directly): adds [`update_loading_screen`] and, when the manifest (or, without one, the package's
/// `build_info.json`) names a loading screen, the [`LoadingScreenSetting`] and a `Startup` [`apply_loading_screen_setting`] (a no-op once the
/// plugin's `finish` applied it).
pub fn install_loading_screen(app: &mut App, project_root: &Path) {
    app.add_systems(
        PreUpdate,
        update_loading_screen.after(regia_scene::level::level_lifecycle),
    );
    #[cfg(feature = "net")]
    app.add_systems(
        PreUpdate,
        presentation_frame
            .after(update_loading_screen)
            .after(regia_net::session::net_session::net_session_system),
    );
    let (source, from) = if regia_core::brand::project_manifest(project_root).is_some() {
        (manifest_loading_screen(project_root), "Regia.toml")
    } else {
        (packaged_loading_screen(app), "build_info.json")
    };
    let Some(source) = source else {
        return;
    };
    tracing::info!(target: "regia_framework", ?source, "loading screen from {from}");
    app.insert_resource(LoadingScreenSetting { source })
        .add_systems(Startup, apply_loading_screen_setting);
}

// A reload of the same level has a new generation. Network travel and local load completion
// can occur on different updates, so never assign the previous generation to the next travel.
#[cfg(feature = "net")]
#[derive(Default)]
struct PresentationWatch {
    before_join: Option<u64>,
    active: Option<(u64, u32, u64)>,
    #[cfg(feature = "client")]
    first_clear: Option<(u64, u64)>,
}

#[cfg(feature = "net")]
fn presentation_frame(
    session: Option<ResMut<regia_net::NetSession>>,
    levels: Option<Res<LevelManager>>,
    mut watch: Local<PresentationWatch>,
    #[cfg(feature = "client")] time: Option<Res<regia_app::Time>>,
    #[cfg(feature = "client")] times: Option<Res<regia_render::PresentTimes>>,
) {
    let Some(levels) = levels else { return };
    let Some(level) = levels
        .current()
        .filter(|&id| levels.state(id) == Some(regia_scene::level::LevelState::Active))
    else {
        #[cfg(feature = "client")]
        {
            watch.first_clear = None;
        }
        return;
    };
    let generation = levels.load_generation(level);
    // An active menu can outlive the handshake. Its next present cannot prove that the
    // requested level has replaced it, even if the join snapshot already arrived.
    let Some(mut session) = session.filter(|s| s.client().is_some() || s.server().is_some()) else {
        watch.before_join = Some(generation);
        watch.active = None;
        return;
    };
    if watch.before_join == Some(generation) {
        return;
    }
    let (session_id, travel_id) = if let Some(server) = session.server() {
        (server.session_id(), server.travel_id())
    } else if let Some(client) = session.client()
        && let Some(welcome) = client.welcome()
    {
        (welcome.session_id, client.travel_id())
    } else {
        watch.active = None;
        return;
    };
    if let Some((previous, travel, load)) = watch.active
        && previous == session_id
        && travel != travel_id
        && load == generation
    {
        return;
    }
    let active = (session_id, travel_id, generation);
    if watch.active != Some(active) {
        watch.active = Some(active);
        #[cfg(feature = "client")]
        {
            watch.first_clear = None;
        }
        if let Some(server) = session.server_mut() {
            server.presentation_level_active(travel_id);
            // Without `client` nothing follows this block.
            #[cfg(feature = "client")]
            return;
        }
    }
    #[cfg(feature = "client")]
    if session.client().is_some() {
        if !session.auto_presentation_ready
            || levels.loading_screen.is_none()
            || levels.loading_screen_entity().is_some()
        {
            watch.first_clear = None;
            return;
        }
        let Some(times) = times else { return };
        // Match the render surface's frame numbering, including apps without a Time resource.
        let frame = time
            .as_deref()
            .map_or_else(|| times.presents(), regia_app::Time::frame_count);
        let (first, recorded) = *watch.first_clear.get_or_insert((frame, times.recorded()));
        if times.recorded() > recorded && times.last().is_some_and(|stamp| stamp.frame >= first) {
            session.presentation_ready(travel_id);
        }
    }
}

/// The loading screen `<project_root>/Regia.toml` names, if any: `asset:<guid>` or a bare guid
/// is [`LoadingScreenSource::Asset`]; anything else is a path under `assets/`
/// ([`LoadingScreenSource::File`]), ignored (with a warning) when it is absolute or uses `..`.
#[must_use]
pub fn manifest_loading_screen(project_root: &Path) -> Option<LoadingScreenSource> {
    let manifest = regia_core::brand::project_manifest(project_root)?;
    let text = std::fs::read_to_string(&manifest).ok()?;
    let value: toml::Value = match toml::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(target: "regia_framework", "{}: {err}; no loading screen", manifest.display());
            return None;
        }
    };
    let text = value.get("project")?.get(LOADING_SCREEN_KEY)?.as_str()?;
    loading_screen_source(text, |rel| project_root.join("assets").join(rel))
}

/// What the key's `text` names; `place` puts a path under `assets/` where its file is.
fn loading_screen_source(text: &str, place: impl FnOnce(&Path) -> PathBuf) -> Option<LoadingScreenSource> {
    let text = text.trim();
    if let Ok(id) = text.strip_prefix("asset:").unwrap_or(text).parse::<Guid>() {
        return Some(LoadingScreenSource::Asset(id));
    }
    let rel = crate::start_level::path_under_assets(LOADING_SCREEN_KEY, text)?;
    Some(LoadingScreenSource::File(place(&rel)))
}

/// The loading screen of the package's `build_info.json`.
#[cfg(any(feature = "client", feature = "media"))]
fn packaged_loading_screen(app: &mut App) -> Option<LoadingScreenSource> {
    crate::packaged_config::ensure_loaded(app.world_mut());
    let package = app.world().resource::<crate::packaged_config::PackagedConfig>();
    // An unreadable report was logged when it was loaded.
    loading_screen_source(package.loading_screen().ok()??, |rel| package.asset_path(rel))
}

/// A build without the packaged configuration (a dedicated server) shows no loading screen.
#[cfg(not(any(feature = "client", feature = "media")))]
fn packaged_loading_screen(_app: &mut App) -> Option<LoadingScreenSource> {
    None
}

/// The text of the prefab file at `path`: the host file, else the same file below `assets/` in the
/// `assets://` mount (a packaged APK, a mounted pak).
fn read_prefab_text(world: &World, path: &Path) -> std::io::Result<String> {
    use regia_platform::{MountPoint, Vfs, VfsPath};
    let missing = match std::fs::read_to_string(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => err,
        read => return read,
    };
    let mounted = crate::start_level::below_assets(world, path)
        .and_then(|rel| Some(rel.to_str()?.replace('\\', "/")))
        .and_then(|rel| VfsPath::root(MountPoint::Assets).join(&rel).ok())
        .and_then(|name| world.get_resource::<Vfs>()?.read_sync(&name).ok());
    let Some(bytes) = mounted else {
        return Err(missing);
    };
    String::from_utf8(bytes.to_vec()).map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

/// The id of the prefab file at `path`: its `.meta` sidecar's, else one derived from the path
/// below `assets/` (a packaged build ships no sidecars; the id only has to agree with itself).
fn prefab_id_of(path: &Path) -> Guid {
    if let Ok(bytes) = std::fs::read(regia_asset::meta_path_for(path))
        && let Ok(meta) = regia_asset::MetaSidecar::from_ron(&bytes)
    {
        return meta.id.0;
    }
    let text = path.to_string_lossy().replace('\\', "/");
    let key = text.rfind("assets/").map_or(text.as_str(), |at| &text[at..]);
    let hash = blake3::hash(key.as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    Guid::from_u128(u128::from_le_bytes(bytes).max(1))
}

/// Reads, bakes and registers the loading-screen prefab file; `None` (logged) when it fails.
fn register_prefab_file(world: &mut World, path: &Path) -> Option<Guid> {
    let text = match read_prefab_text(world, path) {
        Ok(text) => text,
        Err(err) => {
            tracing::warn!(target: "regia_framework", "loading screen {}: {err}", path.display());
            return None;
        }
    };
    let file = match regia_scene::format::SceneFile::from_ron_str(&text) {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(target: "regia_framework", "loading screen {}: {err}", path.display());
            return None;
        }
    };
    let id = prefab_id_of(path);
    let registry = world
        .get_resource::<regia_ecs::reflect::AppTypeRegistry>()?
        .0
        .clone();
    let template = match PrefabTemplate::from_scene_file(id, &file, &registry.read()) {
        Ok(template) => template,
        Err(err) => {
            tracing::warn!(target: "regia_framework", "loading screen {}: bake: {err}", path.display());
            return None;
        }
    };
    for warning in &template.warnings {
        tracing::warn!(target: "regia_framework", "loading screen {}: {warning}", path.display());
    }
    world
        .get_resource_or_insert_with::<PrefabLibrary>(PrefabLibrary::default)
        .insert(template);
    Some(id)
}

/// Registers the [`LoadingScreenSetting`]'s prefab and sets [`LevelManager::loading_screen`],
/// unless it is already set (by an earlier call or by the game). Idle without the setting.
pub fn apply_loading_screen_setting(world: &mut World) {
    let Some(setting) = world.get_resource::<LoadingScreenSetting>().cloned() else {
        return;
    };
    if !world.contains_resource::<LevelManager>() {
        tracing::warn!(target: "regia_framework", "a loading screen needs regia_scene's ScenePlugin (no LevelManager)");
        return;
    }
    if world.resource::<LevelManager>().loading_screen.is_some() {
        return;
    }
    let id = match &setting.source {
        LoadingScreenSource::Asset(id) => Some(*id),
        LoadingScreenSource::File(path) => register_prefab_file(world, path),
    };
    if let Some(id) = id {
        world.resource_mut::<LevelManager>().loading_screen = Some(id);
    }
}

/// `PreUpdate`, after the level lifecycle: writes the shown level's load progress into the live
/// [`LoadingScreen`]. The value only goes up while the level stays the same; idle without a
/// loading screen.
pub fn update_loading_screen(world: &mut World) {
    let Some(entity) = world
        .get_resource::<LevelManager>()
        .and_then(LevelManager::loading_screen_entity)
    else {
        return;
    };
    let _span = tracing::debug_span!(target: "regia_framework", "loading_screen_progress").entered();
    let Some(screen) = world.get::<LoadingScreen>(entity).copied() else {
        return;
    };
    let Some(progress) = crate::level_progress::level_load_progress(world, screen.level) else {
        return;
    };
    if progress > screen.progress
        && let Some(mut live) = world.get_mut::<LoadingScreen>(entity)
    {
        live.progress = progress;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::level_progress::level_load_set_name;
    use regia_asset::{LoadKind, LoadSet, LoadSets, MetaSidecar};
    use regia_core::id::Guid;
    use regia_scene::ScenePlugin;
    use regia_scene::level::{
        Level, LevelId, LevelLibrary, LevelManager, LoadMode, LoadingScreen, open_level,
    };
    use regia_scene::prefab::PrefabInstance;
    use std::path::{Path, PathBuf};

    const SCREEN: Guid = Guid::from_u128(0x8b6f_2a11_0000_4000_8000_0000_0000_105c);

    const PREFAB: &str = r#"(format_version: 1, entities: [
        (guid: "8b6f2a11-0000-4000-8000-0000000010a1", name: "LoadingRoot", components: {
            "regia_scene::transform::Transform": (translation: (0.0, 0.0, 0.0)),
        }),
    ])"#;

    const LEVEL: &str = r#"(format_version: 1, entities: [
        (guid: "8b6f2a11-0000-4000-8000-0000000010b1", name: "in_level", components: {}),
    ])"#;

    /// A project whose `Regia.toml` names `ui/loading.prefab.ron` as its loading screen.
    pub(super) fn project(tag: &str) -> PathBuf {
        let root = regia_test_utils::unique_temp_dir(tag);
        std::fs::create_dir_all(root.join("assets/ui")).expect("dir");
        std::fs::write(
            root.join("Regia.toml"),
            "[project]\nname = \"g\"\nloading_screen = \"ui/loading.prefab.ron\"\n",
        )
        .expect("manifest");
        let prefab = root.join("assets/ui/loading.prefab.ron");
        std::fs::write(&prefab, PREFAB).expect("prefab");
        write_meta(&prefab, SCREEN);
        root
    }

    fn write_meta(path: &Path, id: Guid) {
        let sidecar = MetaSidecar::new("prefab_ron", regia_asset::AssetId(id));
        std::fs::write(
            regia_asset::meta_path_for(path),
            sidecar.to_ron_string().expect("meta"),
        )
        .expect("write meta");
    }

    pub(super) fn app(root: &Path) -> (App, LoadSets) {
        let mut app = App::new();
        app.add_plugins(ScenePlugin);
        let sets = LoadSets::default();
        app.insert_resource(sets.clone());
        install_loading_screen(&mut app, root);
        app.update();
        (app, sets)
    }

    /// Entities carrying [`LoadingScreen`], with their progress.
    fn screens(app: &mut App) -> Vec<(Entity, LoadingScreen)> {
        let mut query = app.world_mut().query::<(Entity, &LoadingScreen)>();
        let mut out: Vec<(Entity, LoadingScreen)> = query.iter(app.world()).map(|(e, s)| (e, *s)).collect();
        out.sort_by_key(|(entity, _)| *entity);
        out
    }

    #[test]
    fn the_manifest_names_the_loading_screen_prefab_and_its_template_is_registered() {
        let root = project("loading_screen_manifest");
        assert_eq!(
            manifest_loading_screen(&root),
            Some(LoadingScreenSource::File(
                root.join("assets/ui/loading.prefab.ron")
            ))
        );
        let (app, _) = app(&root);
        assert_eq!(
            app.world().resource::<LevelManager>().loading_screen,
            Some(SCREEN)
        );
        assert!(
            app.world()
                .resource::<regia_scene::prefab::PrefabLibrary>()
                .get(SCREEN)
                .is_some(),
            "the prefab is baked into the library at startup"
        );
        // An asset id instead of a path, and no key at all.
        let id_root = regia_test_utils::unique_temp_dir("loading_screen_manifest_id");
        std::fs::write(
            id_root.join("Regia.toml"),
            format!("[project]\nloading_screen = \"asset:{SCREEN}\"\n"),
        )
        .expect("manifest");
        assert_eq!(
            manifest_loading_screen(&id_root),
            Some(LoadingScreenSource::Asset(SCREEN))
        );
        std::fs::write(id_root.join("Regia.toml"), "[project]\nname = \"g\"\n").expect("manifest");
        assert_eq!(manifest_loading_screen(&id_root), None);
        // A path that leaves assets/ is ignored.
        std::fs::write(
            id_root.join("Regia.toml"),
            "[project]\nloading_screen = \"../x.prefab.ron\"\n",
        )
        .expect("manifest");
        assert_eq!(manifest_loading_screen(&id_root), None);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&id_root);
    }

    /// A packaged game has no `Regia.toml`: the prefab comes from `build_info.json`, beside the
    /// executable or (a package without a host directory) from the `assets://` mount, and shows
    /// while a level loads.
    #[test]
    #[cfg(any(feature = "client", feature = "media"))]
    fn a_packaged_game_uses_the_loading_screen_of_its_build_info() {
        use crate::packaged_config::PackagedConfig;
        use regia_platform::{DirMount, MountPoint, Vfs};
        let staged = |info: &str| {
            let root = regia_test_utils::unique_temp_dir("loading_screen_packaged");
            std::fs::create_dir_all(root.join("assets/ui")).expect("dir");
            std::fs::write(root.join("build_info.json"), info).expect("build info");
            std::fs::write(root.join("assets/ui/loading.prefab.ron"), PREFAB).expect("prefab");
            root
        };
        let started = |root: &Path, mounted: bool| {
            let mut app = App::new();
            app.add_plugins(ScenePlugin);
            let mount = DirMount::read_only(root);
            app.insert_resource(if mounted {
                PackagedConfig::read_mount(&mount)
            } else {
                PackagedConfig::read_directory(root)
            });
            let mut vfs = Vfs::new();
            if mounted {
                vfs.mount(MountPoint::Assets, DirMount::read_only(root.join("assets")));
            }
            app.insert_resource(vfs);
            install_loading_screen(&mut app, root);
            app.update();
            app
        };
        let root = staged(r#"{"loading_screen":"ui/loading.prefab.ron"}"#);
        let mut ids = Vec::new();
        for mounted in [false, true] {
            let mut app = started(&root, mounted);
            let prefab = app.world().resource::<LevelManager>().loading_screen;
            assert!(prefab.is_some(), "mounted: {mounted}");
            ids.push(prefab);
            let level = LevelId(Guid::from_u128(0x1e7e_9ac6));
            open_level(app.world_mut(), level, LoadMode::Replace).expect("open");
            assert_eq!(screens(&mut app).len(), 1, "mounted: {mounted}");
        }
        assert_eq!(ids[0], ids[1], "one id wherever the prefab is read from");
        let _ = std::fs::remove_dir_all(&root);

        for (info, expected) in [
            ("{}".to_string(), None),
            (r#"{"loading_screen":""}"#.to_string(), None),
            (r#"{"loading_screen":"../x.prefab.ron"}"#.to_string(), None),
            (format!(r#"{{"loading_screen":"asset:{SCREEN}"}}"#), Some(SCREEN)),
        ] {
            let root = staged(&info);
            let app = started(&root, false);
            assert_eq!(
                app.world().resource::<LevelManager>().loading_screen,
                expected,
                "{info}"
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// Acceptance (spec 14 § A4): an `open_level` with a loading-screen prefab has the prefab
    /// entity on every load frame, its progress never goes down, and none is left after.
    #[test]
    fn a_loading_screen_shows_on_every_load_frame_with_monotonic_progress_and_goes_after() {
        let root = project("loading_screen_frames");
        let (mut app, sets) = app(&root);
        let id = LevelId(Guid::from_u128(0x1e7e_105c));
        open_level(app.world_mut(), id, LoadMode::Replace).expect("open");

        // The frame of the call already has it.
        let first = screens(&mut app);
        assert_eq!(first.len(), 1, "one loading screen: {first:?}");
        let screen = first[0].0;
        assert_eq!(first[0].1.level, id);
        assert_eq!(
            app.world()
                .get::<PrefabInstance>(screen)
                .map(PrefabInstance::prefab_guid),
            Some(SCREEN),
            "the loading screen is an instance of the project's prefab"
        );
        assert_eq!(
            app.world().resource::<LevelManager>().loading_screen_entity(),
            Some(screen)
        );

        let mut set = LoadSet::new(level_load_set_name(id));
        for key in ["a", "b", "c", "d"] {
            set.push(LoadKind::Texture, key, 0, 0);
        }
        sets.define(set);
        let mut seen = vec![0.0f32];
        for key in ["a", "b", "c", "d"] {
            sets.mark_resident(LoadKind::Texture, key);
            app.update();
            let now = screens(&mut app);
            assert_eq!(now.len(), 1, "the screen stays while the level loads");
            assert_eq!(now[0].0, screen, "the same entity every frame");
            seen.push(now[0].1.progress);
        }
        // A redefined, larger set must not move the shown progress back.
        let mut bigger = LoadSet::new(level_load_set_name(id));
        for key in ["a", "b", "c", "d", "e", "f", "g", "h"] {
            bigger.push(LoadKind::Texture, key, 0, 0);
        }
        sets.define(bigger);
        app.update();
        seen.push(screens(&mut app)[0].1.progress);
        assert!(
            seen.windows(2).all(|pair| pair[1] >= pair[0]),
            "progress went down: {seen:?}"
        );
        assert_eq!(seen[1], 0.25, "{seen:?}");
        assert!(*seen.last().expect("seen") < 1.0, "{seen:?}");

        let mut level = Level::from_scene_file(id, Default::default());
        level.scene = regia_scene::format::SceneFile::from_ron_str(LEVEL).expect("level");
        app.world_mut().resource_mut::<LevelLibrary>().insert(level);
        app.update();
        assert!(
            screens(&mut app).is_empty(),
            "no loading screen once the level is active"
        );
        assert!(
            app.world().get_entity(screen).is_err(),
            "the prefab instance is despawned"
        );
        assert_eq!(
            app.world().resource::<LevelManager>().loading_screen_entity(),
            None
        );
        assert_eq!(
            crate::level_progress::level_load_progress(app.world(), id),
            Some(1.0)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two `Replace` opens waiting at once share one screen, which shows the newer level and
    /// stays until neither waits.
    #[test]
    fn two_waiting_replace_opens_share_one_screen_until_both_are_done() {
        let root = project("loading_screen_two");
        let (mut app, _) = app(&root);
        let first = LevelId(Guid::from_u128(0x1e7e_0001));
        let second = LevelId(Guid::from_u128(0x1e7e_0002));
        open_level(app.world_mut(), first, LoadMode::Replace).expect("open first");
        let screen = screens(&mut app)[0].0;
        open_level(app.world_mut(), second, LoadMode::Replace).expect("open second");
        let now = screens(&mut app);
        assert_eq!(now.len(), 1, "one screen for both: {now:?}");
        assert_eq!(now[0].0, screen, "the same instance");
        assert_eq!(now[0].1.level, second, "it shows the newer open");

        app.world_mut()
            .resource_mut::<LevelLibrary>()
            .insert(Level::from_scene_file(first, Default::default()));
        app.update();
        assert_eq!(screens(&mut app).len(), 1, "the second open still waits");
        app.world_mut()
            .resource_mut::<LevelLibrary>()
            .insert(Level::from_scene_file(second, Default::default()));
        app.update();
        assert!(screens(&mut app).is_empty());
        assert_eq!(app.world().resource::<LevelManager>().current(), Some(second));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Acceptance: a load that fails (its file does not validate) also removes the screen, and
    /// a load whose data is already present shows none; an additive load shows none.
    #[test]
    fn a_failed_load_removes_the_loading_screen() {
        let root = project("loading_screen_failed");
        let (mut app, _) = app(&root);
        let id = LevelId(Guid::from_u128(0x01e7_ebad));
        open_level(app.world_mut(), id, LoadMode::Replace).expect("open");
        let screen = screens(&mut app)[0].0;
        app.update();
        assert_eq!(screens(&mut app).len(), 1);

        let mut level = Level::from_scene_file(id, Default::default());
        // Parsing validates, so the duplicate guid is added after: the load's own validation
        // refuses it.
        let mut scene = regia_scene::format::SceneFile::from_ron_str(
            r#"(format_version: 1, entities: [
            (guid: "8b6f2a11-0000-4000-8000-0000000010c1", name: "a", components: {}),
        ])"#,
        )
        .expect("parses");
        let twin = scene.entities[0].clone();
        scene.entities.push(twin);
        assert!(scene.validate().is_err(), "the level does not validate");
        level.scene = scene;
        app.world_mut().resource_mut::<LevelLibrary>().insert(level);
        app.update();
        assert_eq!(
            app.world().resource::<LevelManager>().state(id),
            None,
            "the failed level is not tracked"
        );
        assert!(
            screens(&mut app).is_empty(),
            "a failed load removes the loading screen"
        );
        assert!(app.world().get_entity(screen).is_err());

        // Unloading a level that is still loading (a cancel) removes it too.
        let other = LevelId(Guid::from_u128(0x1e7e_ca9c));
        open_level(app.world_mut(), other, LoadMode::Replace).expect("open");
        assert_eq!(screens(&mut app).len(), 1);
        regia_scene::level::unload_level(app.world_mut(), other).expect("unload");
        assert!(
            screens(&mut app).is_empty(),
            "a cancelled load removes the loading screen"
        );

        // Data already present: the load completes in the call, no screen; additive: none.
        let ready = LevelId(Guid::from_u128(0x1e7e_00ad));
        app.world_mut()
            .resource_mut::<LevelLibrary>()
            .insert(Level::from_scene_file(ready, Default::default()));
        open_level(app.world_mut(), ready, LoadMode::Replace).expect("open");
        assert!(screens(&mut app).is_empty());
        let streamed = LevelId(Guid::from_u128(0x1e7e_0add));
        open_level(app.world_mut(), streamed, LoadMode::Additive).expect("open");
        assert!(
            screens(&mut app).is_empty(),
            "an additive load shows no loading screen"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(all(test, feature = "net", feature = "client"))]
mod presentation_tests {
    use super::*;
    use regia_net::session::{ConnectOptions, HostOptions};
    use regia_net::{LoopbackNet, NetSession, PresentationBarrier};
    use regia_render::{PresentStamp, PresentTimeSource, PresentTimes};
    use regia_scene::level::{Level, LevelId, LevelLibrary, LoadMode, open_level};

    fn frame(app: &mut App) {
        app.world_mut()
            .resource_mut::<regia_app::Time>()
            .advance(std::time::Duration::from_millis(16));
        app.update();
    }

    fn pump(server: &mut NetSession, app: &mut App) {
        for _ in 0..20 {
            let mut client = app.world_mut().resource_mut::<NetSession>();
            client.advance_manual_clock(10);
            client.update();
            server.advance_manual_clock(10);
            server.update();
        }
    }

    fn stamp(app: &mut App, frame: u64) {
        assert!(
            app.world_mut()
                .resource_mut::<PresentTimes>()
                .record(PresentStamp {
                    frame,
                    at: std::time::Instant::now(),
                    source: PresentTimeSource::Cpu,
                })
        );
    }

    #[test]
    fn automatic_report_needs_a_present_from_the_active_uncovered_level() {
        let root = super::tests::project("presentation_ready");
        let (mut app, _) = super::tests::app(&root);
        let net = LoopbackNet::new();
        let addr = ([127, 0, 0, 1], 7777).into();
        let menu = LevelId(Guid::from_u128(310));
        app.world_mut()
            .resource_mut::<LevelLibrary>()
            .insert(Level::from_scene_file(menu, Default::default()));
        open_level(app.world_mut(), menu, LoadMode::Replace).expect("open menu");
        app.insert_resource(NetSession::default())
            .init_resource::<regia_app::Time>();
        frame(&mut app);
        assert_eq!(app.world().resource::<LevelManager>().current(), Some(menu));
        let mut server = NetSession::default();
        server.set_manual_clock(0);
        server
            .host_on(net.bind(addr).expect("bind host"), HostOptions::default(), true)
            .expect("host");
        let mut client = NetSession::default();
        client.set_manual_clock(0);
        client
            .connect_on(
                net.bind(([127, 0, 0, 1], 0).into()).expect("bind client"),
                addr,
                ConnectOptions::default(),
            )
            .expect("connect");
        app.insert_resource(client)
            .init_resource::<PresentTimes>()
            .init_resource::<regia_app::Time>();
        pump(&mut server, &mut app);
        frame(&mut app);
        let menu_frame = app.world().resource::<regia_app::Time>().frame_count();
        stamp(&mut app, menu_frame);
        frame(&mut app);
        pump(&mut server, &mut app);
        assert!(matches!(
            server.presentation_barrier().expect("host"),
            PresentationBarrier::Waiting(_)
        ));
        let id = LevelId(Guid::from_u128(311));
        open_level(app.world_mut(), id, LoadMode::Replace).expect("open");
        frame(&mut app);
        assert!(
            app.world()
                .resource::<LevelManager>()
                .loading_screen_entity()
                .is_some()
        );
        let covered = app.world().resource::<regia_app::Time>().frame_count();
        stamp(&mut app, covered);
        app.world_mut()
            .resource_mut::<LevelLibrary>()
            .insert(Level::from_scene_file(id, Default::default()));
        frame(&mut app);
        assert_eq!(app.world().resource::<LevelManager>().current(), Some(id));
        assert!(
            app.world()
                .resource::<LevelManager>()
                .loading_screen_entity()
                .is_none()
        );
        // A late timing for the last covered frame is still from the old view.
        stamp(&mut app, covered);
        frame(&mut app);
        pump(&mut server, &mut app);
        assert!(matches!(
            server.server_mut().expect("host").presentation_barrier(),
            PresentationBarrier::Waiting(_)
        ));
        let visible = app.world().resource::<regia_app::Time>().frame_count();
        stamp(&mut app, visible);
        frame(&mut app);
        pump(&mut server, &mut app);
        assert_eq!(
            server.server_mut().expect("host").presentation_barrier(),
            PresentationBarrier::Ready
        );

        server.travel("next").expect("travel");
        pump(&mut server, &mut app);
        frame(&mut app);
        let previous = app.world().resource::<regia_app::Time>().frame_count();
        stamp(&mut app, previous);
        frame(&mut app);
        pump(&mut server, &mut app);
        assert!(matches!(
            server.server_mut().expect("host").presentation_barrier(),
            PresentationBarrier::Waiting(_)
        ));
        open_level(app.world_mut(), id, LoadMode::Replace).expect("reopen");
        frame(&mut app);
        let reloaded = app.world().resource::<regia_app::Time>().frame_count();
        stamp(&mut app, reloaded);
        frame(&mut app);
        pump(&mut server, &mut app);
        assert_eq!(
            server.server_mut().expect("host").presentation_barrier(),
            PresentationBarrier::Ready
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}
