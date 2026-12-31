// SPDX-License-Identifier: MPL-2.0
//! Bringing the catalog up to date with the watched folders.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;
use regia_core::project_path::{self, ProjectPathError};
use regia_core::regular_file;

use super::{ASSETS, Media, MediaCatalog, MediaCatalogError, file_name, is_media, is_under};
use crate::redirects::Redirects;

/// Bytes read between two looks at the stop flag.
const HASH_CHUNK: usize = 1024 * 1024;

/// A file changed this recently is read again next time: a second write inside the file system's time
/// step would leave its time and size as they are.
const SETTLED: Duration = Duration::from_secs(2);

/// A path a scan did not record because it fails the path rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedMedia {
    /// The path (characters that are not Unicode are replaced).
    pub path: String,
    /// A [`ProjectPathError::code`], or `path_not_unicode`.
    pub reason: &'static str,
}

/// Media whose move the redirect table already knew.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedMedia {
    /// The old path.
    pub from: String,
    /// Where the file is.
    pub to: String,
}

/// What a scan changed. Paths are sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    /// Media files found.
    pub files: usize,
    /// Files whose bytes were read; the others had the size and time of an earlier scan.
    pub hashed: usize,
    /// Files that are new in the catalog.
    pub added: Vec<String>,
    /// Files whose content is different.
    pub changed: Vec<String>,
    /// Files that are gone since the last scan.
    pub missing: Vec<String>,
    /// Files that were missing and are back at their path.
    pub returned: Vec<String>,
    /// Entries that followed a move made in the editor.
    pub moved: Vec<MovedMedia>,
    /// Files and folders the path rules refuse.
    pub refused: Vec<RefusedMedia>,
    /// Files and folders that did not read; their entries are as they were.
    pub unreadable: Vec<String>,
}

impl ScanReport {
    /// Whether the scan changed what the catalog says.
    #[must_use]
    pub fn is_unchanged(&self) -> bool {
        self.added.is_empty()
            && self.changed.is_empty()
            && self.missing.is_empty()
            && self.returned.is_empty()
            && self.moved.is_empty()
    }
}

/// Content keys of files read in this process, by full path, with the size and time they had.
type Stamps = BTreeMap<PathBuf, (u64, SystemTime, blake3::Hash)>;

/// Projects this process scanned: the stamps, or `None` while a scan or relink holds them.
static PROJECTS: Mutex<BTreeMap<PathBuf, Option<Stamps>>> = Mutex::new(BTreeMap::new());

/// The right to change one project's catalog; at most one exists per project and process.
pub(super) struct ProjectLock {
    root: PathBuf,
    stamps: Stamps,
}

impl ProjectLock {
    /// Takes the lock, or answers [`MediaCatalogError::Busy`] at once.
    pub(super) fn take(project_root: &Path) -> Result<Self, MediaCatalogError> {
        let root = project_root
            .canonicalize()
            .unwrap_or_else(|_| project_root.to_path_buf());
        let stamps = PROJECTS
            .lock()
            .entry(root.clone())
            .or_insert_with(|| Some(Stamps::new()))
            .take()
            .ok_or(MediaCatalogError::Busy)?;
        Ok(Self { root, stamps })
    }
}

impl Drop for ProjectLock {
    fn drop(&mut self) {
        let stamps = std::mem::take(&mut self.stamps);
        PROJECTS
            .lock()
            .insert(std::mem::take(&mut self.root), Some(stamps));
    }
}

/// Scans the project's watched folders and saves the catalog when something changed. `folders`
/// replaces the watched folders first; a project with no catalog and no `folders` starts with
/// `assets`.
///
/// # Errors
/// The catalog does not load or save, a folder fails the path rules, or another scan is running
/// ([`MediaCatalogError::Busy`]). On an error the file is as it was.
pub fn scan_project(
    project_root: &Path,
    folders: Option<&[String]>,
) -> Result<(MediaCatalog, ScanReport), MediaCatalogError> {
    scan_project_until(project_root, folders, &AtomicBool::new(false))
}

/// [`scan_project`] that gives up when `stop` is set. The flag is looked at between files and
/// between blocks of a large file.
///
/// # Errors
/// As [`scan_project`], and [`MediaCatalogError::Stopped`].
pub fn scan_project_until(
    project_root: &Path,
    folders: Option<&[String]>,
    stop: &AtomicBool,
) -> Result<(MediaCatalog, ScanReport), MediaCatalogError> {
    let mut lock = ProjectLock::take(project_root)?;
    let before = MediaCatalog::load(project_root)?;
    let mut catalog = before.clone();
    match folders {
        Some(folders) => catalog.set_folders(folders)?,
        None if !MediaCatalog::path_in(project_root).exists() => catalog.set_folders(&[ASSETS])?,
        None => {}
    }
    let report = catalog.scan(project_root, &mut lock, stop)?;
    if catalog != before {
        catalog.save(project_root)?;
    }
    Ok((catalog, report))
}

/// The files and folders one walk found.
#[derive(Default)]
struct Walk {
    /// Catalog path to the file to open.
    files: BTreeMap<String, PathBuf>,
    /// Paths that did not read: entries at or under them keep their state.
    unreadable: BTreeSet<String>,
    refused: BTreeMap<String, &'static str>,
}

impl Walk {
    fn folder(&mut self, project_root: &Path, folder: &str) {
        let start = match project_path::resolve_read(project_root, folder) {
            Ok(path) if path.is_dir() => path,
            Ok(_) => return,
            Err(ProjectPathError::Io(_)) => {
                let gone = project_root
                    .join(folder)
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == ErrorKind::NotFound);
                if !gone {
                    self.unreadable.insert(folder.to_string());
                }
                return;
            }
            Err(e) => {
                self.refused.insert(folder.to_string(), e.code());
                return;
            }
        };
        let mut stack = vec![(start, folder.to_string())];
        while let Some((dir, rel)) = stack.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(_) => {
                    self.unreadable.insert(rel);
                    continue;
                }
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    self.unreadable.insert(rel.clone());
                    continue;
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    let shown = format!("{rel}/{}", name.to_string_lossy());
                    self.refused.insert(shown, "path_not_unicode");
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let path = format!("{rel}/{name}");
                let Ok(kind) = entry.file_type() else {
                    self.unreadable.insert(path);
                    continue;
                };
                if !kind.is_dir() && !is_media(Path::new(name)) {
                    continue;
                }
                if let Err(e) = project_path::check_relative(&path) {
                    self.refused.insert(path, e.code());
                } else if kind.is_dir() {
                    stack.push((entry.path(), path));
                } else if kind.is_file() {
                    self.files.insert(path, entry.path());
                } else if kind.is_symlink() {
                    self.link(project_root, path);
                }
            }
        }
    }

    /// A link counts as the file it leads to when that is inside the project. A link to a folder is not
    /// followed: it could lead back up into a cycle.
    fn link(&mut self, project_root: &Path, path: String) {
        match project_path::resolve_read(project_root, &path) {
            Ok(target) if target.is_file() => {
                self.files.insert(path, target);
            }
            Ok(_) | Err(ProjectPathError::Io(_)) => {}
            Err(e) => {
                self.refused.insert(path, e.code());
            }
        }
    }

    fn kept(&self, path: &str) -> bool {
        self.unreadable.iter().any(|p| is_under(path, p))
    }
}

/// The content key and size of `file`, from its stamp when size and time are the same.
fn content_key(
    file: &Path,
    stamps: &Stamps,
    stop: &AtomicBool,
) -> std::io::Result<(blake3::Hash, u64, Option<SystemTime>, bool)> {
    let mut open = regular_file::open(file)?;
    let meta = open.metadata()?;
    let modified = meta.modified().ok();
    if let Some((size, time, key)) = stamps.get(file)
        && *size == meta.len()
        && Some(*time) == modified
    {
        return Ok((*key, *size, modified, false));
    }
    let mut hasher = blake3::Hasher::new();
    let mut block = vec![0u8; HASH_CHUNK];
    let mut size = 0u64;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(ErrorKind::Interrupted.into());
        }
        let n = match open.read(&mut block) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&block[..n]);
        size += n as u64;
    }
    // Only a file that has been still for a while, and was not written during the read, is trusted by
    // its stamp later.
    let settled = modified.filter(|time| {
        size == meta.len()
            && SystemTime::now()
                .duration_since(*time)
                .is_ok_and(|age| age >= SETTLED)
    });
    Ok((hasher.finalize(), size, settled, true))
}

impl MediaCatalog {
    /// Compares the catalog with the disk and updates it (in memory).
    #[tracing::instrument(skip_all, name = "media_catalog_scan")]
    pub(super) fn scan(
        &mut self,
        project_root: &Path,
        lock: &mut ProjectLock,
        stop: &AtomicBool,
    ) -> Result<ScanReport, MediaCatalogError> {
        let mut walk = Walk::default();
        for folder in &self.folders {
            walk.folder(project_root, folder);
        }
        let mut report = ScanReport::default();
        let mut stamps = Stamps::new();
        let mut present: BTreeMap<String, (blake3::Hash, u64)> = BTreeMap::new();
        for (path, file) in std::mem::take(&mut walk.files) {
            if stop.load(Ordering::Relaxed) {
                return Err(MediaCatalogError::Stopped);
            }
            match content_key(&file, &lock.stamps, stop) {
                Ok((key, size, settled, read)) => {
                    report.hashed += usize::from(read);
                    if let Some(time) = settled {
                        stamps.insert(file, (size, time, key));
                    }
                    present.insert(path, (key, size));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => return Err(MediaCatalogError::Stopped),
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_) => {
                    walk.unreadable.insert(path);
                }
            }
        }
        lock.stamps = stamps;
        report.files = present.len();
        self.apply(project_root, &present, &walk, &mut report);
        report.refused = walk
            .refused
            .into_iter()
            .map(|(path, reason)| RefusedMedia { path, reason })
            .collect();
        report.unreadable = walk.unreadable.into_iter().collect();
        Ok(report)
    }

    fn apply(
        &mut self,
        project_root: &Path,
        present: &BTreeMap<String, (blake3::Hash, u64)>,
        walk: &Walk,
        report: &mut ScanReport,
    ) {
        // A table that does not load only means that no editor move is known here.
        let redirects = Redirects::load(project_root).unwrap_or_default();
        let before = std::mem::take(&mut self.media);
        let mut arrived_by_move = BTreeSet::new();
        for (path, old) in &before {
            if present.contains_key(path) {
                continue;
            }
            if walk.kept(path) {
                self.media.insert(path.clone(), old.clone());
                continue;
            }
            if let Some(to) = redirects.get(path).map(|r| &r.to)
                && present.contains_key(to)
            {
                arrived_by_move.insert(to.clone());
                report.moved.push(MovedMedia {
                    from: path.clone(),
                    to: to.clone(),
                });
                continue;
            }
            if !old.missing {
                report.missing.push(path.clone());
            }
            self.media.insert(
                path.clone(),
                Media {
                    missing: true,
                    after_loss: false,
                    ..old.clone()
                },
            );
        }
        let lost: BTreeSet<(String, u64)> = self
            .missing()
            .map(|(path, media)| (file_name(path).to_string(), media.size))
            .collect();
        for (path, (key, size)) in present {
            let could_replace = lost.contains(&(file_name(path).to_string(), *size));
            let after_loss = match before.get(path) {
                Some(old) => {
                    if old.missing {
                        report.returned.push(path.clone());
                    }
                    if old.key != *key {
                        report.changed.push(path.clone());
                    }
                    old.after_loss && could_replace
                }
                None if arrived_by_move.contains(path) => false,
                None => {
                    report.added.push(path.clone());
                    could_replace
                }
            };
            self.media.insert(
                path.clone(),
                Media {
                    key: *key,
                    size: *size,
                    missing: false,
                    after_loss,
                },
            );
        }
    }
}
