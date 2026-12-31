// SPDX-License-Identifier: MPL-2.0
//! `regia run --level L` (`docs/specs/21-tooling-and-packaging.md` § 1): the game starts in
//! level `L` instead of the one its own code opens.
//!
//! The CLI resolves `L` and passes the absolute path in [`START_LEVEL_ENV`]. [`StartLevelPlugin`]
//! (part of `regia::DefaultPlugins`) reads it once; on the first `Update`, after the game's own
//! `Startup` systems, the level (a `.level.ron` file or a `.level.d` directory, with the layer
//! definitions it binds and the levels it places, [`crate::level_assets`]) is read and opened with
//! [`LoadMode::Replace`], so it replaces any level the game opened. In a `--dev` run a save of it
//! ([`regia_asset::SourceAssetChanged`]) re-opens it (live reload; entities marked
//! [`regia_scene::level::Persistent`], such as a game's camera rig, stay). A file that does not
//! read or parse is logged and the current level stays.
//!
//! Without the variable the project's `Regia.toml` `[project] startup_level` is the start level
//! (ADR-7203), opened the same way unless the game's own `Startup` already opened a level. A
//! packaged game has no `Regia.toml`: `regia package` writes the key into `build_info.json`, and
//! the level is read from the package's `assets/`, or from the `assets://` mount where it is no
//! host file (the APK, a mounted pak). Without any of them the plugin adds nothing. A game that
//! adds no `regia_scene` `ScenePlugin` of its own gets it with its start level.

use std::path::{Component, Path, PathBuf};

use regia_app::prelude::*;
use regia_scene::level::{LevelId, LevelManager, LoadMode, open_level};
use regia_scene::level_dir::containing_level_dir;
use regia_scene::streaming::{StreamedLevelOpener, StreamedOpen};

/// Environment variable carrying the absolute path of the start level (`regia run --level`).
pub const START_LEVEL_ENV: &str = "REGIA_START_LEVEL";

/// The start level requested for this run.
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct StartLevel {
    /// The `.level.ron` file or `.level.d` directory.
    pub path: PathBuf,
    /// The id it was opened under (after the first update).
    pub opened: Option<LevelId>,
    /// Re-open on the next update (set at start and when the file changes).
    pub dirty: bool,
    /// Open only when no level is loaded or loading yet: the manifest's `startup_level` does not
    /// replace a level the game's own `Startup` opened (`regia run --level` does).
    pub if_no_level: bool,
}

impl StartLevel {
    /// A request for `path`, opened at the next chance.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            opened: None,
            dirty: true,
            if_no_level: false,
        }
    }
}

/// Opens the [`START_LEVEL_ENV`] level after the game's startup and re-opens it when it changes.
#[derive(Debug, Default)]
pub struct StartLevelPlugin;

impl Plugin for StartLevelPlugin {
    fn build(&self, app: &mut App) {
        let flag = regia_core::brand::env_var_os(START_LEVEL_ENV);
        let root = regia_asset::detect_project_root();
        // A dev launch on a device (ADR-8472) names its start level in the intent extra.
        let dev = crate::dev_launch::from_launch_intent();
        install_dev_launch(app, dev, flag, &root);
    }

    fn finish(&self, app: &mut App) {
        // Every plugin of the game is built: a game that added no scene plugin has nothing to open
        // its start level with.
        if app.world().contains_resource::<StartLevel>() && !app.world().contains_resource::<LevelManager>() {
            app.add_plugins(regia_scene::ScenePlugin);
        }
    }
}

/// [`StartLevelPlugin`] with the dev launch options read: inserts `dev` as a resource (its
/// arguments and agent transport), and its start level (a path under `assets/`, read from the VFS
/// when it is not a file, [`crate::dev_launch::materialize_level`]) stands in for an empty `flag`.
pub fn install_dev_launch(
    app: &mut App,
    dev: Option<crate::dev_launch::DevLaunch>,
    flag: Option<std::ffi::OsString>,
    project_root: &Path,
) {
    let level = dev.as_ref().and_then(|d| d.start_level.clone());
    if let Some(dev) = dev {
        app.insert_resource(dev);
    }
    let flag = flag
        .filter(|p| !p.is_empty())
        .or_else(|| level.map(std::ffi::OsString::from));
    install_start_level(app, flag, project_root);
}

/// Picks this run's start level and installs it (what [`StartLevelPlugin`] does with
/// [`START_LEVEL_ENV`] and the detected project root; tests call it directly).
///
/// A non-empty `flag` (`regia run --level`) wins. Otherwise the project's `Regia.toml`
/// `[project] startup_level` (a path under `assets/`) is the start level, opened only when the
/// game's own `Startup` opened no level ([`StartLevel::if_no_level`], ADR-7203). Without a manifest
/// at `project_root` the same key of the package's `build_info.json` is used, under the same rules.
/// Without any of them, nothing is installed.
pub fn install_start_level(app: &mut App, flag: Option<std::ffi::OsString>, project_root: &Path) {
    if let Some(path) = flag.filter(|p| !p.is_empty()) {
        tracing::info!(target: "regia_framework", path = %Path::new(&path).display(), "start level requested");
        add_start_level(app, StartLevel::new(PathBuf::from(path)));
        return;
    }
    let (path, source) = if regia_core::brand::project_manifest(project_root).is_some() {
        (manifest_startup_level(project_root), "Regia.toml")
    } else {
        (packaged_startup_level(app), "build_info.json")
    };
    let Some(path) = path else {
        return;
    };
    tracing::info!(target: "regia_framework", path = %path.display(), "start level from {source}");
    let mut start = StartLevel::new(path);
    start.if_no_level = true;
    add_start_level(app, start);
}

/// `assets/<startup_level>` from `<project_root>/Regia.toml`, when the manifest names one that
/// stays under `assets/` (no absolute path, no `..`). A missing or unreadable manifest is `None`.
#[must_use]
pub fn manifest_startup_level(project_root: &Path) -> Option<PathBuf> {
    let manifest = regia_core::brand::project_manifest(project_root)?;
    let text = std::fs::read_to_string(&manifest).ok()?;
    let value: toml::Value = match toml::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(target: "regia_framework", "{}: {err}; no startup level", manifest.display());
            return None;
        }
    };
    let rel = value.get("project")?.get("startup_level")?.as_str()?;
    Some(
        project_root
            .join("assets")
            .join(path_under_assets("startup_level", rel)?),
    )
}

/// The start level of the package's `build_info.json`.
#[cfg(any(feature = "client", feature = "media"))]
fn packaged_startup_level(app: &mut App) -> Option<PathBuf> {
    crate::packaged_config::ensure_loaded(app.world_mut());
    let package = app.world().resource::<crate::packaged_config::PackagedConfig>();
    // An unreadable report was logged when it was loaded.
    let rel = path_under_assets("startup_level", package.startup_level().ok()??)?;
    Some(package.asset_path(&rel))
}

/// A build without the packaged configuration (a dedicated server) has no start level of its own.
#[cfg(not(any(feature = "client", feature = "media")))]
fn packaged_startup_level(_app: &mut App) -> Option<PathBuf> {
    None
}

/// The value of the project key `key` as a path under `assets/`: `None` for an empty value, and
/// (with a warning) for one that leaves `assets/` (an absolute path or a `..`).
pub(crate) fn path_under_assets(key: &str, value: &str) -> Option<PathBuf> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let mut rel = PathBuf::new();
    for component in Path::new(value).components() {
        match component {
            Component::Normal(part) => rel.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                tracing::warn!(target: "regia_framework", "ignoring {key} `{value}`: it leaves assets/");
                return None;
            }
        }
    }
    Some(rel)
}

/// The name of `path` in the `assets://` mount. The package root is stripped once, because both
/// the installation path and the key can contain `assets`; a path outside the package counts from
/// its last `assets` folder. `None` when nothing follows the folder.
pub(crate) fn below_assets<'a>(_world: &World, path: &'a Path) -> Option<&'a Path> {
    #[cfg(any(feature = "client", feature = "media"))]
    if let Some(package) = _world.get_resource::<crate::packaged_config::PackagedConfig>()
        && let Ok(rel) = path.strip_prefix(package.asset_path(Path::new("")))
    {
        return (!rel.as_os_str().is_empty()).then_some(rel);
    }
    let mut parts = path.components();
    let mut below = None;
    while let Some(part) = parts.next() {
        if part.as_os_str() == "assets" {
            below = Some(parts.as_path());
        }
    }
    below.filter(|rel| !rel.as_os_str().is_empty())
}

/// Installs `start` and the systems that open and live-reload it (what [`StartLevelPlugin`]
/// does for the environment variable; tests and tools call it directly).
pub fn add_start_level(app: &mut App, start: StartLevel) {
    app.insert_resource(start)
        .add_message::<regia_asset::SourceAssetChanged>()
        .add_systems(Update, (watch_start_level, open_start_level).chain());
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// `Update`: marks the start level dirty when its file changed on disk (in either spelling of the
/// level: a change inside `town.level.d` reloads a start level named `town.level.ron`).
pub fn watch_start_level(
    mut changes: MessageReader<regia_asset::SourceAssetChanged>,
    mut start: ResMut<StartLevel>,
) {
    for change in changes.read() {
        // A change in a level directory arrives as the entity file that changed.
        let level = containing_level_dir(&change.path).unwrap_or_else(|| change.path.clone());
        // Either spelling names the level (`town.level.ron` or `town.level.d`, one key), as for
        // the level-source reload that leaves the start level to this watcher.
        if change.kind == regia_asset::SourceKind::Level
            && (same_file(&level, &start.path)
                || crate::level_assets::level_key(&level) == crate::level_assets::level_key(&start.path))
        {
            start.dirty = true;
        }
    }
}

/// Parses the start level's file and opens it (`Replace`) when [`StartLevel::dirty`].
pub fn open_start_level(world: &mut World) {
    let Some(start) = world.get_resource::<StartLevel>().cloned() else {
        return;
    };
    if !start.dirty {
        return;
    }
    if let Some(mut res) = world.get_resource_mut::<StartLevel>() {
        res.dirty = false;
    }
    // The manifest's level yields to a level the game opened itself; once it is open, its own
    // live reloads go through.
    if start.if_no_level
        && start.opened.is_none()
        && world
            .get_resource::<LevelManager>()
            .is_some_and(|manager| manager.levels().next().is_some())
    {
        tracing::info!(target: "regia_framework", path = %start.path.display(), "the game opened its own level; startup_level not opened");
        return;
    }
    // A dev launch's level is named under `assets/` (ADR-8472): on a device it is in the APK, so
    // it is copied out of the VFS once and opened (and watched) from there. A mounted
    // package instead reads the start level and its dependencies from the same mount.
    let mut start = start;
    if !start.if_no_level
        && start.path.is_relative()
        && !start.path.exists()
        && let Some(host) = crate::dev_launch::materialize_level(world, &start.path)
    {
        start.path = host.clone();
        if let Some(mut res) = world.get_resource_mut::<StartLevel>() {
            res.path = host;
        }
    }
    let mounted = if start.if_no_level
        && !start.path.exists()
        && let Some(vfs) = world.get_resource::<regia_platform::Vfs>()
        && vfs.is_mounted(regia_platform::MountPoint::Assets)
        && let Some(rel) = below_assets(world, &start.path)
    {
        let (file, dir) = regia_scene::level_dir::level_paths(&start.path);
        if file.exists() || dir.exists() {
            None
        } else {
            match crate::level_assets::MountedLevel::new(vfs, rel) {
                Ok(level) => Some(level),
                Err(err) => {
                    tracing::error!(target: "regia_framework", path = %start.path.display(), "start level not opened: {err}");
                    return;
                }
            }
        }
    } else {
        None
    };
    let _span = tracing::info_span!("start_level_open").entered();
    let started = std::time::Instant::now();
    // A level cooked for streaming opens through the runtime, never as one whole file (spec 78 § 6.5).
    if let Some(opener) = world.get_resource::<StreamedLevelOpener>().copied() {
        let id = mounted
            .as_ref()
            .map_or_else(|| crate::level_assets::level_id_of(&start.path), |mount| mount.id);
        match (opener.0)(world, id, LoadMode::Replace) {
            StreamedOpen::NotCooked => {}
            opened @ (StreamedOpen::Opened | StreamedOpen::AlwaysLoaded) => {
                let always_only = matches!(opened, StreamedOpen::AlwaysLoaded);
                if let Some(mut res) = world.get_resource_mut::<StartLevel>() {
                    res.opened = Some(id);
                }
                tracing::info!(
                    target: "regia_framework",
                    path = %start.path.display(),
                    ms = started.elapsed().as_millis() as u64,
                    always_only,
                    "start level opened (streamed)"
                );
                return;
            }
            StreamedOpen::Failed(err) => {
                tracing::error!(target: "regia_framework", path = %start.path.display(), "start level not opened: {err}");
                return;
            }
        }
    }
    let loaded = crate::level_assets::load_start_source(world, &start.path, mounted.as_ref());
    let id: LevelId = match loaded {
        Ok(report) => report
            .level
            .unwrap_or_else(|| crate::level_assets::level_id_of(&start.path)),
        Err(err) => {
            tracing::error!(target: "regia_framework", path = %start.path.display(), "start level not opened: {err}");
            return;
        }
    };
    if let Err(err) = open_level(world, id, LoadMode::Replace) {
        tracing::error!(target: "regia_framework", path = %start.path.display(), "start level not opened: {err}");
        return;
    }
    if let Some(mut res) = world.get_resource_mut::<StartLevel>() {
        res.opened = Some(id);
    }
    tracing::info!(
        target: "regia_framework",
        path = %start.path.display(),
        ms = started.elapsed().as_millis() as u64,
        "start level opened"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_scene::ScenePlugin;
    use regia_scene::components::Name;

    const LEVEL_A: &str = r#"(
    format_version: 1,
    entities: [
        (
            guid: "8b6f2a11-0000-4000-8000-00000000000a",
            name: "from_a",
            components: {},
        ),
    ],
)"#;

    fn names(app: &mut App) -> Vec<String> {
        let mut q = app.world_mut().query::<&Name>();
        let mut out: Vec<String> = q.iter(app.world()).map(|n| n.as_str().to_string()).collect();
        out.sort();
        out
    }

    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("regia_start_level_{test}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    fn app_with(path: &Path) -> App {
        let mut app = App::new();
        app.add_plugins(ScenePlugin);
        add_start_level(&mut app, StartLevel::new(path));
        app
    }

    #[test]
    fn opens_the_start_level_after_startup_and_reopens_it_when_it_changes() {
        let dir = scratch("reopen");
        let path = dir.join("a.level.ron");
        std::fs::write(&path, LEVEL_A).expect("write");
        let mut app = app_with(&path);
        app.update();
        let first = app.world().resource::<StartLevel>().opened.expect("opened");
        assert_eq!(app.world().resource::<LevelManager>().current(), Some(first));
        assert_eq!(names(&mut app), vec!["from_a".to_string()]);
        let generation = app.world().resource::<LevelManager>().load_generation(first);

        std::fs::write(&path, LEVEL_A.replace("from_a", "edited")).expect("edit");
        app.world_mut()
            .write_message(regia_asset::SourceAssetChanged::new(path.clone()));
        app.update();
        let second = app.world().resource::<StartLevel>().opened.expect("reopened");
        // One id across reloads (ADR-1953), so a reopen counts as a load of the same level.
        assert_eq!(first, second);
        assert!(app.world().resource::<LevelManager>().load_generation(second) > generation);
        assert_eq!(
            names(&mut app),
            vec!["edited".to_string()],
            "the old level was replaced"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Spec 78 § 6.5: a level with a cooked world index opens through the runtime and the source
    /// file is not read; a level without one opens the ordinary way.
    #[test]
    fn a_level_cooked_for_streaming_opens_through_the_runtime() {
        use regia_scene::streaming::{StreamedLevelOpener, StreamedOpen};
        let dir = scratch("streamed");
        // No such file: an ordinary open would log an error and leave `opened` empty.
        let path = dir.join("cooked.level.ron");
        let mut app = app_with(&path);
        app.insert_resource(StreamedLevelOpener(|_, _, _| StreamedOpen::Opened));
        app.update();
        let expected = crate::level_assets::level_id_of(&path);
        assert_eq!(app.world().resource::<StartLevel>().opened, Some(expected));

        // The ordinary way when the runtime has no cooked index.
        let path = dir.join("a.level.ron");
        std::fs::write(&path, LEVEL_A).expect("write");
        let mut app = app_with(&path);
        app.insert_resource(StreamedLevelOpener(|_, _, _| StreamedOpen::NotCooked));
        app.update();
        assert!(app.world().resource::<StartLevel>().opened.is_some());
        assert_eq!(names(&mut app), vec!["from_a".to_string()]);

        // A refused index is an error, not a whole-file open.
        let mut app = app_with(&path);
        app.insert_resource(StreamedLevelOpener(|_, _, _| {
            StreamedOpen::Failed("corrupt".into())
        }));
        app.update();
        assert_eq!(app.world().resource::<StartLevel>().opened, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every file under `dir` (recursively) whose text contains `needle`.
    fn files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(at) = stack.pop() {
            for entry in std::fs::read_dir(&at).expect("read dir").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if std::fs::read_to_string(&path).is_ok_and(|t| t.contains(needle)) {
                    out.push(path);
                }
            }
        }
        out
    }

    /// `regia run --level town.level.ron` for a level stored as `town.level.d`: an edit of an
    /// entity file inside the directory re-opens the level (audit framework5 #9).
    #[test]
    fn an_edit_in_the_directory_form_reopens_a_start_level_named_by_its_file_form() {
        use regia_scene::format::SCENE_FORMAT_VERSION;
        let dir = regia_test_utils::unique_temp_dir("start_level_spelling");
        let file = dir.join("town.level.ron");
        let text = format!(
            r#"SceneFile(format_version: {SCENE_FORMAT_VERSION}, entities: [(guid: "8b6f2a11-0000-4000-8000-00000000000a", name: "from_a", components: {{}})], resources: {{}})"#
        );
        std::fs::write(&file, text).expect("write");
        let level_dir = dir.join("town.level.d");
        regia_scene::level_dir::split_level_file(&file, &level_dir).expect("split");
        std::fs::remove_file(&file).expect("only the directory form stays");
        let mut app = app_with(&file);
        app.update();
        let first = app.world().resource::<StartLevel>().opened.expect("opened");
        assert_eq!(names(&mut app), vec!["from_a".to_string()]);
        let generation = app.world().resource::<LevelManager>().load_generation(first);

        let edited = files_containing(&level_dir, "from_a");
        assert_eq!(edited.len(), 1, "one entity file names it: {edited:?}");
        let body = std::fs::read_to_string(&edited[0]).expect("read");
        std::fs::write(&edited[0], body.replace("from_a", "edited")).expect("edit");
        app.world_mut()
            .write_message(regia_asset::SourceAssetChanged::new(edited[0].clone()));
        app.update();
        assert!(
            app.world().resource::<LevelManager>().load_generation(first) > generation,
            "the start level was opened again"
        );
        assert_eq!(names(&mut app), vec!["edited".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Spec 14 § A4 (ADR-7203): without `regia run --level`, the runtime opens the project's
    /// `[project] startup_level`; a game that already opened its own level keeps it.
    #[test]
    fn a_start_without_level_opens_the_manifest_startup_level() {
        let root = regia_test_utils::unique_temp_dir("start_level_manifest");
        std::fs::create_dir_all(root.join("assets/levels")).expect("dir");
        std::fs::write(
            root.join("Regia.toml"),
            "[project]\nname = \"g\"\nstartup_level = \"levels/a.level.ron\"\n",
        )
        .expect("manifest");
        std::fs::write(root.join("assets/levels/a.level.ron"), LEVEL_A).expect("level");

        let mut app = App::new();
        app.add_plugins(ScenePlugin);
        install_start_level(&mut app, None, &root);
        app.update();
        assert_eq!(names(&mut app), vec!["from_a".to_string()]);
        assert!(app.world().resource::<StartLevel>().opened.is_some());

        // `--level` wins over the manifest.
        let other = root.join("other.level.ron");
        std::fs::write(&other, LEVEL_A.replace("from_a", "from_flag")).expect("other");
        let mut app = App::new();
        app.add_plugins(ScenePlugin);
        install_start_level(&mut app, Some(other.into_os_string()), &root);
        app.update();
        assert_eq!(names(&mut app), vec!["from_flag".to_string()]);

        // A game whose own Startup opened a level keeps it.
        let mut app = App::new();
        app.add_plugins(ScenePlugin);
        app.add_systems(Startup, |world: &mut World| {
            let id = regia_scene::level::LevelId(regia_core::id::Guid::from_u128(0x6a3e));
            let mut level = regia_scene::level::Level::from_scene_file(id, Default::default());
            level.scene =
                regia_scene::format::SceneFile::from_ron_str(&LEVEL_A.replace("from_a", "game_own"))
                    .expect("scene");
            world
                .resource_mut::<regia_scene::level::LevelLibrary>()
                .insert(level);
            open_level(world, id, LoadMode::Replace).expect("open");
        });
        install_start_level(&mut app, None, &root);
        app.update();
        assert_eq!(names(&mut app), vec!["game_own".to_string()]);

        // No manifest level, no start level.
        let bare = regia_test_utils::unique_temp_dir("start_level_bare");
        std::fs::write(bare.join("Regia.toml"), "[project]\nname = \"g\"\n").expect("manifest");
        let mut app = App::new();
        app.add_plugins(ScenePlugin);
        install_start_level(&mut app, None, &bare);
        assert!(app.world().get_resource::<StartLevel>().is_none());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// ADR-8472: a dev launch on a device names its start level under `assets/`; the level comes
    /// out of the VFS (the APK's assets there) and opens, and the launch's options stay readable.
    #[test]
    fn a_dev_launch_start_level_opens_from_the_vfs_assets() {
        use regia_platform::{DirMount, MountPoint, Vfs};
        let root = regia_test_utils::unique_temp_dir("start_level_dev_launch");
        let assets = root.join("apk_assets");
        std::fs::create_dir_all(assets.join("levels")).expect("dir");
        std::fs::write(
            assets.join("levels/b.level.ron"),
            LEVEL_A.replace("from_a", "from_extra"),
        )
        .expect("level");
        std::fs::create_dir_all(root.join("cache")).expect("cache");
        let mut vfs = Vfs::new();
        vfs.mount(MountPoint::Assets, DirMount::read_only(assets));
        vfs.mount(MountPoint::Cache, DirMount::writable(root.join("cache")));
        let text = "v1.l6c6576656c732f622e6c6576656c2e726f6e.a2d2d73656564.a37";
        let dev = crate::dev_launch::decode_logged(text).expect("decodes");
        assert_eq!(dev.start_level.as_deref(), Some("levels/b.level.ron"));

        let mut app = App::new();
        app.add_plugins(ScenePlugin);
        app.insert_resource(vfs);
        // No project manifest here: without the extra nothing would open.
        install_dev_launch(&mut app, Some(dev), None, &root.join("no_project"));
        app.update();
        assert_eq!(names(&mut app), vec!["from_extra".to_string()]);
        let start = app.world().resource::<StartLevel>();
        assert!(start.opened.is_some());
        assert_eq!(start.path, root.join("cache/dev_launch/levels/b.level.ron"));
        assert_eq!(
            crate::dev_launch::launch_arguments(app.world()),
            vec!["--seed".to_string(), "7".to_string()]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A staged package without a `Regia.toml`: `build_info.json` holding `info` beside `assets/`.
    #[cfg(any(feature = "client", feature = "media"))]
    fn staged(tag: &str, info: &str) -> PathBuf {
        let root = regia_test_utils::unique_temp_dir(tag);
        std::fs::create_dir_all(root.join("assets/levels")).expect("dir");
        std::fs::write(root.join("build_info.json"), info).expect("build info");
        std::fs::write(root.join("assets/levels/a.level.ron"), LEVEL_A).expect("level");
        root
    }

    /// An app whose package metadata is the staged package at `root`.
    #[cfg(any(feature = "client", feature = "media"))]
    fn packaged_app(root: &Path) -> App {
        let mut app = App::new();
        app.add_plugins(ScenePlugin);
        app.insert_resource(crate::packaged_config::PackagedConfig::read_directory(root));
        app
    }

    /// A packaged game has no `Regia.toml`: the start level comes from `build_info.json`, under
    /// the manifest's rules.
    #[test]
    #[cfg(any(feature = "client", feature = "media"))]
    fn a_packaged_game_opens_the_startup_level_of_its_build_info() {
        let root = staged(
            "start_level_packaged",
            r#"{"startup_level":"levels/a.level.ron"}"#,
        );
        let mut app = packaged_app(&root);
        install_start_level(&mut app, None, &root);
        app.update();
        assert_eq!(names(&mut app), vec!["from_a".to_string()]);
        let opened = app.world().resource::<StartLevel>().opened;
        assert!(opened.is_some());
        assert_eq!(app.world().resource::<LevelManager>().current(), opened);

        // A level the game's own Startup opened wins.
        let mut app = packaged_app(&root);
        app.add_systems(Startup, |world: &mut World| {
            let id = regia_scene::level::LevelId(regia_core::id::Guid::from_u128(0x6a3f));
            let mut level = regia_scene::level::Level::from_scene_file(id, Default::default());
            level.scene =
                regia_scene::format::SceneFile::from_ron_str(&LEVEL_A.replace("from_a", "game_own"))
                    .expect("scene");
            world
                .resource_mut::<regia_scene::level::LevelLibrary>()
                .insert(level);
            open_level(world, id, LoadMode::Replace).expect("open");
        });
        install_start_level(&mut app, None, &root);
        app.update();
        assert_eq!(names(&mut app), vec!["game_own".to_string()]);
        let _ = std::fs::remove_dir_all(&root);

        // A package without the key, an empty value, a path that leaves assets/ and a value that
        // is no text name no start level.
        for info in [
            "{}",
            r#"{"startup_level":""}"#,
            r#"{"startup_level":"  "}"#,
            r#"{"startup_level":"../a.level.ron"}"#,
            r#"{"startup_level":"/levels/a.level.ron"}"#,
            r#"{"startup_level":3}"#,
        ] {
            let root = staged("start_level_packaged_none", info);
            let mut app = packaged_app(&root);
            install_start_level(&mut app, None, &root);
            assert!(app.world().get_resource::<StartLevel>().is_none(), "{info}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The plugin gives a game that adds no scene plugin of its own (the blank template) the level
    /// manager its start level needs, and leaves an app without a start level alone.
    #[test]
    #[cfg(any(feature = "client", feature = "media"))]
    fn a_game_without_a_scene_plugin_still_opens_its_start_level() {
        let root = staged(
            "start_level_no_scene_plugin",
            r#"{"startup_level":"levels/a.level.ron"}"#,
        );
        let mut app = App::new();
        app.insert_resource(crate::packaged_config::PackagedConfig::read_directory(&root));
        app.add_plugins(StartLevelPlugin);
        app.finish_plugins();
        app.update();
        assert_eq!(names(&mut app), vec!["from_a".to_string()]);
        let _ = std::fs::remove_dir_all(&root);

        let mut app = App::new();
        app.insert_resource(crate::packaged_config::PackagedConfig::default());
        app.add_plugins(StartLevelPlugin);
        app.finish_plugins();
        assert!(app.world().get_resource::<LevelManager>().is_none());
    }

    #[test]
    #[cfg(any(feature = "client", feature = "media"))]
    fn mounted_start_and_screen_keep_nested_assets_directories() {
        use crate::packaged_config::PackagedConfig;
        use regia_platform::{DirMount, MountPoint, Vfs};
        use regia_scene::prefab::PrefabLibrary;

        let root = regia_test_utils::unique_temp_dir("nested_assets");
        let package = root.join("assets/package");
        let mount = root.join("mounted");
        std::fs::create_dir_all(&package).expect("package");
        std::fs::create_dir_all(mount.join("maps/assets")).expect("maps");
        std::fs::create_dir_all(root.join("cache")).expect("cache");
        std::fs::write(
            package.join("build_info.json"),
            r#"{"startup_level":"maps/assets/hub.level.ron","loading_screen":"maps/assets/wait.prefab.ron"}"#,
        )
        .expect("settings");
        for (file, name) in [("hub.level.ron", "hub"), ("wait.prefab.ron", "wait")] {
            std::fs::write(mount.join(file), LEVEL_A).expect("root namesake");
            std::fs::write(
                mount.join("maps/assets").join(file),
                LEVEL_A.replace("from_a", name),
            )
            .expect("nested asset");
        }
        for config in [
            PackagedConfig::read_mount(&DirMount::read_only(&package)),
            PackagedConfig::read_directory(&package),
        ] {
            let mut vfs = Vfs::new();
            vfs.mount(MountPoint::Assets, DirMount::read_only(&mount));
            vfs.mount(MountPoint::Cache, DirMount::writable(root.join("cache")));
            let mut app = App::new();
            app.add_plugins(ScenePlugin)
                .insert_resource(config)
                .insert_resource(vfs);
            crate::loading_screen::install_loading_screen(&mut app, &package);
            install_start_level(&mut app, None, &package);
            app.update();
            assert_eq!(names(&mut app), ["hub"]);
            let id = app
                .world()
                .resource::<LevelManager>()
                .loading_screen
                .expect("screen");
            let screen = app.world().resource::<PrefabLibrary>().get(id).expect("template");
            assert_eq!(screen.entities[0].name.as_deref(), Some("wait"));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A project below a folder named `assets`, its files only in the mount: the last `assets`
    /// counts. A path that ends there names no asset.
    #[test]
    fn a_project_below_an_assets_folder_opens_its_start_level_and_screen_from_the_mount() {
        use regia_platform::{DirMount, MountPoint, Vfs};
        use regia_scene::prefab::PrefabLibrary;

        let root = regia_test_utils::unique_temp_dir("project_below_assets");
        let project = root.join("assets/game");
        let mount = root.join("mounted");
        for dir in [&project, &mount.join("maps"), &mount.join("ui")] {
            std::fs::create_dir_all(dir).expect("folder");
        }
        std::fs::write(
            project.join("Regia.toml"),
            "[project]\nstartup_level = \"maps/hub.level.ron\"\nloading_screen = \"ui/wait.prefab.ron\"\n",
        )
        .expect("manifest");
        std::fs::write(mount.join("maps/hub.level.ron"), LEVEL_A).expect("level");
        std::fs::write(
            mount.join("ui/wait.prefab.ron"),
            LEVEL_A.replace("from_a", "wait"),
        )
        .expect("screen");
        let mut vfs = Vfs::new();
        vfs.mount(MountPoint::Assets, DirMount::read_only(&mount));
        let mut app = App::new();
        app.add_plugins(ScenePlugin).insert_resource(vfs);
        crate::loading_screen::install_loading_screen(&mut app, &project);
        install_start_level(&mut app, None, &project);
        app.update();
        assert_eq!(names(&mut app), ["from_a"]);
        let screen = app.world().resource::<LevelManager>().loading_screen;
        let library = app.world().resource::<PrefabLibrary>();
        assert!(library.get(screen.expect("screen")).is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_path_that_ends_at_assets_names_nothing_in_the_mount() {
        let world = World::new();
        for path in ["assets", "/pkg/assets", "/assets/pkg/assets"] {
            assert_eq!(below_assets(&world, Path::new(path)), None, "{path}");
        }
        let key = below_assets(&world, Path::new("/assets/pkg/assets/a.level.ron"));
        assert_eq!(key, Some(Path::new("a.level.ron")));
        #[cfg(any(feature = "client", feature = "media"))]
        {
            let mut world = World::new();
            world.insert_resource(crate::packaged_config::PackagedConfig::default());
            assert_eq!(below_assets(&world, Path::new("assets")), None);
        }
    }

    /// Android (a package with no host directory) and a pak mounted at `assets://`: the level and
    /// its sidecar come out of the VFS, and the level keeps the id it has on the desktop.
    #[test]
    #[cfg(any(feature = "client", feature = "media"))]
    fn a_packaged_start_level_opens_from_the_assets_mount() {
        use regia_platform::{DirMount, MountPoint, Vfs};
        let root = staged(
            "start_level_packaged_mount",
            r#"{"startup_level":"levels/a.level.ron"}"#,
        );
        let id = regia_core::id::Guid::from_u128(0x8b6f_2a11_0000_4000_8000_0000_0000_5a5a);
        for sidecar in [false, true] {
            let level = root.join("assets/levels/a.level.ron");
            if sidecar {
                let meta = regia_asset::MetaSidecar::new("level_ron", regia_asset::AssetId(id));
                std::fs::write(
                    regia_asset::meta_path_for(&level),
                    meta.to_ron_string().expect("meta"),
                )
                .expect("sidecar");
            }
            let expected = crate::level_assets::level_id_of(&level);
            assert_eq!(expected.0 == id, sidecar);
            let cache = root.join(format!("cache_{sidecar}"));
            std::fs::create_dir_all(&cache).expect("cache");
            let mut vfs = Vfs::new();
            vfs.mount(MountPoint::Assets, DirMount::read_only(root.join("assets")));
            vfs.mount(MountPoint::Cache, DirMount::writable(cache));
            let mut app = App::new();
            app.add_plugins(ScenePlugin);
            app.insert_resource(vfs);
            app.insert_resource(crate::packaged_config::PackagedConfig::read_mount(
                &DirMount::read_only(&root),
            ));
            install_start_level(&mut app, None, &root);
            app.update();
            assert_eq!(names(&mut app), vec!["from_a".to_string()]);
            assert_eq!(
                app.world().resource::<LevelManager>().current(),
                Some(expected),
                "sidecar: {sidecar}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An uncompressed pak at `path` holding `bytes` under the manifest path `rel`.
    #[cfg(any(feature = "client", feature = "media"))]
    fn write_raw_pak(path: &Path, rel: &str, bytes: &[u8]) {
        use regia_asset::{AssetId, FPAK_BLOB_ALIGNMENT, FPAK_VERSION, ManifestEntry, PakEntry, PakToc};
        let id = AssetId(regia_core::id::Guid::from_u128(1));
        let mut data = vec![0u8; FPAK_BLOB_ALIGNMENT as usize];
        let offset = data.len() as u64;
        data.extend_from_slice(bytes);
        let toc = PakToc {
            entries: vec![PakEntry {
                id,
                type_tag: regia_core::id::TypePathHash::of("regia_asset::Blob"),
                offset,
                size: bytes.len() as u64,
                compressed_size: bytes.len() as u64,
                block_table_offset: 0,
                hash: 0,
            }],
            manifest: vec![ManifestEntry {
                path: rel.to_owned(),
                id,
                type_path: "regia_asset::Blob".into(),
            }],
            dependencies: Vec::new(),
        };
        let toc_offset = data.len() as u64;
        let toc_bytes = postcard::to_allocvec(&toc).expect("toc");
        data.extend_from_slice(&toc_bytes);
        let hash = *blake3::hash(&data[..toc_offset as usize]).as_bytes();
        let header =
            regia_asset::encode_pak_header(FPAK_VERSION, 0, toc_offset, toc_bytes.len() as u64, &hash);
        data[..header.len()].copy_from_slice(&header);
        std::fs::write(path, data).expect("pak");
    }

    /// A desktop package whose level is only in a pak mounted at `assets://`.
    #[test]
    #[cfg(any(feature = "client", feature = "media"))]
    fn a_packaged_start_level_opens_from_a_pak() {
        use regia_platform::{DirMount, MountPoint, Vfs};
        let root = staged(
            "start_level_packaged_pak",
            r#"{"startup_level":"levels/a.level.ron"}"#,
        );
        std::fs::remove_dir_all(root.join("assets")).expect("nothing loose");
        let pak = root.join("raw.fpak");
        write_raw_pak(&pak, "levels/a.level.ron", LEVEL_A.as_bytes());
        regia_asset::install_vfs_pak_mounts();
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).expect("cache");
        let mut vfs = Vfs::new();
        vfs.mount_pak(MountPoint::Assets, &pak).expect("pak");
        vfs.mount(MountPoint::Cache, DirMount::writable(cache));
        let mut app = packaged_app(&root);
        app.insert_resource(vfs);
        install_start_level(&mut app, None, &root);
        app.update();
        assert_eq!(names(&mut app), vec!["from_a".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_bad_file_keeps_the_current_level() {
        let dir = scratch("bad");
        let path = dir.join("a.level.ron");
        std::fs::write(&path, LEVEL_A).expect("write");
        let mut app = app_with(&path);
        app.update();
        let first = app.world().resource::<StartLevel>().opened;
        std::fs::write(&path, "(not a level").expect("break");
        app.world_mut()
            .write_message(regia_asset::SourceAssetChanged::new(path.clone()));
        app.update();
        assert_eq!(app.world().resource::<StartLevel>().opened, first);
        assert_eq!(names(&mut app), vec!["from_a".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
