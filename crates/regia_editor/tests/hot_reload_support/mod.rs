// SPDX-License-Identifier: MPL-2.0
//! The code shared by the hot reload test targets (ADR-11166): the fixture guard and its journal
//! (ADR-8787), the host and game builds into `target/hot-reload-m3`, the host run and the observation
//! parser. `tests/hot_reload.rs` holds the tests that run the host; they pay the cold build of that
//! target when no warm-up ran, so beside a loaded machine that binary can reach a gate's per-binary
//! limit. `tests/hot_reload_guard.rs` holds the guard tests, which need no host and no build: their
//! result survives when the host binary's run is lost. Each target includes this file as its
//! `support` module.
#![allow(clippy::unwrap_used, dead_code)] // each including test uses a part (as tests/format_corpus_support does); ADR-11166

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// The tests edit the one workspace fixture in place, so they run one at a time.
pub(crate) static FIXTURE_LOCK: Mutex<()> = Mutex::new(());

/// Resolves the hot-reload build target directory (`<CARGO_TARGET_DIR>/hot-reload-m3` when
/// `CARGO_TARGET_DIR` is set, otherwise `<workspace>/target/hot-reload-m3`; ADR-15561).
pub(crate) fn hot_reload_target_dir(workspace: &Path) -> PathBuf {
    hot_reload_target_dir_from(workspace, std::env::var_os("CARGO_TARGET_DIR").as_deref())
}

/// Pure helper for [`hot_reload_target_dir`].
pub(crate) fn hot_reload_target_dir_from(
    workspace: &Path,
    target_dir_env: Option<&std::ffi::OsStr>,
) -> PathBuf {
    match target_dir_env {
        Some(dir) if !dir.is_empty() => {
            let path = PathBuf::from(dir);
            let base = if path.is_absolute() {
                path
            } else {
                workspace.join(path)
            };
            base.join("hot-reload-m3")
        }
        _ => workspace.join("target/hot-reload-m3"),
    }
}

/// Builds `regia-hot-host`, runs `script` once, and returns the parsed observations, the
/// host's stderr, and the hot directory. `label` names the temp work dir so the tests never
/// collide; the fixture source is held for the whole run ([`FIXTURE_LOCK`]).
pub(crate) fn run_hot_fixture(label: &str, script: &str) -> (Vec<Obs>, String, PathBuf) {
    // A test that panicked while holding the lock has already restored the source.
    let _turn = FIXTURE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let workspace = workspace_root();
    let target = hot_reload_target_dir(&workspace);
    let fixture_src = workspace.join("samples/hot_fixture/src/lib.rs");
    let restore = FixtureGuard::acquire(&fixture_src, &target);
    assert_committed_fixture(&fixture_src, &restore.original);
    let work = std::env::temp_dir().join(format!("regia-hot-m3-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).expect("work dir");
    let script_path = work.join("script.txt");
    std::fs::write(&script_path, script).expect("script");

    let hot = work.join(".regia").join("hot");
    build_host(&workspace, &target);
    #[cfg(target_os = "macos")]
    warm_game_build(&workspace, &target);

    let output = run_host(&workspace, &target, &hot, &script_path);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "host failed {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    let observations = parse_observations(&stdout);
    (observations, stderr, hot)
}

pub(crate) fn assert_field_edit(add_field: &Obs) {
    assert_eq!(add_field.value("accepted"), "true", "{add_field:?}");
    assert_eq!(add_field.value("heading"), "0", "new field must take Default");
    assert_eq!(add_field.value("speed"), "4.5");
    assert_eq!(add_field.value("tag"), "15");
    assert_eq!(add_field.value("hits"), "6");
    assert_eq!(add_field.value("marker"), "1");
    assert_eq!(add_field.value("movers"), "1");
    assert_eq!(add_field.value("sim"), "7");
    assert_eq!(add_field.value("phase"), "running");
}

pub(crate) fn script() -> String {
    let mut out = String::new();
    out.push_str("reload\nframes 3\nobserve baseline\n");
    push_replace(
        &mut out,
        "    pub tag: u32,\n",
        "    pub tag: u32,\n    pub heading: f32,\n",
    );
    out.push_str("reload\nframes 3\nobserve add_field\n");
    push_replace(&mut out, "    score.marker = 1;\n", "    score.marker = 2;\n");
    out.push_str("reload\nframes 3\nobserve system\n");
    push_replace(&mut out, "    pub speed: f32,\n", "    pub speed: f64,\n");
    out.push_str("reload\nframes 3\nobserve retype\n");
    out.push_str("append\nfn hot_reload_syntax_error() { break }\n===\n");
    out.push_str("reload\nframes 3\nobserve build_failed\n");
    out
}

/// The script of [`hot_fixture_removes_a_field_renames_a_system_and_survives_twenty_reloads`]:
/// add `heading`, remove it, rename `move_bodies` with a new body, then reload until the host
/// has mapped 20 libraries (one frame after each).
pub(crate) fn acceptance_script() -> String {
    let mut out = String::new();
    out.push_str("reload\nframes 3\nobserve baseline\n");
    push_replace(
        &mut out,
        "    pub tag: u32,\n",
        "    pub tag: u32,\n    pub heading: f32,\n",
    );
    out.push_str("reload\nframes 3\nobserve added\n");
    push_replace(&mut out, "    pub heading: f32,\n", "");
    out.push_str("reload\nframes 3\nobserve removed\n");
    push_replace(
        &mut out,
        "    app.add_systems(Update, move_bodies);\n",
        "    app.add_systems(Update, move_bodies_renamed);\n",
    );
    push_replace(
        &mut out,
        "fn move_bodies(mut score: ResMut<Score>, mut bodies: Query<&mut Mover>) {\n",
        "fn move_bodies_renamed(mut score: ResMut<Score>, mut bodies: Query<&mut Mover>) {\n",
    );
    push_replace(&mut out, "    score.marker = 1;\n", "    score.marker = 3;\n");
    out.push_str("reload\nframes 3\nobserve renamed\n");
    // Reloads 5..=20 with no further edit: each is a new salted build and a full swap.
    for _ in 5..=20 {
        out.push_str("reload\nframes 1\n");
    }
    out.push_str("observe twenty\n");
    out
}

pub(crate) fn push_replace(out: &mut String, from: &str, to: &str) {
    out.push_str("replace\n");
    out.push_str(from);
    out.push_str("---\n");
    out.push_str(to);
    out.push_str("===\n");
}

/// Holds the workspace fixture for one run and writes the original source back, including after a
/// run that was killed (ADR-8787).
///
/// `Drop` restores the source after a normal end or a panic, but a SIGKILL (a per-binary
/// timeout, a Ctrl-C) skips it, and the killed test's `regia-hot-host` child kept editing the
/// fixture. A run killed that way leaves the fixture renamed (`move_bodies_renamed`,
/// `marker = 3`), and the next run fails with "pattern not found" before any assertion.
///
/// So the guard also keeps a journal: before the first edit it writes the original source to
/// `<target>/hot-fixture-lib.rs.journal` (temp file + rename, so it is never half written), and
/// it removes the journal only after the source is back. A run that finds a journal knows the
/// previous run died while editing: it copies the edited source to
/// `<target>/hot-fixture-lib.rs.interrupted` (nothing is lost) and restores the journal first.
/// An exclusive file lock on `<target>/hot-fixture.lock` serializes runs across processes (the
/// in-process [`FIXTURE_LOCK`] only covers threads); the OS releases it when a process dies.
///
/// ADR-10281: the journal lives in `target/`, which can outlive the source tree: a source tree
/// rebuilt over a warm target can still hold a journal from a run killed under an older fixture,
/// and the guard would "restore" that stale text over the new committed fixture (and `Drop` would
/// write it back), so later checks fail after the hot reload tests. The journal therefore records
/// the fixture file's identity ([`file_identity`]). The host and this guard edit the file in
/// place, which keeps its identity; a checkout or an archive extraction replaces the file, which
/// changes it. A journal whose identity differs is stale: it is set aside as
/// `<target>/hot-fixture-lib.rs.stale` and the current source is the original.
pub(crate) struct FixtureGuard {
    pub(crate) path: PathBuf,
    pub(crate) journal: PathBuf,
    pub(crate) original: String,
    /// Held for the whole run; `None` only in [`FixtureGuard::abandon`].
    pub(crate) lock: Option<std::fs::File>,
}

/// The journal file in the hot reload target dir: [`JOURNAL_HEADER`], the fixture's identity,
/// a newline, then the original source.
pub(crate) const JOURNAL: &str = "hot-fixture-lib.rs.journal";

/// The first word of the journal's first line (format 1).
pub(crate) const JOURNAL_HEADER: &str = "regia-hot-fixture-journal-1";

/// The journal before ADR-10281: the original source alone, no identity.
pub(crate) const LEGACY_JOURNAL: &str = "hot-fixture-lib.rs.pristine";

/// Where a stale journal is set aside (nothing is lost).
pub(crate) const STALE_JOURNAL: &str = "hot-fixture-lib.rs.stale";

/// The identity of the file at `path`: device, inode and birth time on Unix, birth time elsewhere.
/// An in-place write (`std::fs::write` truncates) keeps it; replacing the file changes it. Where
/// the platform reports none of them the identity is constant, and the guard restores as before.
pub(crate) fn file_identity(path: &Path) -> String {
    let Ok(meta) = std::fs::metadata(path) else {
        return "missing".to_string();
    };
    let born = meta
        .created()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or_else(|| "none".to_string(), |since| since.as_nanos().to_string());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("dev={} ino={} born={born}", meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        format!("born={born}")
    }
}

impl FixtureGuard {
    pub(crate) fn acquire(path: &Path, target: &Path) -> Self {
        std::fs::create_dir_all(target).expect("hot reload target dir");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(target.join("hot-fixture.lock"))
            .expect("open fixture lock");
        lock.lock().expect("lock fixture");
        let journal = target.join(JOURNAL);
        let mut current = std::fs::read_to_string(path).expect("read fixture");
        let legacy = target.join(LEGACY_JOURNAL);
        let legacy_text = match std::fs::read_to_string(&legacy) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("read fixture journal {}: {error}", legacy.display()),
        };
        if let Some(pristine) = legacy_text.as_deref()
            && current != pristine
        {
            // No identity to tell a killed run from a replaced source: restore only a source that
            // is visibly not the committed fixture, keep any other as the original.
            if fixture_looks_committed(&current) {
                set_aside(
                    &legacy,
                    target,
                    path,
                    "it predates the identity check and the source differs",
                );
            } else {
                keep_interrupted_and_restore(path, target, &legacy, &current, pristine);
                current = pristine.to_string();
            }
        }
        let original = match std::fs::read_to_string(&journal) {
            Ok(text) => {
                let (header, pristine) = text.split_once('\n').unwrap_or((text.as_str(), ""));
                let recorded = header.strip_prefix(JOURNAL_HEADER).map(str::trim);
                if recorded == Some(file_identity(path).as_str()) {
                    if current != pristine {
                        keep_interrupted_and_restore(path, target, &journal, &current, pristine);
                    }
                    pristine.to_string()
                } else {
                    set_aside(
                        &journal,
                        target,
                        path,
                        "the source file was replaced after it was written",
                    );
                    write_journal(path, target, &current);
                    current
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                write_journal(path, target, &current);
                current
            }
            Err(error) => panic!("read fixture journal {}: {error}", journal.display()),
        };
        if legacy_text.is_some() {
            // The new journal (written above or kept) now protects the source.
            std::fs::remove_file(&legacy).ok();
        }
        Self {
            path: path.to_path_buf(),
            journal,
            original,
            lock: Some(lock),
        }
    }

    /// What a SIGKILL does to a run: the OS releases the lock, nothing is restored and the
    /// journal stays.
    pub(crate) fn abandon(mut self) {
        drop(self.lock.take());
        std::mem::forget(self);
    }
}

impl Drop for FixtureGuard {
    fn drop(&mut self) {
        match std::fs::write(&self.path, &self.original) {
            // Only a restored source retires the journal; otherwise the next run restores it.
            Ok(()) => {
                if let Err(error) = std::fs::remove_file(&self.journal) {
                    eprintln!("failed to remove {}: {error}", self.journal.display());
                }
            }
            Err(error) => eprintln!("failed to restore {}: {error}", self.path.display()),
        }
    }
}

/// Publishes the journal for `path` (temp file + rename, so it is never half written).
pub(crate) fn write_journal(path: &Path, target: &Path, original: &str) {
    let temp = target.join(format!("hot-fixture-lib.rs.{}.tmp", std::process::id()));
    let text = format!("{JOURNAL_HEADER} {}\n{original}", file_identity(path));
    std::fs::write(&temp, text).expect("write fixture journal");
    std::fs::rename(&temp, target.join(JOURNAL)).expect("publish fixture journal");
}

/// A killed run left `path` edited: keep the edited copy, then write `pristine` back in place.
pub(crate) fn keep_interrupted_and_restore(
    path: &Path,
    target: &Path,
    journal: &Path,
    current: &str,
    pristine: &str,
) {
    let kept = target.join("hot-fixture-lib.rs.interrupted");
    std::fs::write(&kept, current).expect("keep interrupted fixture");
    std::fs::write(path, pristine).expect("restore fixture from journal");
    eprintln!(
        "restored {} from {}: an earlier run was killed while editing it (its edited copy is {})",
        path.display(),
        journal.display(),
        kept.display()
    );
}

/// Moves a stale `journal` to [`STALE_JOURNAL`] so it is never restored over `path`.
pub(crate) fn set_aside(journal: &Path, target: &Path, path: &Path, why: &str) {
    let stale = target.join(STALE_JOURNAL);
    std::fs::rename(journal, &stale).expect("set aside stale fixture journal");
    eprintln!(
        "kept {} as it is and set aside the journal {} as {}: {why}",
        path.display(),
        journal.display(),
        stale.display()
    );
}

/// Whether `source` has every line the scripts replace (the script test's too: `stamp = 1` and the
/// three marked `Spinner` blocks) and none of the lines they add.
pub(crate) fn fixture_looks_committed(source: &str) -> bool {
    FIXTURE_ANCHORS.iter().all(|anchor| source.contains(anchor))
        && source.contains("        self.stamp = 1;\n")
        && source.matches("// spinner-begin").count() == 3
        && !source.contains("pub heading")
        && !source.contains("hot_reload_syntax_error")
}

/// Lines the edit scripts replace, as committed.
pub(crate) const FIXTURE_ANCHORS: [&str; 5] = [
    "    pub speed: f32,\n",
    "    pub tag: u32,\n",
    "    score.marker = 1;\n",
    "    app.add_systems(Update, move_bodies);\n",
    "fn move_bodies(mut score: ResMut<Score>, mut bodies: Query<&mut Mover>) {\n",
];

/// Fails with the cause, before any build, when the fixture the run starts from is not the
/// committed one: an edited copy left by a run killed before [`FixtureGuard`] kept a journal or a
/// hand edit. Without this the host only reported "pattern not found".
pub(crate) fn assert_committed_fixture(path: &Path, source: &str) {
    let missing: Vec<&str> = FIXTURE_ANCHORS
        .iter()
        .copied()
        .filter(|anchor| !source.contains(anchor))
        .collect();
    assert!(
        missing.is_empty() && !source.contains("pub heading"),
        "{} is not the committed fixture (left edited by a killed run, or edited by hand): \
         restore it (`git checkout -- samples/hot_fixture`) and rerun; missing lines: {missing:?}",
        path.display()
    );
}

pub(crate) fn workspace_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    dir.pop();
    dir.pop();
    dir
}

/// Builds `regia-hot-host` with the host's `REGIA_ABI_HASH` pin (ADR-348, ADR-7774 (2)).
///
/// The host passes the pin to every game build. The engine crates no longer read it (see
/// `regia_framework::abi_hash`), so the pin rebuilds only the game library; the host build still
/// carries it so this build and the game builds see one environment whatever the test process
/// inherited (a test binary run directly lacks the editor build script's `rustc-env`).
pub(crate) fn build_host(workspace: &Path, target: &Path) {
    let status = Command::new("cargo")
        .current_dir(workspace)
        .env("RUSTFLAGS", "-C prefer-dynamic")
        .env("CARGO_TARGET_DIR", target)
        .env("REGIA_ABI_HASH", regia_editor::host_abi_hash().to_string())
        .args(["build", "--manifest-path"])
        .arg(workspace.join("Cargo.toml"))
        .args([
            "-p",
            "regia_editor",
            "--bin",
            "regia-hot-host",
            "--features",
            "hot-dylib",
        ])
        .status()
        .expect("spawn cargo build");
    assert!(status.success(), "regia-hot-host failed to build: {status}");
}

/// macOS only: runs the host's salted game build once before the script starts.
///
/// On the Apple M5 run the first reload was refused ("engine changed") because that first game
/// build relinked `regia_dylib` under the running host (ADR-278). A warm-up build with the same
/// flags makes the engine dylib final, so the fingerprint is stable when the script reloads.
///
/// The warm-up carries the host's `REGIA_ABI_HASH` pin (ADR-348) so it builds the game library
/// exactly as the host's first reload does. `build_host` carries the same pin; Linux resolves the
/// same features there and needs no warm-up.
#[cfg(target_os = "macos")]
pub(crate) fn warm_game_build(workspace: &Path, target: &Path) {
    let status = Command::new("cargo")
        .current_dir(workspace)
        .env("RUSTFLAGS", "-C prefer-dynamic")
        .env("CARGO_TARGET_DIR", target)
        .env("REGIA_ABI_HASH", regia_editor::host_abi_hash().to_string())
        .env("CARGO_TERM_COLOR", "never")
        .args(["rustc", "--manifest-path"])
        .arg(workspace.join("Cargo.toml"))
        .args([
            "-p",
            "hot_fixture",
            "--lib",
            "--crate-type",
            "dylib",
            "--features",
            "hot-reload",
            "--target-dir",
        ])
        .arg(target)
        .args(["--", "-C", "prefer-dynamic", "-C", "metadata=hotgenwarm"])
        .status()
        .expect("spawn cargo rustc");
    assert!(status.success(), "hot_fixture warm-up build failed: {status}");
}

pub(crate) fn run_host(workspace: &Path, target: &Path, hot: &Path, script: &Path) -> std::process::Output {
    let bin_name = if cfg!(windows) {
        "regia-hot-host.exe"
    } else {
        "regia-hot-host"
    };
    let bin = target.join("debug").join(bin_name);
    let mut command = Command::new(&bin);
    command
        .current_dir(workspace)
        .env("RUSTFLAGS", "-C prefer-dynamic")
        .env("CARGO_TARGET_DIR", target)
        .env("RUST_BACKTRACE", "1")
        .arg("--manifest")
        .arg(workspace.join("Cargo.toml"))
        .arg("--package")
        .arg("hot_fixture")
        .arg("--crate-dir")
        .arg(workspace.join("samples/hot_fixture"))
        .arg("--target-dir")
        .arg(target)
        .arg("--hot-dir")
        .arg(hot)
        .arg("--script")
        .arg(script);
    let lib_dir = toolchain_lib_dir();
    let profile = target.join("debug");
    let deps = profile.join("deps");
    #[cfg(windows)]
    {
        let mut path = lib_dir.into_os_string();
        path.push(";");
        path.push(profile.as_os_str());
        path.push(";");
        path.push(deps.as_os_str());
        path.push(";");
        if let Some(existing) = regia_core::brand::env_var_os("PATH") {
            path.push(existing);
        }
        command.env("PATH", path);
    }
    #[cfg(not(windows))]
    {
        /// The dynamic loader's search-path variable off Windows. dyld ignores `LD_LIBRARY_PATH`: under
        /// `cargo test` the host still found the toolchain's `libstd` through the `DYLD_FALLBACK_LIBRARY_PATH`
        /// cargo sets, but a test binary run directly left `regia-hot-host` unable to load it.
        const LIBRARY_PATH_VAR: &str = if cfg!(target_os = "macos") {
            "DYLD_LIBRARY_PATH"
        } else {
            "LD_LIBRARY_PATH"
        };
        let mut path = lib_dir.into_os_string();
        path.push(":");
        path.push(profile.as_os_str());
        path.push(":");
        path.push(deps.as_os_str());
        path.push(":");
        if let Some(existing) = regia_core::brand::env_var_os(LIBRARY_PATH_VAR) {
            path.push(existing);
        }
        command.env(LIBRARY_PATH_VAR, path);
    }
    command.output().expect("spawn regia-hot-host")
}

pub(crate) fn toolchain_lib_dir() -> PathBuf {
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .expect("rustc sysroot");
    let sysroot = String::from_utf8_lossy(&sysroot.stdout).trim().to_string();
    let verbose = Command::new("rustc").arg("-vV").output().expect("rustc -vV");
    let verbose = String::from_utf8_lossy(&verbose.stdout);
    let host = verbose
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .expect("host triple")
        .trim();
    PathBuf::from(sysroot).join("lib/rustlib").join(host).join("lib")
}

#[derive(Debug)]
pub(crate) struct Obs {
    pub(crate) fields: Vec<(String, String)>,
    pub(crate) detail: String,
}

impl Obs {
    pub(crate) fn value(&self, key: &str) -> &str {
        if key == "detail" {
            return &self.detail;
        }
        self.fields
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or("")
    }

    pub(crate) fn ms(&self) -> u128 {
        self.value("ms").parse().unwrap_or(Duration::MAX.as_millis())
    }

    pub(crate) fn int(&self, key: &str) -> i64 {
        self.value(key).parse().unwrap_or(-1)
    }
}

pub(crate) fn parse_observations(stdout: &str) -> Vec<Obs> {
    stdout
        .lines()
        .filter(|line| line.starts_with("OBS "))
        .map(|line| {
            let mut fields = Vec::new();
            let mut detail = String::new();
            let rest = line.trim_start_matches("OBS ");
            if let Some(index) = rest.find(" detail=") {
                detail = rest[index + " detail=".len()..].to_string();
                for token in rest[..index].split_whitespace() {
                    if let Some((key, value)) = token.split_once('=') {
                        fields.push((key.to_string(), value.to_string()));
                    }
                }
            }
            Obs { fields, detail }
        })
        .collect()
}

pub(crate) fn obs<'a>(observations: &'a [Obs], name: &str) -> &'a Obs {
    observations
        .iter()
        .find(|item| item.value("name") == name)
        .unwrap_or_else(|| panic!("missing observation {name}: {observations:?}"))
}
