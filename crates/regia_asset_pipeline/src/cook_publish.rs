// SPDX-License-Identifier: MPL-2.0
//! Publishing the files of one cook as a set (ADR-16777).
//!
//! [`CookSet`] stages everything a cook changes in the cooked cache and publishes it with one directory
//! rename. The layout and what readers do with it are in [`regia_asset::cook_set`].
//!
//! A cook stopped before the rename leaves the previous set and a staging directory the next cook
//! deletes. One stopped after it leaves the new set, which readers find in the publish directory until
//! the next cook (or [`settle_cooked_cache`]) moves it into place. The files are not flushed to
//! storage: the guarantee is about processes that stop, not about power loss.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use regia_asset::cook_set::{self, PUBLISH_DIR, REMOVED_DIR, SET_DIR, STAGING_PREFIX};
use regia_core::atomic_file::{
    HostFileOps, RENAME_ATTEMPTS, ReadOnlyTarget, is_sharing_violation, rename_replace,
};

use crate::db::CookLock;

/// The changes of one cook to one cache directory. Dropped without [`CookSet::publish`], they are
/// discarded and the previous set stays.
#[derive(Debug)]
pub(crate) struct CookSet {
    cache_dir: PathBuf,
    /// `None` inside another cook of the same directory: its set takes the changes and publishes them.
    staging: Option<(PathBuf, cook_set::StagingGuard)>,
}

impl CookSet {
    /// Starts staging the changes of this thread to `cache_dir`, after finishing what a stopped cook
    /// left there.
    ///
    /// # Errors
    ///
    /// A set published by a stopped cook cannot be moved into place.
    pub(crate) fn begin(cache_dir: &Path, lock: &CookLock) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let cache_dir = cache_dir.to_path_buf();
        if cook_set::is_staging(&cache_dir) {
            return Ok(Self {
                cache_dir,
                staging: None,
            });
        }
        finish(&cache_dir)?;
        // Without the lock another cook may be running, and its staging looks the same.
        if lock.is_exclusive() {
            remove_stale_staging(&cache_dir);
        }
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let staging = cache_dir.join(format!("{STAGING_PREFIX}{}-{n}", std::process::id()));
        let guard = cook_set::enter(&cache_dir, &staging);
        Ok(Self {
            cache_dir,
            staging: Some((staging, guard)),
        })
    }

    /// Switches readers to the staged files and moves these into place. A cook that changed nothing
    /// touches nothing.
    ///
    /// # Errors
    ///
    /// The switch itself failed: the previous set stays. A file that cannot be moved into place
    /// afterwards is a warning, because readers already see the new set.
    pub(crate) fn publish(mut self) -> io::Result<()> {
        let Some((staging, guard)) = self.staging.take() else {
            return Ok(());
        };
        drop(guard);
        if !staging.is_dir() {
            return Ok(());
        }
        let _span = tracing::info_span!(target: "regia_asset_pipeline", "cook_publish").entered();
        kill_point();
        let switched = rename_replace(
            &HostFileOps,
            &staging,
            &self.cache_dir.join(PUBLISH_DIR),
            ReadOnlyTarget::Refuse,
        );
        if let Err(error) = switched {
            discard(&staging);
            return Err(error);
        }
        kill_point();
        if let Err(error) = finish(&self.cache_dir) {
            tracing::warn!(
                target: "regia_asset_pipeline",
                cache = %self.cache_dir.display(),
                %error,
                "a cooked file is in use; readers use the published copy until the next cook moves it"
            );
        }
        Ok(())
    }
}

impl Drop for CookSet {
    fn drop(&mut self) {
        if let Some((staging, guard)) = self.staging.take() {
            drop(guard);
            discard(&staging);
        }
    }
}

/// Moves a set that a stopped cook published into place, so the cooked files of `cache_dir` are where
/// their names say. Tools that open cooked files by path (packaging, reports) call it first. Waits for
/// a running cook of the project. Returns whether there was one to move.
///
/// # Errors
///
/// A file cannot be moved. Everything that reads through [`regia_asset::cook_set`] still works.
pub fn settle_cooked_cache(cache_dir: &Path) -> io::Result<bool> {
    if !cache_dir.join(PUBLISH_DIR).is_dir() {
        return Ok(false);
    }
    let _lock = crate::registry_build::project_root_of_cache(cache_dir).map(CookLock::acquire);
    finish(cache_dir)
}

/// Moves the published set of `cache_dir` into place and removes its directory. Every step leaves the
/// set readers see unchanged and can be repeated, so a stopped or failed run is simply run again.
///
/// Cooks that could not take the cook lock may run here at once. Threads of one process take turns.
/// Another process may publish its set at any step, so only empty directories are removed: files that
/// arrived meanwhile stay published until the next run.
fn finish(cache_dir: &Path) -> io::Result<bool> {
    static TURN: Mutex<()> = Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let publish = cache_dir.join(PUBLISH_DIR);
    if !publish.is_dir() {
        return Ok(false);
    }
    let set = publish.join(SET_DIR);
    let mut names = names_in(&set)?;
    // The manifest last, for a reader that opens the cache by path: what it names is there first.
    names.sort_by_key(|name| name == "asset_manifest.bin");
    for name in names {
        kill_point();
        let moved = rename_replace(
            &HostFileOps,
            &set.join(&name),
            &cache_dir.join(&name),
            ReadOnlyTarget::Replace,
        );
        absent_is_done(moved)?;
    }
    let removed = publish.join(REMOVED_DIR);
    for name in names_in(&removed)? {
        kill_point();
        absent_is_done(when_free(|| std::fs::remove_file(cache_dir.join(&name))))?;
        // The marker after the file, so the file never comes back.
        absent_is_done(when_free(|| std::fs::remove_file(removed.join(&name))))?;
    }
    kill_point();
    if remove_empty_dir(&set)? && remove_empty_dir(&removed)? {
        // What a file manager left there would block the next publish.
        for name in names_in(&publish)? {
            if name != SET_DIR && name != REMOVED_DIR {
                absent_is_done(when_free(|| std::fs::remove_file(publish.join(&name))))?;
            }
        }
        kill_point();
        remove_empty_dir(&publish)?;
    }
    Ok(true)
}

/// Removes `dir` when nothing is in it. Returns whether it is gone.
fn remove_empty_dir(dir: &Path) -> io::Result<bool> {
    match absent_is_done(when_free(|| std::fs::remove_dir(dir))) {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// The names in `dir`, none when it is not there.
fn names_in(dir: &Path) -> io::Result<Vec<OsString>> {
    match when_free(|| std::fs::read_dir(dir)) {
        Ok(entries) => entries.map(|entry| Ok(entry?.file_name())).collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Runs `step`, trying again while another program holds its file or directory, as [`rename_replace`]
/// does. Windows answers so while a scanner reads an entry or another cook renames its set over the
/// directory being removed.
fn when_free<T>(step: impl Fn() -> io::Result<T>) -> io::Result<T> {
    let mut attempt = 1;
    loop {
        match step() {
            Err(error) if attempt < RENAME_ATTEMPTS && is_sharing_violation(&error) => {
                std::thread::sleep(Duration::from_millis(5 << attempt));
                attempt += 1;
            }
            other => return other,
        }
    }
}

fn absent_is_done(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Deletes the staging directories of stopped cooks. The caller holds the cook lock.
fn remove_stale_staging(cache_dir: &Path) {
    for entry in std::fs::read_dir(cache_dir).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(STAGING_PREFIX) {
            discard(&entry.path());
        }
    }
}

/// Deletes a staging directory. One that stays is only disk space: the next cook tries again.
fn discard(staging: &Path) {
    if let Err(error) = absent_is_done(std::fs::remove_dir_all(staging)) {
        tracing::debug!(target: "regia_asset_pipeline", dir = %staging.display(), %error, "staging directory not removed");
    }
}

/// Ends the process at the point the environment names, so a test can see what a killed cook leaves.
/// Points are counted from 1 in the order the process reaches them.
#[cfg(test)]
pub(crate) fn kill_point() {
    static REACHED: AtomicU64 = AtomicU64::new(0);
    let Some(at) = std::env::var(KILL_AT).ok().and_then(|v| v.parse::<u64>().ok()) else {
        return;
    };
    if REACHED.fetch_add(1, Ordering::Relaxed) + 1 == at {
        std::process::exit(KILLED);
    }
}

#[cfg(not(test))]
pub(crate) fn kill_point() {}

#[cfg(test)]
const KILL_AT: &str = "REGIA_COOK_TEST_KILL_AT";
#[cfg(test)]
const KILLED: i32 = 86;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cook::{CookOptions, cook_project};
    use std::collections::BTreeMap;

    const PROJECT: &str = "REGIA_COOK_TEST_PROJECT";
    const CACHE: &str = ".regia/cooked/linux";

    type Set = BTreeMap<String, Vec<u8>>;

    /// The cooked set as a reader that opens the cache now sees it.
    fn view(project: &Path) -> Set {
        let cache = project.join(CACHE);
        cook_set::names(&cache)
            .expect("cache dir")
            .into_iter()
            .map(|name| {
                let bytes = cook_set::read(&cache.join(&name)).expect("cache file");
                (name.to_string_lossy().into_owned(), bytes)
            })
            .collect()
    }

    /// The manifest and the files it names: what a game loads. Reports and tables carry timings.
    fn assets_of(set: &Set) -> Set {
        set.iter()
            .filter(|(name, _)| name.ends_with(".fckd") || *name == "asset_manifest.bin")
            .map(|(name, bytes)| (name.clone(), bytes.clone()))
            .collect()
    }

    fn copy_tree(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).expect("dir");
        for entry in std::fs::read_dir(from).expect("read dir").flatten() {
            let target = to.join(entry.file_name());
            if entry.path().is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).expect("copy");
            }
        }
    }

    fn png(path: &Path, value: u8) {
        image::RgbaImage::from_pixel(8, 8, image::Rgba([value, 40, 90, 255]))
            .save(path)
            .expect("png");
    }

    fn cook(project: &Path) {
        let report = cook_project(CookOptions {
            project_root: project.to_path_buf(),
            platform: "linux".to_string(),
            incremental: true,
        })
        .expect("cook");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }

    /// Cooks `project` in a child process killed at point `at`; whether it got that far.
    fn cook_killed_at(project: &Path, at: u64) -> bool {
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "cook_publish::tests::a_cook_in_a_child_process",
                "--ignored",
            ])
            .env(PROJECT, project)
            .env(KILL_AT, at.to_string())
            .output()
            .expect("child");
        match output.status.code() {
            Some(KILLED) => true,
            Some(0) => false,
            other => panic!("child: {other:?}\n{}", String::from_utf8_lossy(&output.stdout)),
        }
    }

    #[test]
    #[ignore = "the child half of a_cook_killed_at_any_point_leaves_a_complete_set"]
    fn a_cook_in_a_child_process() {
        if let Some(project) = std::env::var_os(PROJECT) {
            cook(&PathBuf::from(project));
        }
    }

    /// A project cooked once, then two sources edited and one deleted, with the old set and the set
    /// the next cook makes.
    fn edited_project(dir: &Path) -> (PathBuf, Set, Set) {
        let project = dir.join("project");
        let ui = project.join("assets/ui");
        std::fs::create_dir_all(&ui).expect("assets");
        for (name, value) in [("a.png", 10), ("b.png", 20), ("c.png", 30)] {
            png(&ui.join(name), value);
        }
        cook(&project);
        let old = view(&project);
        png(&ui.join("a.png"), 110);
        png(&ui.join("b.png"), 120);
        std::fs::remove_file(ui.join("c.png")).expect("delete");
        let finished = dir.join("finished");
        copy_tree(&project, &finished);
        cook(&finished);
        let new = assets_of(&view(&finished));
        assert_ne!(assets_of(&old), new, "the edits change the set");
        (project, old, new)
    }

    /// Two cooks without the lock finish and publish in one directory: every file of every set ends in
    /// the cache or stays published, and nothing is lost with the directory.
    #[test]
    fn cooks_that_finish_at_once_lose_no_file() {
        const ROUNDS: usize = 200;
        let cache = regia_test_utils::unique_temp_dir("cook-publish-race");
        let publish_one = |worker: usize, round: usize| {
            let staging = cache.join(format!("{STAGING_PREFIX}race-{worker}-{round}"));
            std::fs::create_dir_all(staging.join(SET_DIR)).expect("staging");
            let file = staging.join(SET_DIR).join(format!("{worker}-{round}.fckd"));
            std::fs::write(file, [worker as u8]).expect("file");
            // The other worker's set may be in the way: move it on, as the next cook does.
            while std::fs::rename(&staging, cache.join(PUBLISH_DIR)).is_err() {
                finish(&cache).expect("finish");
            }
            finish(&cache).expect("finish");
        };
        std::thread::scope(|scope| {
            for worker in 0..2 {
                let publish_one = &publish_one;
                scope.spawn(move || (0..ROUNDS).for_each(|round| publish_one(worker, round)));
            }
        });
        finish(&cache).expect("finish");
        for worker in 0..2 {
            for round in 0..ROUNDS {
                let name = format!("{worker}-{round}.fckd");
                assert!(cache.join(&name).is_file(), "{name}");
            }
        }
        assert!(!cache.join(PUBLISH_DIR).exists());
    }

    /// A file another process put into the published set while its directory is being removed stays.
    #[test]
    fn a_directory_that_got_a_file_is_not_removed() {
        let dir = regia_test_utils::unique_temp_dir("cook-publish-late-file");
        std::fs::write(dir.join("late.fckd"), b"late").expect("file");
        assert!(!remove_empty_dir(&dir).expect("kept"));
        assert!(dir.join("late.fckd").is_file());
        std::fs::remove_file(dir.join("late.fckd")).expect("remove");
        assert!(remove_empty_dir(&dir).expect("removed"));
        assert!(remove_empty_dir(&dir).expect("absent"));
    }

    #[test]
    fn a_cook_killed_at_any_point_leaves_a_complete_set() {
        let dir = regia_test_utils::unique_temp_dir("cook-publish-kill");
        let (project, old, new) = edited_project(&dir);
        let (mut kept, mut switched) = (0, 0);
        for at in 1.. {
            let run = dir.join(format!("run-{at}"));
            copy_tree(&project, &run);
            let killed = cook_killed_at(&run, at);
            let seen = view(&run);
            if assets_of(&seen) == new {
                switched += 1;
            } else {
                assert!(
                    seen == old,
                    "killed at point {at}: neither the old set nor the new one"
                );
                kept += 1;
            }
            cook(&run);
            assert!(
                assets_of(&view(&run)) == new && !run.join(CACHE).join(PUBLISH_DIR).exists(),
                "the cook after the kill at point {at} does not finish the set"
            );
            let _ = std::fs::remove_dir_all(&run);
            if !killed {
                break;
            }
        }
        assert!(kept > 1 && switched > 0, "kept {kept}, switched {switched}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const MODE: &str = "REGIA_COOK_TEST_MODE";
    const LAYER: &str = "assets/maps/ground.terrain.layers.ron";
    const TILE: &str = "assets/maps/tiles/t.json";

    fn options(project: &Path) -> CookOptions {
        CookOptions {
            project_root: project.to_path_buf(),
            platform: "linux".to_string(),
            incremental: true,
        }
    }

    /// One cook of `project` by the way in that `mode` names.
    fn cook_by(mode: &str, project: &Path) {
        match mode {
            "project" => cook(project),
            "live" => {
                let targets = ["assets/ui/a.png", LAYER].map(|rel| project.join(rel));
                let cooked =
                    crate::live::cook_sources(&options(project), &targets.into()).expect("live cook");
                assert!(cooked.iter().all(|c| c.error.is_none()), "{cooked:?}");
            }
            "extension" => {
                let report = crate::extension_cook::cook_extension_content(
                    &crate::extension_cook::ExtensionCookOptions {
                        project_root: project.to_path_buf(),
                        platform: "linux".into(),
                        incremental: true,
                        roots: vec![crate::extension_cook::ExtensionRoot {
                            id: "kit".into(),
                            root: project.join("kit"),
                        }],
                        record: None,
                    },
                )
                .expect("extension cook");
                assert!(report.errors.is_empty(), "{:?}", report.errors);
            }
            "shared" => {
                use crate::cook_cache::{SharedCacheChoice, SharedCacheConfig, SharedCacheMode};
                let mut config = SharedCacheConfig::new(share_of(project), SharedCacheMode::ReadWrite);
                config.engine_build_id = Some("kill-test".into());
                let report = crate::cook::cook_project_with_shared_cache(
                    options(project),
                    &SharedCacheChoice::Use(config),
                )
                .expect("shared cook");
                assert!(report.errors.is_empty(), "{:?}", report.errors);
            }
            other => panic!("no such mode: {other}"),
        }
    }

    fn share_of(project: &Path) -> PathBuf {
        project.with_file_name("share")
    }

    #[test]
    #[ignore = "the child half of the killed_and_reverted tests"]
    fn a_cook_by_mode_in_a_child_process() {
        if let (Some(project), Ok(mode)) = (std::env::var_os(PROJECT), std::env::var(MODE)) {
            cook_by(&mode, &PathBuf::from(project));
        }
    }

    /// Whether the cook by `mode` in a child process was killed at point `at`.
    fn killed_by_mode(mode: &str, project: &Path, at: u64) -> bool {
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "cook_publish::tests::a_cook_by_mode_in_a_child_process",
                "--ignored",
            ])
            .env(PROJECT, project)
            .env(MODE, mode)
            .env(KILL_AT, at.to_string())
            .output()
            .expect("child");
        match output.status.code() {
            Some(KILLED) => true,
            Some(0) => false,
            other => panic!("child: {other:?}\n{}", String::from_utf8_lossy(&output.stdout)),
        }
    }

    /// The edited sources of the test project: an image, a terrain heightfield tile and an extension
    /// image. Every version has its own fixed old modification time, so a revert restores the stamp
    /// the previous cook saw.
    fn write_version(project: &Path, edited: bool) {
        let shade = if edited { 110 } else { 10 };
        let paths = ["assets/ui/a.png", "kit/a.png", TILE].map(|rel| project.join(rel));
        png(&paths[0], shade);
        png(&paths[1], shade + 1);
        let counts: Vec<u16> = (0..81u16).map(|i| 1000 + i * u16::from(shade)).collect();
        let tile = serde_json::json!({
            "schema": 2,
            "grid": {"cols": 9, "rows": 9, "cell_m": 1.0, "sample0_x_m": 0.0, "sample0_z_m": 0.0},
            "units": {"kind": "counts", "meters_per_count": 0.03125, "zero_counts": 1000},
            "counts": counts,
        });
        std::fs::write(&paths[2], tile.to_string()).expect("tile");
        let age = if edited { 1800 } else { 3600 };
        let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 - age);
        for path in paths {
            std::fs::File::options()
                .write(true)
                .open(path)
                .and_then(|file| file.set_modified(then))
                .expect("mtime");
        }
    }

    fn versioned_project(dir: &Path) -> PathBuf {
        let project = dir.join("project");
        for sub in ["assets/ui", "assets/maps/tiles", "kit", "src"] {
            std::fs::create_dir_all(project.join(sub)).expect("dir");
        }
        std::fs::create_dir_all(dir.join("share")).expect("share");
        std::fs::write(
            project.join(LAYER),
            include_str!("../../regia_terrain/tests/fixtures/ground.terrain.layers.ron"),
        )
        .expect("layers");
        let descriptor = serde_json::json!({
            "terrain_source_tiles": 1,
            "grid": {"cols": 9, "rows": 9, "cell_m": 1.0, "sample0_m": [0.0, 0.0]},
            "units": {"meters_per_count": 0.03125, "zero_counts": 1000},
            "tiles": [{"path": "tiles/t.json", "origin": [0, 0], "size": [9, 9]}],
        });
        std::fs::write(
            project.join("assets/maps/heightfield.tiles.json"),
            descriptor.to_string(),
        )
        .expect("descriptor");
        std::fs::write(project.join("src/a.rs"), "const A: &str = \"ext://kit/a.png\";").expect("reference");
        write_version(&project, false);
        project
    }

    /// Edits the sources, kills the cook at each of its points in turn, takes the edit back and
    /// cooks again: the set must be the one of the sources on disk, not what the killed cook wrote.
    fn a_killed_cook_leaves_nothing_stale(mode: &str, each: impl Fn(&Path)) {
        let dir = regia_test_utils::unique_temp_dir(&format!("cook-kill-{mode}"));
        let project = versioned_project(&dir);
        cook(&project);
        cook_by(mode, &project);
        let old = assets_of(&view(&project));
        write_version(&project, true);
        cook_by(mode, &project);
        let new = assets_of(&view(&project));
        assert_ne!(old, new, "the edit changes the set");
        write_version(&project, false);
        cook_by(mode, &project);
        for at in 1.. {
            each(&dir);
            write_version(&project, true);
            let killed = killed_by_mode(mode, &project, at);
            let seen = assets_of(&view(&project));
            assert!(seen == old || seen == new, "{mode}, point {at}: a mixed set");
            if at % 2 == 0 {
                cook_by(mode, &project);
                assert!(
                    assets_of(&view(&project)) == new,
                    "{mode}, point {at}: stale after the kill"
                );
            }
            write_version(&project, false);
            cook_by(mode, &project);
            assert!(
                assets_of(&view(&project)) == old,
                "{mode}, point {at}: stale after the edit was taken back"
            );
            if !killed {
                assert!(at > 5, "{mode}: {at} points");
                break;
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_killed_project_cook_leaves_nothing_stale() {
        a_killed_cook_leaves_nothing_stale("project", |_| {});
    }

    #[test]
    fn a_killed_live_cook_leaves_nothing_stale() {
        a_killed_cook_leaves_nothing_stale("live", |_| {});
    }

    #[test]
    fn a_killed_extension_cook_leaves_nothing_stale() {
        a_killed_cook_leaves_nothing_stale("extension", |_| {});
    }

    /// Both versions are in the shared cache, so every cook of the image is a fetch.
    #[test]
    fn a_killed_fetch_from_the_shared_cache_leaves_nothing_stale() {
        a_killed_cook_leaves_nothing_stale("shared", |_| {});
    }

    /// The shared cache is emptied before each kill, so the killed cook uploads. Every entry it left
    /// is whole.
    #[test]
    fn a_killed_upload_to_the_shared_cache_leaves_nothing_stale() {
        a_killed_cook_leaves_nothing_stale("shared", |dir| {
            let mut entries = Vec::new();
            for shard in std::fs::read_dir(dir.join("share/v1"))
                .into_iter()
                .flatten()
                .flatten()
            {
                entries.extend(std::fs::read_dir(shard.path()).expect("shard").flatten());
            }
            for entry in entries {
                let bytes = std::fs::read(entry.path()).expect("entry");
                crate::cook_cache::verify_entry(&bytes).expect("a whole entry");
                std::fs::remove_file(entry.path()).expect("empty the cache");
            }
        });
    }
}
