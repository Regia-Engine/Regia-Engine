// SPDX-License-Identifier: MPL-2.0
//! Byte cap for the user disk cache (`cache://`).
//!
//! One cap covers the whole cache root. Files this process has written are pinned for the
//! rest of the run. Enforcement runs when the cache is mounted, after a pipeline-cache save
//! under that root, and when `platform.cache_cap` is asked to enforce. A full scan does not
//! run on every `cache://` write: those writes only pin the new file (ADR-8011).
//!
//! The cap is a setting, not a field of the game settings struct. Exact bytes in
//! `REGIA_CACHE_CAP_BYTES` win, then gibibytes in `REGIA_CACHE_CAP_GB`, then
//! `cap_gib` in `user://cache-cap.txt` when it is greater than zero, otherwise
//! [`crate::cache_cap::DEFAULT_CAP_BYTES`].

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

/// One gibibyte, the unit of the gibibyte settings.
pub const GIB: u64 = 1024 * 1024 * 1024;

/// Cap used when no environment variable and no positive setting are present (20 GiB).
pub const DEFAULT_CAP_BYTES: u64 = 20 * GIB;

/// File name of the cap setting under the user directory (`user://`).
pub const SETTING_FILE_NAME: &str = "cache-cap.txt";

/// Where the active cap came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapSource {
    /// `REGIA_CACHE_CAP_BYTES` (or the legacy prefix) was a positive integer.
    EnvBytes,
    /// `REGIA_CACHE_CAP_GB` was a positive integer.
    EnvGib,
    /// The setting file (or a call that stored the same value) named a positive gibibyte cap.
    Setting,
    /// Nothing overrode `DEFAULT_CAP_BYTES`.
    Default,
}

impl CapSource {
    /// Stable name for logs and `platform.cache_cap` (`env_bytes`, `env_gib`, `setting`, `default`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EnvBytes => "env_bytes",
            Self::EnvGib => "env_gib",
            Self::Setting => "setting",
            Self::Default => "default",
        }
    }
}

/// What one eviction pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvictReport {
    /// Total bytes of regular files before any removal.
    pub before: u64,
    /// Total bytes of regular files after removal.
    pub after: u64,
    /// Bytes deleted.
    pub removed_bytes: u64,
    /// Files deleted.
    pub removed_count: u64,
}

impl EvictReport {
    /// A tree that was not scanned.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            before: 0,
            after: 0,
            removed_bytes: 0,
            removed_count: 0,
        }
    }
}

struct FileEntry {
    path: PathBuf,
    len: u64,
    mtime: SystemTime,
}

struct State {
    root: Option<PathBuf>,
    pinned: HashSet<PathBuf>,
    setting_gib: u32,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State {
        root: None,
        pinned: HashSet::new(),
        setting_gib: 0,
    })
});

static STARTED: AtomicBool = AtomicBool::new(false);
static TEMP_NAMES: AtomicU64 = AtomicU64::new(0);

fn lock() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|err| err.into_inner())
}

/// Resolves a cap from already-read environment strings and a gibibyte setting.
///
/// A missing string, a blank string, zero, or text that is not a positive integer is skipped.
/// Gibibyte values saturate instead of wrapping.
#[must_use]
pub fn cap_bytes_from(bytes_env: Option<&str>, gib_env: Option<&str>, setting_gib: u32) -> (u64, CapSource) {
    if let Some(bytes) = parse_positive_u64(bytes_env) {
        return (bytes, CapSource::EnvBytes);
    }
    if let Some(gib) = parse_positive_u64(gib_env) {
        return (gib.saturating_mul(GIB), CapSource::EnvGib);
    }
    if setting_gib > 0 {
        return (u64::from(setting_gib).saturating_mul(GIB), CapSource::Setting);
    }
    (DEFAULT_CAP_BYTES, CapSource::Default)
}

/// The cap for this process: environment, then the stored setting, then the default.
#[must_use]
pub fn cap_bytes() -> (u64, CapSource) {
    let setting = lock().setting_gib;
    resolve_with_setting(setting)
}

/// Stores `gib` as the setting (zero means "use the default") and returns the cap that
/// setting produces together with the stored gibibyte value.
///
/// Environment variables still win over the stored setting. The value is process-local until
/// [`write_setting_file`] persists it.
#[must_use]
pub fn resolve_cap(update_gib: Option<u32>) -> (u64, CapSource, u32) {
    let setting = {
        let mut state = lock();
        if let Some(gib) = update_gib {
            state.setting_gib = gib;
        }
        state.setting_gib
    };
    let (bytes, source) = resolve_with_setting(setting);
    (bytes, source, setting)
}

fn resolve_with_setting(setting: u32) -> (u64, CapSource) {
    let bytes_key = format!("{}CACHE_CAP_BYTES", regia_core::brand::ENV_PREFIX);
    let gib_key = format!("{}CACHE_CAP_GB", regia_core::brand::ENV_PREFIX);
    let bytes_env = regia_core::brand::env_var(bytes_key).ok();
    let gib_env = regia_core::brand::env_var(gib_key).ok();
    cap_bytes_from(bytes_env.as_deref(), gib_env.as_deref(), setting)
}

fn parse_positive_u64(text: Option<&str>) -> Option<u64> {
    let text = text?.trim();
    if text.is_empty() {
        return None;
    }
    let value = text.parse::<u64>().ok()?;
    (value > 0).then_some(value)
}

/// Reads `cap_gib=<integer>` from `path`.
///
/// # Errors
/// The file exists and could not be read. A missing file is `Ok(None)`.
pub fn read_setting_gib(path: &Path) -> io::Result<Option<u32>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(parse_setting_text(&text))
}

/// Parses setting text. Blank lines and lines starting with `#` are ignored. A later
/// `cap_gib` line replaces an earlier one. Unreadable lines are ignored.
#[must_use]
pub fn parse_setting_text(text: &str) -> Option<u32> {
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(value) = line.strip_prefix("cap_gib=") else {
            continue;
        };
        if let Ok(gib) = value.trim().parse::<u32>() {
            found = Some(gib);
        }
    }
    found
}

/// Writes `cap_gib=<gib>` atomically (temporary file, then rename).
///
/// # Errors
/// The directory could not be created or the file could not be replaced.
pub fn write_setting_file(path: &Path, gib: u32) -> io::Result<()> {
    let body = format!("cap_gib={gib}\n");
    write_atomic(path, body.as_bytes())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    let n = TEMP_NAMES.fetch_add(1, Ordering::Relaxed);
    name.push(format!(".{}-{n}.tmp", std::process::id()));
    let temp = parent.join(name);
    let result = (|| {
        // The file closes at the end of its block, before the rename (a block, not `drop`: on wasm32
        // `File` has no `Drop` impl and clippy's `drop_non_drop` rejects the call, ADR-11334).
        {
            let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// The setting file next to the app's other user files, when that directory is known.
#[must_use]
pub fn setting_file_path() -> Option<PathBuf> {
    crate::paths::user_dir().map(|dir| dir.join(SETTING_FILE_NAME))
}

fn load_setting_file() {
    let Some(path) = setting_file_path() else {
        return;
    };
    match read_setting_gib(&path) {
        Ok(Some(gib)) => {
            lock().setting_gib = gib;
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                target: "regia_platform",
                error = %err,
                path = %path.display(),
                "user cache cap setting was not read; the default cap stays in force"
            );
        }
    }
}

/// Remembers `root` as the cache tree later enforcement scans.
///
/// The path is canonicalized when the directory exists, so a cache root that is itself a
/// link still matches pins. Links below the root are never followed.
pub fn bind_root(root: &Path) {
    let stored = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    lock().root = Some(stored);
}

/// The cache root [`bind_root`] stored, if any.
#[must_use]
pub fn bound_root() -> Option<PathBuf> {
    lock().root.clone()
}

/// How many files this process has pinned.
#[must_use]
pub fn pinned_count() -> u64 {
    u64::try_from(lock().pinned.len()).unwrap_or(u64::MAX)
}

/// Pins `path` when it is a file inside the bound cache root.
///
/// A write that lands elsewhere, or a write before the root is bound, is ignored.
pub fn note_written(path: &Path) {
    let Ok(canon) = fs::canonicalize(path) else {
        return;
    };
    let mut state = lock();
    let under = state.root.as_ref().is_some_and(|root| canon.starts_with(root));
    if under {
        state.pinned.insert(canon);
    }
}

/// Pins `path` and, when that file sits in the bound cache root, enforces the cap.
///
/// Disk errors are logged. Callers on a save path still keep the file they just wrote.
pub fn note_written_and_enforce(path: &Path) {
    note_written(path);
    let Ok(canon) = fs::canonicalize(path) else {
        return;
    };
    let under = lock().root.as_ref().is_some_and(|root| canon.starts_with(root));
    if !under {
        return;
    }
    if let Err(err) = enforce_now() {
        tracing::warn!(target: "regia_platform", error = %err, "user cache eviction failed");
    }
}

/// Binds `cache_root`, loads the user setting, and enforces the cap once per process.
pub fn on_cache_mounted(cache_root: &Path) {
    bind_root(cache_root);
    load_setting_file();
    enforce_startup_once();
}

/// Enforces the cap the first time it is called and does nothing after that.
pub fn enforce_startup_once() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Err(err) = enforce_now() {
        tracing::warn!(target: "regia_platform", error = %err, "user cache startup eviction failed");
    }
}

/// Enforces the current cap on the bound root.
///
/// # Errors
/// The cache tree could not be read. An unbound root is an empty report, not an error.
pub fn enforce_now() -> io::Result<EvictReport> {
    let (root, pins, setting) = {
        let state = lock();
        (state.root.clone(), state.pinned.clone(), state.setting_gib)
    };
    let Some(root) = root else {
        return Ok(EvictReport::empty());
    };
    let (cap, _) = resolve_with_setting(setting);
    evict_to(&root, cap, &pins)
}

/// Updates the modification time of `path` to now, so a later eviction treats it as recent.
///
/// # Errors
/// The file could not be opened or its timestamp could not be set.
pub fn touch(path: &Path) -> io::Result<()> {
    let file = fs::File::options().write(true).open(path)?;
    file.set_modified(SystemTime::now())?;
    Ok(())
}

/// Bytes and file count of regular files under `root` (links are skipped).
///
/// # Errors
/// A directory in the tree could not be read.
pub fn measure(root: &Path) -> io::Result<(u64, u64)> {
    if !root.exists() {
        return Ok((0, 0));
    }
    let mut files = Vec::new();
    collect_files(root, &mut files, 0)?;
    let bytes = files.iter().fold(0_u64, |sum, file| sum.saturating_add(file.len));
    let count = u64::try_from(files.len()).unwrap_or(u64::MAX);
    Ok((bytes, count))
}

/// Evicts unpinned files under `root` until the tree is within `cap` bytes, oldest first.
///
/// Equal modification times break ties by path, in ascending order. Symbolic links and
/// in-flight write temps are not entries. Empty directories under `root` are removed after
/// a deletion. `root` itself is never removed. Pinned paths may be canonical or not.
///
/// # Errors
/// The tree could not be listed before any file was removed.
pub fn evict_to(root: &Path, cap: u64, pinned: &HashSet<PathBuf>) -> io::Result<EvictReport> {
    let _span = tracing::info_span!("cache_cap_evict", cap).entered();
    if !root.exists() {
        return Ok(EvictReport::empty());
    }
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut files = Vec::new();
    collect_files(&root, &mut files, 0)?;
    let before = files.iter().fold(0_u64, |sum, file| sum.saturating_add(file.len));
    let pins = canonical_pins(pinned);
    files.sort_by(|left, right| {
        left.mtime
            .cmp(&right.mtime)
            .then_with(|| left.path.cmp(&right.path))
    });
    let mut removed_bytes = 0_u64;
    let mut removed_count = 0_u64;
    if before > cap {
        for file in &files {
            if before.saturating_sub(removed_bytes) <= cap {
                break;
            }
            if pins.contains(&file.path) {
                continue;
            }
            match fs::remove_file(&file.path) {
                Ok(()) => {
                    removed_bytes = removed_bytes.saturating_add(file.len);
                    removed_count = removed_count.saturating_add(1);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    removed_bytes = removed_bytes.saturating_add(file.len);
                    removed_count = removed_count.saturating_add(1);
                }
                Err(err) => {
                    tracing::warn!(
                        target: "regia_platform",
                        error = %err,
                        path = %file.path.display(),
                        "user cache file was not evicted"
                    );
                }
            }
        }
    }
    let after = before.saturating_sub(removed_bytes);
    if removed_count > 0 {
        prune_empty_dirs(&root);
    }
    if before > cap && removed_count == 0 {
        tracing::warn!(
            target: "regia_platform",
            before,
            cap,
            "user cache is over the cap and no unpinned file could be removed"
        );
    } else if before > cap {
        tracing::info!(
            target: "regia_platform",
            removed_count,
            removed_bytes,
            before,
            after,
            cap,
            "user cache eviction"
        );
    }
    Ok(EvictReport {
        before,
        after,
        removed_bytes,
        removed_count,
    })
}

fn canonical_pins(pinned: &HashSet<PathBuf>) -> HashSet<PathBuf> {
    let mut out = HashSet::with_capacity(pinned.len());
    for path in pinned {
        match fs::canonicalize(path) {
            Ok(canon) => {
                out.insert(canon);
            }
            Err(_) => {
                out.insert(path.clone());
            }
        }
    }
    out
}

fn collect_files(dir: &Path, out: &mut Vec<FileEntry>, depth: u32) -> io::Result<()> {
    if depth >= 64 {
        tracing::warn!(target: "regia_platform", path = %dir.display(), "user cache walk stopped at depth 64");
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if is_link(&meta) {
            continue;
        }
        if meta.is_dir() {
            collect_files(&path, out, depth.saturating_add(1))?;
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        if is_write_temp(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let canon = fs::canonicalize(&path).unwrap_or(path);
        out.push(FileEntry {
            path: canon,
            len: meta.len(),
            mtime,
        });
    }
    Ok(())
}

fn prune_empty_dirs(root: &Path) {
    prune_dir(root, root);
}

fn prune_dir(dir: &Path, root: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_link(&meta) || !meta.is_dir() {
            continue;
        }
        prune_dir(&path, root);
    }
    if dir == root {
        return;
    }
    match fs::remove_dir(dir) {
        Ok(()) => {}
        Err(err)
            if err.kind() == io::ErrorKind::NotFound || err.kind() == io::ErrorKind::DirectoryNotEmpty => {}
        Err(err) => {
            tracing::debug!(
                target: "regia_platform",
                error = %err,
                path = %dir.display(),
                "left a cache directory in place"
            );
        }
    }
}

/// Whether `meta` (from `symlink_metadata`) is a symbolic link, or on Windows any reparse point.
fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// The in-flight name `DirMount::write_atomic` uses (`name.<pid>-<n>.tmp`).
fn is_write_temp(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".tmp") else {
        return false;
    };
    let Some((_, tag)) = stem.rsplit_once('.') else {
        return false;
    };
    let Some((pid, n)) = tag.split_once('-') else {
        return false;
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    digits(pid) && digits(n)
}

/// Clears the bound root, pins, stored setting, and the once-only startup flag.
#[cfg(test)]
pub fn reset_for_test() {
    let mut state = lock();
    state.root = None;
    state.pinned.clear();
    state.setting_gib = 0;
    STARTED.store(false, Ordering::Relaxed);
}

#[cfg(test)]
fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn write_aged(dir: &Path, name: &str, bytes: usize, age: Duration) -> io::Result<PathBuf> {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, vec![0_u8; bytes])?;
        let modified = SystemTime::now()
            .checked_sub(age)
            .ok_or_else(|| io::Error::other("age is after the clock"))?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(modified)?;
        Ok(path)
    }

    fn modified(path: &Path) -> io::Result<SystemTime> {
        fs::metadata(path)?.modified()
    }

    #[test]
    fn cache_over_cap_evicts_oldest() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("cache-cap");
        let oldest = write_aged(dir.path(), "oldest.bin", 100, Duration::from_secs(3600))?;
        let mid = write_aged(dir.path(), "mid.bin", 100, Duration::from_secs(60))?;
        let newest = write_aged(dir.path(), "newest.bin", 100, Duration::from_secs(1))?;
        let report = evict_to(dir.path(), 250, &HashSet::new())?;
        assert_eq!(report.before, 300, "three 100-byte files");
        assert_eq!(report.removed_bytes, 100);
        assert_eq!(report.removed_count, 1);
        assert_eq!(report.after, 200);
        assert!(!oldest.exists(), "the oldest file is the one removed");
        assert!(mid.exists());
        assert!(newest.exists());
        Ok(())
    }

    #[test]
    fn a_pinned_file_stays_and_the_next_oldest_goes() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("cache-cap-pin");
        let oldest = write_aged(dir.path(), "oldest.bin", 100, Duration::from_secs(3600))?;
        let mid = write_aged(dir.path(), "mid.bin", 100, Duration::from_secs(60))?;
        let newest = write_aged(dir.path(), "newest.bin", 100, Duration::from_secs(1))?;
        let mut pinned = HashSet::new();
        pinned.insert(oldest.clone());
        let report = evict_to(dir.path(), 250, &pinned)?;
        assert_eq!(report.removed_count, 1);
        assert_eq!(report.after, 200);
        assert!(oldest.exists(), "a pin keeps the oldest file");
        assert!(!mid.exists(), "the next oldest unpinned file is removed");
        assert!(newest.exists());
        Ok(())
    }

    #[test]
    fn under_the_cap_nothing_is_touched() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("cache-cap-under");
        let file = write_aged(dir.path(), "keep.bin", 100, Duration::from_secs(30))?;
        let empty = dir.path().join("empty");
        fs::create_dir(&empty)?;
        let stamp = modified(&file)?;
        let report = evict_to(dir.path(), 1000, &HashSet::new())?;
        assert_eq!(report.removed_count, 0);
        assert_eq!(report.before, 100);
        assert_eq!(report.after, 100);
        assert_eq!(modified(&file)?, stamp);
        assert!(empty.exists(), "an under-cap pass does not prune directories");
        Ok(())
    }

    #[test]
    fn empty_directories_go_and_the_root_stays() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("cache-cap-dirs");
        let nested = write_aged(dir.path(), "a/b/old.bin", 80, Duration::from_secs(10))?;
        let report = evict_to(dir.path(), 0, &HashSet::new())?;
        assert_eq!(report.removed_count, 1);
        assert!(!nested.exists());
        assert!(!dir.path().join("a").exists());
        assert!(dir.path().exists(), "the cache root is not removed");
        Ok(())
    }

    #[test]
    fn equal_mtimes_evict_the_earlier_path() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("cache-cap-tie");
        let earlier = write_aged(dir.path(), "a.bin", 100, Duration::from_secs(100))?;
        let later = write_aged(dir.path(), "b.bin", 100, Duration::from_secs(100))?;
        let stamp = modified(&earlier)?;
        fs::File::options()
            .write(true)
            .open(&later)?
            .set_modified(stamp)?;
        let report = evict_to(dir.path(), 100, &HashSet::new())?;
        assert_eq!(report.removed_count, 1);
        assert!(!earlier.exists());
        assert!(later.exists());
        Ok(())
    }

    #[test]
    fn touch_keeps_a_formerly_old_file() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("cache-cap-touch");
        let oldest = write_aged(dir.path(), "oldest.bin", 100, Duration::from_secs(3600))?;
        let mid = write_aged(dir.path(), "mid.bin", 100, Duration::from_secs(60))?;
        let _newest = write_aged(dir.path(), "newest.bin", 100, Duration::from_secs(1))?;
        touch(&oldest)?;
        let report = evict_to(dir.path(), 250, &HashSet::new())?;
        assert_eq!(report.removed_count, 1);
        assert!(oldest.exists());
        assert!(!mid.exists());
        Ok(())
    }

    #[test]
    fn all_pinned_files_stay_over_the_cap() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("cache-cap-all-pinned");
        let oldest = write_aged(dir.path(), "oldest.bin", 100, Duration::from_secs(3600))?;
        let mid = write_aged(dir.path(), "mid.bin", 100, Duration::from_secs(60))?;
        let mut pinned = HashSet::new();
        pinned.insert(fs::canonicalize(&oldest)?);
        pinned.insert(fs::canonicalize(&mid)?);
        let report = evict_to(dir.path(), 50, &pinned)?;
        assert_eq!(report.removed_count, 0);
        assert_eq!(report.after, 200);
        assert!(report.after > 50);
        assert!(oldest.exists());
        assert!(mid.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed_or_deleted() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("cache-cap-link");
        let outside = regia_test_utils::TempDir::new("cache-cap-outside");
        let secret = outside.path().join("secret.bin");
        fs::write(&secret, vec![1_u8; 10_000])?;
        std::os::unix::fs::symlink(&secret, dir.path().join("link"))?;
        let inside = write_aged(dir.path(), "inside.bin", 100, Duration::from_secs(30))?;
        let report = evict_to(dir.path(), 50, &HashSet::new())?;
        assert_eq!(report.before, 100, "the link target is not part of the cache");
        assert_eq!(report.removed_count, 1);
        assert!(!inside.exists());
        assert!(secret.exists());
        assert_eq!(fs::metadata(&secret)?.len(), 10_000);
        assert!(dir.path().join("link").exists());
        Ok(())
    }

    #[test]
    fn cap_resolution_prefers_bytes_then_gib_then_setting_then_default() {
        assert_eq!(
            cap_bytes_from(Some("100"), Some("2"), 4),
            (100, CapSource::EnvBytes)
        );
        assert_eq!(
            cap_bytes_from(Some("0"), Some("2"), 4),
            (2 * GIB, CapSource::EnvGib)
        );
        assert_eq!(
            cap_bytes_from(Some("nope"), Some("  "), 3),
            (3 * GIB, CapSource::Setting)
        );
        assert_eq!(
            cap_bytes_from(None, None, 0),
            (DEFAULT_CAP_BYTES, CapSource::Default)
        );
        assert_eq!(cap_bytes_from(Some(" 40 "), None, 9), (40, CapSource::EnvBytes));
        assert_eq!(CapSource::EnvBytes.as_str(), "env_bytes");
        assert_eq!(CapSource::Default.as_str(), "default");
    }

    #[test]
    fn the_setting_file_round_trips_and_ignores_garbage() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("cache-cap-setting");
        let path = dir.path().join("nested").join(SETTING_FILE_NAME);
        write_setting_file(&path, 12)?;
        assert_eq!(read_setting_gib(&path)?, Some(12));
        assert_eq!(fs::read_to_string(&path)?, "cap_gib=12\n");
        fs::write(&path, "# note\n\nbogus\ncap_gib=0\ncap_gib=no\n")?;
        assert_eq!(read_setting_gib(&path)?, Some(0));
        fs::write(&path, "not a setting\n")?;
        assert_eq!(read_setting_gib(&path)?, None);
        let missing = dir.path().join("missing.txt");
        assert_eq!(read_setting_gib(&missing)?, None);
        Ok(())
    }

    #[test]
    fn a_mounted_root_pins_a_write_and_startup_runs_once() -> io::Result<()> {
        let _guard = test_lock();
        reset_for_test();
        let dir = regia_test_utils::TempDir::new("cache-cap-mount");
        let old = write_aged(dir.path(), "old.bin", 100, Duration::from_secs(3600))?;
        on_cache_mounted(dir.path());
        let bound = bound_root().ok_or_else(|| io::Error::other("root was not bound"))?;
        assert_eq!(bound, fs::canonicalize(dir.path())?);
        assert!(old.exists(), "the default cap does not remove a 100-byte file");
        let fresh = dir.path().join("fresh.bin");
        fs::write(&fresh, vec![2_u8; 40])?;
        note_written(&fresh);
        assert_eq!(pinned_count(), 1);
        let mut only = HashSet::new();
        only.insert(fresh.clone());
        let report = evict_to(dir.path(), 50, &only)?;
        assert!(fresh.exists());
        assert!(!old.exists());
        assert_eq!(report.removed_count, 1);
        enforce_startup_once();
        enforce_startup_once();
        reset_for_test();
        Ok(())
    }
}
