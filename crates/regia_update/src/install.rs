// SPDX-License-Identifier: MPL-2.0
//! The install folder: staging, the journaled swap, probation, rollback and the self-update mode check.
//!
//! Everything lives in the layout's work folder (`<install>/.update/` by default) on the same file system as the
//! install, so every move is a rename:
//!
//! | Path | What |
//! |---|---|
//! | `download/<sha256>.archive` (`.part` while it downloads) | the download, resumed across starts |
//! | `staging/` | the unpacked new version |
//! | `previous/` | the entries the last update replaced or removed, kept for rollback |
//! | `failed/`, `trash-*` | what a rollback moved out; removed on a later start |
//! | `journal.json` | `swapping` while entries move, `probation` until the new version reports it started |
//! | `ready` | written once the new version is up ([`Install::report_started`]) |
//! | `journal.json.bad`, `previous.bad/` | a journal that did not read, and the old files of its update; removed once a later version is confirmed |
//! | `bad-version` | a version that was rolled back; it is not installed again |
//! | `lock` | held while one process runs its update step ([`Install::lock`]) |
//!
//! The swap moves each top-level entry: the old one to `previous/`, then the new one into place. An old entry the
//! new version does not ship goes to `previous/` too (unless the layout keeps it, [`InstallLayout::keep`]), so a
//! rollback restores it. Renaming a running executable is allowed on Linux, macOS and Windows, which is how a
//! running launcher replaces itself. The journal is on disk before the first rename and every rename is on disk
//! before the journal says `probation`, so a crash at any point leaves a journal from which the next start puts
//! the old version back before doing anything else.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use semver::Version;

use crate::archive;
use crate::manifest::{ArchiveKind, parse_version};
use crate::platform;

/// Largest `VERSION` (or `bad-version`) file read: one version line.
const MAX_VERSION_FILE: u64 = 64;
/// Largest journal read: a few phases and one entry per top-level install item.
const MAX_JOURNAL: u64 = 64 * 1024;
/// The journal format this crate writes; a journal from a newer format is treated as unreadable.
pub const JOURNAL_FORMAT: u64 = 1;
/// How long [`crate::server::confirm_later`] waits for the update lock before it gives up. A process that holds the
/// lock for longer is downloading or hangs; the update then stays on probation.
pub(crate) const CONFIRM_LOCK_WAIT: Duration = Duration::from_secs(5);
/// How many times a rename is tried before the swap gives up. Antivirus and indexers on Windows hold a just-written
/// file open for a moment, which fails a rename that succeeds a little later.
pub const RENAME_TRIES: u32 = 5;
/// The wait before the second try; each later wait doubles it.
const RENAME_BACKOFF: Duration = Duration::from_millis(20);
/// How long [`Install::lock`] polls before it reports a wait: a lock held for a moment is not another update.
const LOCK_QUIET: Duration = Duration::from_millis(500);

/// The names a game's install uses. Every name is the game's own: the engine fixes none of them.
///
/// `launcher` and `game` have no default, so a game must set them ([`InstallLayout::new`]); [`Default`] fills only
/// the generic file names. Executable names are written without the platform suffix: [`InstallLayout::launcher_file`]
/// and [`InstallLayout::game_file`] add `.exe` on Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallLayout {
    /// The product name players see, used in every player-facing line (`Partner Game`).
    pub product: String,
    /// The launcher executable at the top of the install, without the platform suffix. An install without it is
    /// not a complete release.
    pub launcher: String,
    /// The game executable, without the platform suffix: in [`InstallLayout::bin_dir`] or at the top.
    pub game: String,
    /// The file at the top of the install holding the installed version on its first line.
    pub version_file: String,
    /// A file at the top of the install that says another program (a package manager, a store) owns updates.
    pub managed_marker: String,
    /// The folder at the top of the install holding update state (staging, journal, previous version).
    pub work_dir: String,
    /// The folder the game executable sits in, when it is not at the top of the install.
    pub bin_dir: Option<String>,
    /// Top-level names the game writes at run time (saves, logs, settings). The swap never moves them, even when
    /// the new version does not ship them; an entry of that name in a release is not installed.
    pub keep: Vec<String>,
}

impl Default for InstallLayout {
    fn default() -> Self {
        Self {
            product: String::new(),
            launcher: String::new(),
            game: String::new(),
            version_file: "VERSION".to_owned(),
            managed_marker: "UPDATES-MANAGED".to_owned(),
            work_dir: ".update".to_owned(),
            bin_dir: Some("bin".to_owned()),
            keep: Vec::new(),
        }
    }
}

impl InstallLayout {
    /// A layout with the generic file names and the game's product, launcher and game names.
    #[must_use]
    pub fn new(product: &str, launcher: &str, game: &str) -> Self {
        Self {
            product: product.to_owned(),
            launcher: launcher.to_owned(),
            game: game.to_owned(),
            ..Self::default()
        }
    }

    /// The launcher's file name on this platform.
    #[must_use]
    pub fn launcher_file(&self) -> String {
        format!("{}{}", self.launcher, std::env::consts::EXE_SUFFIX)
    }

    /// The game's file name on this platform.
    #[must_use]
    pub fn game_file(&self) -> String {
        format!("{}{}", self.game, std::env::consts::EXE_SUFFIX)
    }

    /// Checks that every name is set and is one plain file name.
    ///
    /// # Errors
    /// The first name that is empty or holds a path separator, `.` or `..`, as a message for the game's developer.
    pub fn validate(&self) -> Result<(), String> {
        if self.product.trim().is_empty() {
            return Err("InstallLayout::product is empty".to_owned());
        }
        let mut names = vec![
            ("launcher", self.launcher.as_str()),
            ("game", self.game.as_str()),
            ("version_file", self.version_file.as_str()),
            ("managed_marker", self.managed_marker.as_str()),
            ("work_dir", self.work_dir.as_str()),
        ];
        if let Some(bin) = &self.bin_dir {
            names.push(("bin_dir", bin.as_str()));
        }
        names.extend(self.keep.iter().map(|name| ("keep", name.as_str())));
        for (field, name) in names {
            if !plain_name(name) {
                return Err(format!(
                    "InstallLayout::{field} `{name}` is not one plain file name"
                ));
            }
        }
        Ok(())
    }
}

/// A top-level entry name the journal and the layout accept: not empty, not `.` or `..`, no separator.
fn plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

/// Whether this install may update itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Download and install updates here.
    Apply,
    /// Only say that an update exists. The text is one player-facing sentence that says how to update instead.
    CheckOnly(String),
}

impl Mode {
    /// `"apply"` or `"check_only"`, for logs and the agent protocol.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::CheckOnly(_) => "check_only",
        }
    }
}

/// Unix prefixes a package manager owns.
const SYSTEM_PREFIXES: [&str; 5] = ["/usr", "/opt", "/nix", "/gnu", "/snap"];

/// Decides [`Mode`] for `root`, the folder holding the launcher. `env` reads the environment.
///
/// Self-update is refused on Android and iOS (the store installs), in a macOS `.app` bundle (replacing files breaks
/// its signature), in a Steam library or a Steam compatibility tool, under Flatpak, Snap or an AppImage, under a
/// system prefix, next to the layout's managed marker, in a folder that is not a complete release, and in a folder
/// that cannot be written.
pub fn mode(root: &Path, layout: &InstallLayout, env: &dyn Fn(&str) -> Option<OsString>) -> Mode {
    let product = &layout.product;
    if let Some(text) = platform::os_refusal(root, product) {
        return Mode::CheckOnly(text);
    }
    // A link into a Steam folder is still Steam's install.
    let resolved = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let lower = |path: &Path| -> Vec<String> {
        path.components()
            .filter_map(|c| match c {
                Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
                _ => None,
            })
            .collect()
    };
    let steam = |parts: &[String]| {
        parts.iter().any(|part| part == "compatibilitytools.d")
            || parts
                .windows(2)
                .any(|pair| pair[0] == "steamapps" && pair[1] == "common")
    };
    if steam(&lower(root)) || steam(&lower(&resolved)) {
        return Mode::CheckOnly(format!(
            "Steam keeps {product} up to date, so update it through Steam."
        ));
    }
    let set = |key: &str| env(key).is_some_and(|value| !value.is_empty());
    if set("FLATPAK_ID") || (cfg!(unix) && root.starts_with("/app")) {
        return Mode::CheckOnly(format!(
            "This copy of {product} is a Flatpak, so update it through Flatpak."
        ));
    }
    if set("SNAP") {
        return Mode::CheckOnly(format!(
            "This copy of {product} is a Snap, so update it through Snap."
        ));
    }
    if set("APPIMAGE") {
        return Mode::CheckOnly(format!(
            "This copy of {product} is an AppImage, so download the new AppImage to update it."
        ));
    }
    if cfg!(unix) && SYSTEM_PREFIXES.iter().any(|prefix| root.starts_with(prefix)) {
        return Mode::CheckOnly(format!(
            "Your package manager installed {product}, so update it with your package manager."
        ));
    }
    if root.join(&layout.managed_marker).exists() {
        return Mode::CheckOnly(format!(
            "Another program manages updates for {product}, so update it with the program that installed it."
        ));
    }
    if !root.join(&layout.version_file).is_file() || !root.join(layout.launcher_file()).is_file() {
        return Mode::CheckOnly(format!(
            "This folder is not a complete copy of {product}, so download a fresh release and install it."
        ));
    }
    if !writable(root, layout) {
        return Mode::CheckOnly(format!(
            "The {product} folder cannot be written, so unpack a fresh release into a folder you can write."
        ));
    }
    Mode::Apply
}

fn writable(root: &Path, layout: &InstallLayout) -> bool {
    let work = root.join(&layout.work_dir);
    if fs::create_dir_all(&work).is_err() {
        return false;
    }
    let probe = work.join(format!("probe-{}", std::process::id()));
    let ok = fs::write(&probe, b"ok").is_ok();
    let _ = fs::remove_file(&probe);
    ok
}

/// Why an install step failed. Display is one player-facing sentence that names the product and says what to do;
/// Debug adds the diagnostic detail (the file system error, the entry name).
#[derive(Clone, PartialEq, Eq)]
pub struct InstallError {
    message: String,
    detail: String,
}

impl InstallError {
    fn new(message: String, detail: impl Into<String>) -> Self {
        Self {
            message,
            detail: detail.into(),
        }
    }

    /// The player-facing sentence (the Display text).
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The diagnostic detail, for logs and reports.
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::fmt::Debug for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "InstallError({:?}; {})", self.message, self.detail)
    }
}

impl std::error::Error for InstallError {}

/// The journal's phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Entries are moving. Seen at start, it means the last swap was cut off.
    Swapping,
    /// The new version is in place and has not reported that it started yet.
    Probation,
}

impl Phase {
    /// `"swapping"` or `"probation"`, as the journal writes it.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Swapping => "swapping",
            Self::Probation => "probation",
        }
    }
}

/// One top-level entry the swap moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moved {
    /// File or folder name at the top of the install.
    pub name: String,
    /// The old version had this entry, so `previous/` holds it after the move.
    pub had_old: bool,
    /// The new version ships this entry. `false` for an old entry the new version dropped: the swap moves it to
    /// `previous/` and a rollback puts it back.
    pub has_new: bool,
}

/// `journal.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Journal {
    /// Where the swap is.
    pub phase: Phase,
    /// Version before the update.
    pub from: Version,
    /// Version being installed.
    pub to: Version,
    /// What moves, in move order.
    pub entries: Vec<Moved>,
}

/// Test hooks: failures injected into the swap (feature `test-support`).
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
struct Hooks {
    /// The journal write that ends the swap (`probation`) fails, as on a full disk.
    fail_probation_write: std::sync::atomic::AtomicBool,
    /// This many rename attempts fail with a sharing violation before renames succeed again.
    fail_renames: std::sync::atomic::AtomicU32,
    /// The swap stops dead after this many successful renames, as a power cut does: no undo, the journal stays.
    cut_after_renames: std::sync::atomic::AtomicU32,
    /// The journal can be read but not removed.
    fail_journal_removal: std::sync::atomic::AtomicBool,
    /// Successful renames so far, for `cut_after_renames`.
    renames: std::sync::atomic::AtomicU32,
    /// `previous/` and `failed/` can be neither removed nor moved to the trash, as when Windows holds a running
    /// executable inside them.
    #[cfg(test)]
    leftovers_stuck: std::sync::atomic::AtomicBool,
}

/// An install folder.
#[derive(Clone, Debug)]
pub struct Install {
    root: PathBuf,
    layout: InstallLayout,
    #[cfg(any(test, feature = "test-support"))]
    hooks: std::sync::Arc<Hooks>,
}

/// What a step that renames reports: the error, or a cut the test hook asked for.
enum Step {
    Failed(io::Error),
    #[cfg(any(test, feature = "test-support"))]
    Cut,
}

impl Install {
    /// The install whose top folder is `root` (the folder of the launcher), named by `layout`.
    ///
    /// On Windows every path is derived from the verbatim spelling of `root`
    /// ([`regia_core::project_path::verbatim`]), so a download is checked, unpacked and swapped in under one name
    /// however long it is.
    #[must_use]
    pub fn new(root: &Path, layout: &InstallLayout) -> Self {
        Self {
            root: regia_core::project_path::verbatim(root),
            layout: layout.clone(),
            #[cfg(any(test, feature = "test-support"))]
            hooks: std::sync::Arc::default(),
        }
    }

    /// The top folder, in its verbatim spelling on Windows.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The layout.
    #[must_use]
    pub fn layout(&self) -> &InstallLayout {
        &self.layout
    }

    /// Test hook (feature `test-support`): the journal write that ends the next swap fails, as on a full disk.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_probation_write(&self, fail: bool) {
        self.hooks
            .fail_probation_write
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test hook (feature `test-support`): the journal can be read but not removed.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_journal_removal(&self, fail: bool) {
        self.hooks
            .fail_journal_removal
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test hook (feature `test-support`): the next `count` rename attempts fail, as when another process holds
    /// a file open on Windows.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_renames(&self, count: u32) {
        self.hooks
            .fail_renames
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test hook (feature `test-support`): the next swap stops dead after `count` successful renames (`0` turns it
    /// off), leaving the folder and journal as a power cut at that point would.
    #[cfg(any(test, feature = "test-support"))]
    pub fn cut_after_renames(&self, count: u32) {
        self.hooks.renames.store(0, std::sync::atomic::Ordering::SeqCst);
        self.hooks
            .cut_after_renames
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    fn work(&self) -> PathBuf {
        self.root.join(&self.layout.work_dir)
    }

    fn product(&self) -> &str {
        &self.layout.product
    }

    /// Holds the install's update lock (`lock` in the work folder) until the returned file is dropped.
    ///
    /// Two launchers can start at once (a double launch, two windows): one's update step must not run beside the
    /// other's, or both download into one file and one's recovery puts the other's half-done swap back. When
    /// another process holds the lock for longer than a moment, `waiting` is called once and this blocks until the
    /// lock is free. `None` when no lock can be held (a read-only install, a file system without locks): the step
    /// then runs unlocked. The lock dies with its process, and the empty lock file is never rewritten or deleted.
    pub fn lock(&self, waiting: &mut dyn FnMut()) -> Option<fs::File> {
        fs::create_dir_all(self.work()).ok()?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.work().join("lock"))
            .ok()?;
        let quiet_until = std::time::Instant::now() + LOCK_QUIET;
        loop {
            match file.try_lock() {
                Ok(()) => return Some(file),
                Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < quiet_until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(fs::TryLockError::WouldBlock) => {
                    waiting();
                    return file.lock().ok().map(|()| file);
                }
                Err(fs::TryLockError::Error(_)) => return None,
            }
        }
    }

    /// [`Install::lock`] that gives up: `Err` when another process still holds the lock after `wait`. `Ok(None)` when
    /// no lock can be held here.
    fn lock_within(&self, wait: Duration) -> Result<Option<fs::File>, ()> {
        if fs::create_dir_all(self.work()).is_err() {
            return Ok(None);
        }
        let Ok(file) = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.work().join("lock"))
        else {
            return Ok(None);
        };
        let until = std::time::Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(fs::TryLockError::WouldBlock) => return Err(()),
                Err(fs::TryLockError::Error(_)) => return Ok(None),
            }
        }
    }

    /// Confirms the update `expected` describes, under the update lock. Another start may have rolled it back or
    /// begun the next one meanwhile, so a journal that is no longer `expected` is left alone. `false` when another
    /// process holds the lock for longer than `wait`; nothing changed then.
    pub(crate) fn confirm_expected(&self, expected: &Journal, wait: Duration) -> bool {
        let Ok(_lock) = self.lock_within(wait) else {
            return false;
        };
        if self.journal().as_ref() == Some(expected) {
            self.confirm();
        }
        true
    }

    /// Download folder.
    #[must_use]
    pub fn downloads(&self) -> PathBuf {
        self.work().join("download")
    }

    /// The file written once the new version is up ([`Install::report_started`]). A launcher passes its path to
    /// the game it starts, or the game writes it itself.
    #[must_use]
    pub fn ready_file(&self) -> PathBuf {
        self.work().join("ready")
    }

    /// The new version is up: writes [`Install::ready_file`] when an update is on probation. A launcher that sees
    /// it calls [`Install::confirm`].
    ///
    /// # Errors
    /// The file could not be written.
    pub fn report_started(&self) -> io::Result<()> {
        if self.journal().is_some_and(|j| j.phase == Phase::Probation) {
            write_atomic(&self.ready_file(), b"ok\n")?;
        }
        Ok(())
    }

    /// Whether [`Install::ready_file`] exists.
    #[must_use]
    pub fn started(&self) -> bool {
        self.ready_file().is_file()
    }

    fn journal_path(&self) -> PathBuf {
        self.work().join("journal.json")
    }

    fn previous(&self) -> PathBuf {
        self.work().join("previous")
    }

    /// A journal that did not read, set aside by [`Install::recover`].
    fn bad_journal(&self) -> PathBuf {
        self.work().join("journal.json.bad")
    }

    /// The `previous/` folder that belongs to [`Install::bad_journal`], moved here by the next swap.
    fn bad_previous(&self) -> PathBuf {
        self.work().join("previous.bad")
    }

    fn staging(&self) -> PathBuf {
        self.work().join("staging")
    }

    fn failed(&self) -> PathBuf {
        self.work().join("failed")
    }

    /// The installed version: the first line of the layout's version file.
    #[must_use]
    pub fn version(&self) -> Option<Version> {
        read_version(&self.root.join(&self.layout.version_file))
    }

    /// The journal, when an update is mid-way or on probation.
    #[must_use]
    pub fn journal(&self) -> Option<Journal> {
        let bytes = read_bounded(&self.journal_path(), MAX_JOURNAL).ok()?;
        parse_journal(std::str::from_utf8(&bytes).ok()?)
    }

    /// The version that was rolled back last.
    #[must_use]
    pub fn bad_version(&self) -> Option<Version> {
        read_version(&self.work().join("bad-version"))
    }

    /// Unpacks `archive` into the staging folder and checks it is a release of `version` with the layout's launcher
    /// and game. Returns the staging folder.
    ///
    /// # Errors
    /// The archive does not unpack, or it is not a complete release of `version`.
    pub fn stage(
        &self,
        kind: ArchiveKind,
        archive: &Path,
        version: &Version,
    ) -> Result<PathBuf, InstallError> {
        let staging = self.staging();
        remove_or_trash(&self.work(), &staging);
        // `archive::unpack` refuses to start while its scratch folder exists, and an unpack cut off by a power cut
        // or a killed process leaves that folder behind.
        let mut scratch = staging.clone().into_os_string();
        scratch.push(".unpacking");
        remove_or_trash(&self.work(), Path::new(&scratch));
        fs::create_dir_all(self.work()).map_err(|err| self.disk_error(&err))?;
        archive::unpack(kind, archive, &staging).map_err(|err| {
            InstallError::new(
                format!(
                    "The {} update could not be unpacked, so download a fresh release and install it.",
                    self.product()
                ),
                format!("{err:?}"),
            )
        })?;
        let check = self.check_payload(&staging, version);
        if check.is_err() {
            remove_or_trash(&self.work(), &staging);
        }
        check.map(|()| staging)
    }

    fn check_payload(&self, staging: &Path, version: &Version) -> Result<(), InstallError> {
        let broken = |detail: &str| {
            InstallError::new(
                format!(
                    "The {} update is not a complete release, so report it and download a fresh release.",
                    self.product()
                ),
                detail.to_owned(),
            )
        };
        let staged = read_version(&staging.join(&self.layout.version_file))
            .ok_or_else(|| broken("no readable version file"))?;
        if &staged != version {
            return Err(broken(&format!(
                "the archive holds {staged}, the manifest offered {version}"
            )));
        }
        if staging.join(&self.layout.work_dir).exists() {
            return Err(broken("the archive holds the update work folder"));
        }
        if !staging.join(self.layout.launcher_file()).is_file() {
            return Err(broken("no launcher"));
        }
        let game = self.layout.game_file();
        let in_bin = self
            .layout
            .bin_dir
            .as_ref()
            .is_some_and(|bin| staging.join(bin).join(&game).is_file());
        if !in_bin && !staging.join(&game).is_file() {
            return Err(broken("no game executable"));
        }
        Ok(())
    }

    fn disk_error(&self, err: &io::Error) -> InstallError {
        InstallError::new(
            format!(
                "{} could not save its update, so check free disk space and folder permissions and start it again.",
                self.product()
            ),
            err.to_string(),
        )
    }

    /// Puts the staged version in place. On error the old version is put back.
    ///
    /// # Errors
    /// An earlier swap is unfinished ([`Install::recover`] comes first), an entry could not be moved, or the
    /// finished journal could not be written; the message says whether the old version is back.
    pub fn swap(&self, from: &Version, to: &Version) -> Result<(), InstallError> {
        self.swap_observed(from, to, &mut |_| {})
    }

    /// [`Install::swap`], calling `moved_one` with each entry's name once it is in place. A panic in `moved_one`
    /// leaves the journal at `swapping`, as a cut-off swap does: [`Install::recover`] puts the old version back.
    ///
    /// # Errors
    /// As [`Install::swap`].
    pub fn swap_observed(
        &self,
        from: &Version,
        to: &Version,
        moved_one: &mut dyn FnMut(&str),
    ) -> Result<(), InstallError> {
        // `previous/` still holds the only copy of the old version's files after a rollback that failed.
        if self.journal().is_some_and(|open| open.phase == Phase::Swapping) {
            return Err(self.disk_error(&io::Error::other(
                "an earlier update is half in place and is put back first",
            )));
        }
        let staging = self.staging();
        let unreadable = |detail: String| {
            InstallError::new(
                format!(
                    "The {} update could not be read, so check folder permissions and start it again.",
                    self.product()
                ),
                detail,
            )
        };
        // The journal and `previous/` of an unfinished swap are the only way back to the old version, and this swap
        // would replace both.
        if fs::symlink_metadata(self.journal_path()).is_ok()
            && self
                .journal()
                .is_none_or(|journal| journal.phase == Phase::Swapping)
        {
            return Err(InstallError::new(
                format!(
                    "{} still has to undo an interrupted update, so close it and start it again.",
                    self.product()
                ),
                "journal.json belongs to an unfinished swap",
            ));
        }
        let mut new_names = Vec::new();
        for entry in fs::read_dir(&staging).map_err(|err| unreadable(err.to_string()))? {
            let entry = entry.map_err(|err| unreadable(err.to_string()))?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| unreadable("an entry name is not UTF-8".to_owned()))?;
            if name == self.layout.work_dir {
                return Err(unreadable("the update holds the work folder".to_owned()));
            }
            if self.layout.keep.contains(&name) {
                // Dropped with `staging/`: the live entry holds the player's data.
                continue;
            }
            new_names.push(name);
        }
        new_names.sort();
        let mut stale = Vec::new();
        for entry in fs::read_dir(&self.root).map_err(|err| self.disk_error(&err))? {
            let entry = entry.map_err(|err| self.disk_error(&err))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name != self.layout.work_dir && !self.layout.keep.contains(&name) && !new_names.contains(&name)
            {
                stale.push(name);
            }
        }
        stale.sort();
        let previous = self.previous();
        // Nobody knows which files an unreadable journal had moved, so the old ones it left are kept until a version
        // is confirmed.
        if fs::symlink_metadata(self.bad_journal()).is_ok()
            && fs::symlink_metadata(&previous).is_ok()
            && fs::symlink_metadata(self.bad_previous()).is_err()
        {
            fs::rename(&previous, self.bad_previous()).map_err(|err| self.disk_error(&err))?;
        }
        // A rollback treats every entry in `previous/` as moved there by this swap, so an earlier update's entry
        // left behind would be put in place over the old version: refuse to start until both folders are gone.
        for leftover in [&previous, &self.failed()] {
            if !self.leftovers_stuck() {
                remove_or_trash(&self.work(), leftover);
            }
            if fs::symlink_metadata(leftover).is_ok() {
                return Err(self.disk_error(&io::Error::other(format!(
                    "{} is left from an earlier update and could not be removed",
                    leftover.display()
                ))));
            }
        }
        fs::create_dir_all(&previous).map_err(|err| self.disk_error(&err))?;
        let mut entries: Vec<Moved> = new_names
            .iter()
            .map(|name| Moved {
                name: name.clone(),
                had_old: fs::symlink_metadata(self.root.join(name)).is_ok(),
                has_new: true,
            })
            .collect();
        entries.extend(stale.into_iter().map(|name| Moved {
            name,
            had_old: true,
            has_new: false,
        }));
        let mut journal = Journal {
            phase: Phase::Swapping,
            from: from.clone(),
            to: to.clone(),
            entries,
        };
        self.write_journal(&journal)
            .map_err(|err| self.disk_error(&err))?;
        let _ = fs::remove_file(self.ready_file());
        for moved in &journal.entries {
            let live = self.root.join(&moved.name);
            let mut step = Ok(());
            if moved.had_old {
                step = self.rename(&live, &previous.join(&moved.name));
            }
            if moved.has_new && step.is_ok() {
                step = self.rename(&staging.join(&moved.name), &live);
            }
            match step {
                Ok(()) => {}
                #[cfg(any(test, feature = "test-support"))]
                Err(Step::Cut) => return Err(InstallError::new(String::new(), "cut by the test hook")),
                Err(Step::Failed(err)) => {
                    let undo = self.undo_swap(&journal);
                    return Err(self.swap_failed(&format!("{}: {err}", moved.name), undo));
                }
            }
            moved_one(&moved.name);
        }
        // Every rename must be on disk before the journal says the swap is done.
        for dir in [&self.root, &previous, &staging] {
            platform::sync_dir(dir);
        }
        journal.phase = Phase::Probation;
        let finished = if self.probation_write_fails() {
            Err(io::Error::from(io::ErrorKind::StorageFull))
        } else {
            self.write_journal(&journal)
        };
        if let Err(err) = finished {
            // The journal still says `swapping` over a complete new version: put the old one back now, so the
            // version that starts is the one the caller reports.
            let undo = self.undo_swap(&journal);
            return Err(self.swap_failed(&format!("probation journal: {err}"), undo));
        }
        remove_or_trash(&self.work(), &staging);
        Ok(())
    }

    fn swap_failed(&self, detail: &str, undo: Result<(), InstallError>) -> InstallError {
        let product = self.product();
        match undo {
            Ok(()) => InstallError::new(
                format!(
                    "{product} could not finish updating and is back on the version it had, so close it, check folder \
                     permissions and start it again."
                ),
                detail.to_owned(),
            ),
            Err(undo) => InstallError::new(
                format!(
                    "{product} could not finish updating or go back to the version it had, so start it again to go \
                     back, or install a fresh release in a new folder."
                ),
                format!("{detail}; {}", undo.detail()),
            ),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn probation_write_fails(&self) -> bool {
        self.hooks
            .fail_probation_write
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn probation_write_fails(&self) -> bool {
        false
    }

    #[cfg(test)]
    fn leftovers_stuck(&self) -> bool {
        self.hooks
            .leftovers_stuck
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(not(test))]
    fn leftovers_stuck(&self) -> bool {
        false
    }

    /// One rename, tried [`RENAME_TRIES`] times with a doubling wait between tries.
    fn rename(&self, from: &Path, to: &Path) -> Result<(), Step> {
        let mut wait = RENAME_BACKOFF;
        let mut tries = 0;
        loop {
            tries += 1;
            match self.rename_once(from, to) {
                Ok(()) => break,
                Err(err) if tries < RENAME_TRIES && retryable(&err) => {
                    std::thread::sleep(wait);
                    wait = wait.saturating_mul(2);
                }
                Err(err) => return Err(Step::Failed(err)),
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        {
            use std::sync::atomic::Ordering;
            let cut = self.hooks.cut_after_renames.load(Ordering::SeqCst);
            let done = self.hooks.renames.fetch_add(1, Ordering::SeqCst) + 1;
            if cut != 0 && done >= cut {
                self.hooks.cut_after_renames.store(0, Ordering::SeqCst);
                return Err(Step::Cut);
            }
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    fn rename_once(&self, from: &Path, to: &Path) -> io::Result<()> {
        use std::sync::atomic::Ordering;
        let counter = &self.hooks.fail_renames;
        let mut left = counter.load(Ordering::SeqCst);
        let injected = loop {
            if left == 0 {
                break false;
            }
            match counter.compare_exchange(left, left - 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break true,
                Err(now) => left = now,
            }
        };
        if injected {
            return Err(io::Error::from(io::ErrorKind::ResourceBusy));
        }
        fs::rename(from, to)
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn rename_once(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    /// A cut-off swap found at start: puts the old version back. Returns the journal it undid. After an error the
    /// journal and `previous/` are still there, and nothing may be installed until a later call finishes.
    ///
    /// A journal that exists but does not read (a power cut, a full disk, garbage) is kept as `journal.json.bad`
    /// and reported: what it said cannot be known, so the files in place start as they are and `previous/` keeps
    /// the old version's files.
    pub fn recover(&self) -> Option<Result<Journal, InstallError>> {
        let Some(journal) = self.journal() else {
            return self.set_aside_damaged_journal();
        };
        if journal.phase != Phase::Swapping {
            return None;
        }
        Some(self.undo_swap(&journal).map(|()| journal))
    }

    /// Puts every entry back, then ends the journal. After an error the journal stays: the entries it names are
    /// still in `previous/`, and the next [`Install::recover`] moves back the ones that are left.
    fn undo_swap(&self, journal: &Journal) -> Result<(), InstallError> {
        self.rollback_entries(journal)?;
        self.end_journal()
    }

    /// Removes the journal of an update that was undone. A journal that stays is an error: the next start undoes
    /// the update again, so a caller that starts over after a finished recovery would never stop doing it.
    fn end_journal(&self) -> Result<(), InstallError> {
        match self.remove_journal() {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(InstallError::new(
                format!(
                    "{} is back on the version it had but could not finish cleaning up, so check folder permissions \
                     and start it again.",
                    self.product()
                ),
                format!("remove journal.json: {err}"),
            )),
            _ => Ok(()),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn remove_journal(&self) -> io::Result<()> {
        if self
            .hooks
            .fail_journal_removal
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        fs::remove_file(self.journal_path())
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn remove_journal(&self) -> io::Result<()> {
        fs::remove_file(self.journal_path())
    }

    fn set_aside_damaged_journal(&self) -> Option<Result<Journal, InstallError>> {
        let path = self.journal_path();
        fs::symlink_metadata(&path).ok()?;
        let bad = self.bad_journal();
        let kept = match fs::rename(&path, &bad) {
            Ok(()) => "kept as journal.json.bad".to_owned(),
            Err(err) => format!("could not keep a copy: {err}"),
        };
        Some(Err(InstallError::new(
            format!(
                "{} could not read its update progress after an interrupted update, so if it fails to start, \
                 install a fresh release in a new folder.",
                self.product()
            ),
            kept,
        )))
    }

    /// The new version started: keeps it. `previous/` stays until the next update; what an unreadable journal left
    /// is removed. Does nothing unless an update is on probation: any other journal is the way back from an
    /// unfinished swap, and with none there is no new version to keep.
    ///
    /// This does not take the update lock, because the caller may hold it already; a caller that does not should
    /// take [`Install::lock`] first.
    pub fn confirm(&self) {
        if self
            .journal()
            .is_none_or(|journal| journal.phase != Phase::Probation)
        {
            return;
        }
        let _ = fs::remove_file(self.journal_path());
        let _ = fs::remove_file(self.ready_file());
        let _ = fs::remove_file(self.work().join("bad-version"));
        if fs::symlink_metadata(self.bad_previous()).is_ok() {
            remove_or_trash(&self.work(), &self.bad_previous());
            let _ = fs::remove_file(self.bad_journal());
        }
    }

    /// The new version did not start: puts the old one back and remembers the bad version.
    ///
    /// # Errors
    /// No journal, an entry could not be restored, or the journal could not be removed.
    pub fn roll_back(&self) -> Result<Journal, InstallError> {
        let journal = self.journal().ok_or_else(|| {
            InstallError::new(
                format!(
                    "{} has no earlier version to go back to, so install a fresh release in a new folder.",
                    self.product()
                ),
                "no journal",
            )
        })?;
        self.rollback_entries(&journal)?;
        let _ = write_atomic(
            &self.work().join("bad-version"),
            format!("{}\n", journal.to).as_bytes(),
        );
        self.end_journal()?;
        let _ = fs::remove_file(self.ready_file());
        Ok(journal)
    }

    fn rollback_entries(&self, journal: &Journal) -> Result<(), InstallError> {
        let previous = self.previous();
        let failed = self.failed();
        let restore_failed = |detail: String| {
            InstallError::new(
                format!(
                    "{} could not go back to the version it had, so close it, check folder permissions or install a \
                     fresh release in a new folder.",
                    self.product()
                ),
                detail,
            )
        };
        fs::create_dir_all(&failed).map_err(|err| restore_failed(err.to_string()))?;
        let mut first_error = None;
        for moved in journal.entries.iter().rev() {
            let live = self.root.join(&moved.name);
            let old = previous.join(&moved.name);
            let old_saved = fs::symlink_metadata(&old).is_ok();
            // For an entry the old version had, the live one is new only once the old one was moved out; an entry
            // not reached yet is still the old version and stays. An entry the new version dropped is never new.
            let live_is_new = moved.has_new && (!moved.had_old || old_saved);
            if live_is_new && fs::symlink_metadata(&live).is_ok() {
                let aside = failed.join(&moved.name);
                remove_or_trash(&self.work(), &aside);
                if let Err(Step::Failed(err)) = self.rename(&live, &aside) {
                    first_error.get_or_insert(format!("{}: {err}", moved.name));
                    continue;
                }
            }
            if old_saved && let Err(Step::Failed(err)) = self.rename(&old, &live) {
                first_error.get_or_insert(format!("{}: {err}", moved.name));
            }
        }
        platform::sync_dir(&self.root);
        match first_error {
            None => Ok(()),
            Some(err) => Err(restore_failed(err)),
        }
    }

    /// Removes leftovers: earlier rollbacks, trash, and downloads other than `keep` (all downloads stay when
    /// `keep` is `None`).
    pub fn tidy(&self, keep: Option<&Path>) {
        let Ok(entries) = fs::read_dir(self.work()) else {
            return;
        };
        let journal = self.journal().is_some();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("trash-") || (name == "failed" && !journal) {
                let path = entry.path();
                let _ = if path.is_dir() {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                };
            }
        }
        if let Some(keep) = keep
            && let Ok(files) = fs::read_dir(self.downloads())
        {
            for file in files.flatten() {
                if file.path() != keep {
                    let _ = fs::remove_file(file.path());
                }
            }
        }
    }

    fn write_journal(&self, journal: &Journal) -> io::Result<()> {
        let entries: Vec<serde_json::Value> = journal
            .entries
            .iter()
            .map(|m| serde_json::json!({ "name": m.name, "had_old": m.had_old, "has_new": m.has_new }))
            .collect();
        let text = serde_json::json!({
            "format": JOURNAL_FORMAT,
            "phase": journal.phase.label(),
            "from": journal.from.to_string(),
            "to": journal.to.to_string(),
            "entries": entries,
        })
        .to_string();
        write_atomic(&self.journal_path(), text.as_bytes())
    }
}

/// A rename error worth another try: anything but a missing source or a taken target. A refused permission is
/// retried too, because Windows reports a file another process holds open for a moment (an indexer, a virus
/// scanner) as access denied; a refusal that stays costs only the few short retries.
fn retryable(err: &io::Error) -> bool {
    !matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists)
}

/// Parses `journal.json`; `None` for anything this build cannot trust.
fn parse_journal(text: &str) -> Option<Journal> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let format = match value.get("format") {
        None => JOURNAL_FORMAT,
        Some(format) => format.as_u64()?,
    };
    if format == 0 || format > JOURNAL_FORMAT {
        return None;
    }
    let phase = match value.get("phase")?.as_str()? {
        "swapping" => Phase::Swapping,
        "probation" => Phase::Probation,
        _ => return None,
    };
    let from = parse_version(value.get("from")?.as_str()?)?;
    let to = parse_version(value.get("to")?.as_str()?)?;
    let mut entries = Vec::new();
    for item in value.get("entries")?.as_array()? {
        let name = item.get("name")?.as_str()?;
        if !plain_name(name) {
            return None;
        }
        let had_old = item.get("had_old")?.as_bool()?;
        let has_new = match item.get("has_new") {
            None => true,
            Some(flag) => flag.as_bool()?,
        };
        if !had_old && !has_new {
            return None;
        }
        entries.push(Moved {
            name: name.to_owned(),
            had_old,
            has_new,
        });
    }
    Some(Journal {
        phase,
        from,
        to,
        entries,
    })
}

/// Reads at most `cap` bytes of `path`; a longer file is an error.
fn read_bounded(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
    }
    Ok(bytes)
}

fn read_version(path: &Path) -> Option<Version> {
    let bytes = read_bounded(path, MAX_VERSION_FILE).ok()?;
    parse_version(String::from_utf8(bytes).ok()?.lines().next()?)
}

/// Removes `path`; when that fails (Windows keeps running executables), moves it to a trash folder that a later
/// start removes.
fn remove_or_trash(work: &Path, path: &Path) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    let removed = if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    if removed.is_err() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let _ = fs::rename(
            path,
            work.join(format!("trash-{}-{stamp}-{n}", std::process::id())),
        );
    }
}

/// Writes `bytes` to `path` through a synced temporary file and a rename, then syncs the folder, so the file is
/// either the old one or the whole new one after a power cut.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        platform::sync_dir(dir);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
