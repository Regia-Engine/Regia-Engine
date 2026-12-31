// SPDX-License-Identifier: MPL-2.0
//! Finding missing media among the present files, and pointing its old path there.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use regia_core::project_path;

use super::scan::{ProjectLock, ScanReport};
use super::{MediaCatalog, MediaCatalogError, file_name, media_path};
use crate::project_ops::{FixedRedirectReference, rewrite_moved_paths};
use crate::redirects::Redirects;
use crate::{AssetId, MetaSidecar, meta_path_for};

/// Why a file was taken for a missing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchBy {
    /// The same bytes.
    ContentKey,
    /// Other bytes, but the same file name and size, and the file turned up after the loss.
    NameAndSize,
    /// The caller named the file.
    Chosen,
}

impl MatchBy {
    /// The lowercase name the agent protocol uses.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ContentKey => "content_key",
            Self::NameAndSize => "name_and_size",
            Self::Chosen => "chosen",
        }
    }
}

/// A present file that may be a missing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaMatch {
    /// The present file (`assets/…`).
    pub path: String,
    /// What speaks for it.
    pub by: MatchBy,
}

/// What became of the missing file's `.meta` sidecar, which holds the asset id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarOutcome {
    /// It was left at the old path and is now beside the new file: the asset keeps its id.
    Moved,
    /// The new file has a sidecar and none was left at the old path (the two were moved together).
    AtTarget,
    /// Both paths have one. Neither was touched; references by the old id do not reach the new file.
    Both,
    /// Neither path has one.
    Absent,
}

impl SidecarOutcome {
    /// The lowercase name the agent protocol uses.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Moved => "moved",
            Self::AtTarget => "at_target",
            Self::Both => "both",
            Self::Absent => "absent",
        }
    }
}

/// One missing file that was found again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelinkedMedia {
    /// The missing path.
    pub from: String,
    /// The file it leads to now.
    pub to: String,
    /// Why that file was taken.
    pub by: MatchBy,
    /// What became of the `.meta` sidecar (for a dry run, what would).
    pub sidecar: SidecarOutcome,
}

/// A missing file with several possible matches; the caller has to choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbiguousMedia {
    /// The missing path.
    pub path: String,
    /// The files that match equally well.
    pub candidates: Vec<MediaMatch>,
}

/// What [`relink_project`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelinkReport {
    /// The scan the relink began with.
    pub scan: ScanReport,
    /// Media that was found, sorted by old path.
    pub relinked: Vec<RelinkedMedia>,
    /// Media left alone because more than one file matches.
    pub ambiguous: Vec<AmbiguousMedia>,
    /// Media no file matches.
    pub unmatched: Vec<String>,
    /// Project files whose references were rewritten (empty for a dry run).
    pub rewritten: Vec<FixedRedirectReference>,
}

/// What to relink.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelinkRequest {
    /// Only this missing file; every missing file when `None`.
    pub path: Option<String>,
    /// The file to relink `path` to, in place of a search. Needs `path`.
    pub to: Option<String>,
    /// Report without writing anything, the scan's result included.
    pub dry_run: bool,
}

/// How the search for one missing file ended.
enum Search {
    Found(MediaMatch),
    Several(Vec<MediaMatch>),
    Nothing,
}

impl MediaCatalog {
    /// Searches every missing file. See the module docs of [`crate::media_catalog`] for the rules.
    fn search(&self) -> BTreeMap<&str, Search> {
        let mut by_key: BTreeMap<[u8; 32], Vec<&str>> = BTreeMap::new();
        let mut by_name: BTreeMap<(&str, u64), Vec<&str>> = BTreeMap::new();
        for (path, media) in self.iter().filter(|(_, media)| !media.missing) {
            by_key.entry(*media.key.as_bytes()).or_default().push(path);
            if media.after_loss {
                by_name
                    .entry((file_name(path), media.size))
                    .or_default()
                    .push(path);
            }
        }
        let matches = |paths: &[&str], by: MatchBy| -> Vec<MediaMatch> {
            paths
                .iter()
                .map(|path| MediaMatch {
                    path: (*path).to_string(),
                    by,
                })
                .collect()
        };
        let mut out = BTreeMap::new();
        let mut claims: BTreeMap<&str, usize> = BTreeMap::new();
        let mut weak: Vec<(&str, &[&str])> = Vec::new();
        for (path, media) in self.missing() {
            // Every empty file has the same key and size, which says nothing.
            if media.size == 0 {
                out.insert(path, Search::Nothing);
                continue;
            }
            if let Some(same) = by_key.get(media.key.as_bytes()) {
                let named: Vec<&str> = same
                    .iter()
                    .copied()
                    .filter(|other| file_name(other) == file_name(path))
                    .collect();
                let best = if named.is_empty() { same } else { &named };
                let mut found = matches(best, MatchBy::ContentKey);
                let search = if found.len() == 1 {
                    *claims.entry(best[0]).or_default() += 1;
                    Search::Found(found.remove(0))
                } else {
                    Search::Several(found)
                };
                out.insert(path, search);
                continue;
            }
            match by_name.get(&(file_name(path), media.size)) {
                Some(files) => {
                    for file in files {
                        *claims.entry(*file).or_default() += 1;
                    }
                    weak.push((path, files.as_slice()));
                }
                None => {
                    out.insert(path, Search::Nothing);
                }
            }
        }
        for (path, files) in weak {
            let mut found = matches(files, MatchBy::NameAndSize);
            let alone = files.len() == 1 && claims.get(files[0]) == Some(&1);
            let search = if alone {
                Search::Found(found.remove(0))
            } else {
                Search::Several(found)
            };
            out.insert(path, search);
        }
        out
    }

    /// The present files that may be each missing one, by missing path; empty where nothing matches. One
    /// match is what [`relink_project`] would take, unless two missing files share it.
    #[must_use]
    pub fn matches(&self) -> BTreeMap<String, Vec<MediaMatch>> {
        self.search()
            .into_iter()
            .map(|(path, search)| {
                let found = match search {
                    Search::Found(found) => vec![found],
                    Search::Several(found) => found,
                    Search::Nothing => Vec::new(),
                };
                (path.to_string(), found)
            })
            .collect()
    }

    /// The catalog path of a missing entry named by a caller.
    fn missing_path(&self, path: &str) -> Result<String, MediaCatalogError> {
        let path = media_path(path)?;
        match self.get(&path) {
            None => Err(MediaCatalogError::Unknown { path }),
            Some(media) if !media.missing => Err(MediaCatalogError::NotMissing { path }),
            Some(_) => Ok(path),
        }
    }
}

/// Moves of sidecars and what each would be, decided before anything is written.
struct SidecarPlan {
    from: PathBuf,
    to: PathBuf,
    outcome: SidecarOutcome,
}

fn plan_sidecar(
    project_root: &Path,
    from: &str,
    to: &str,
    taken: &mut BTreeSet<PathBuf>,
) -> Result<SidecarPlan, MediaCatalogError> {
    let sidecar = |path: &str| {
        project_path::resolve_write(project_root, path)
            .map(|file| meta_path_for(&file))
            .and_then(|meta| project_path::check_under_root(project_root, &meta).map(|()| meta))
            .map_err(|reason| MediaCatalogError::Path {
                path: path.to_string(),
                reason,
            })
    };
    let (from, to) = (sidecar(from)?, sidecar(to)?);
    let left = from.symlink_metadata().is_ok_and(|meta| meta.is_file());
    let at_target = to.symlink_metadata().is_ok() || taken.contains(&to);
    let outcome = match (left, at_target) {
        (true, false) => {
            taken.insert(to.clone());
            SidecarOutcome::Moved
        }
        (true, true) => SidecarOutcome::Both,
        (false, true) => SidecarOutcome::AtTarget,
        (false, false) => SidecarOutcome::Absent,
    };
    Ok(SidecarPlan { from, to, outcome })
}

fn id_beside(sidecar: &Path) -> AssetId {
    regia_core::regular_file::read(sidecar)
        .ok()
        .and_then(|bytes| MetaSidecar::from_ron(&bytes).ok())
        .map_or(AssetId::NIL, |meta| meta.id)
}

/// Scans the project, then finds its missing media again: by content key first, then by name and
/// size. For each file found, a `.meta` left at the old path moves beside the new file, the
/// redirect table leads the old path to it, and the references in the project's own files are
/// rewritten. Missing media with no match, or with several, is reported and stays missing.
///
/// # Errors
/// The scan fails ([`super::scan_project`]), the request names a path that is not missing or a file
/// that is not present, the redirect table does not load, or a write fails. When the sidecars or
/// the redirect table cannot be written, the sidecars are moved back. A failure after that leaves
/// the redirects in place, so the old paths already load; the next scan completes the catalog and
/// `regia assets fix-redirects` the references.
pub fn relink_project(
    project_root: &Path,
    request: &RelinkRequest,
) -> Result<(MediaCatalog, RelinkReport), MediaCatalogError> {
    let mut lock = ProjectLock::take(project_root)?;
    let before = MediaCatalog::load(project_root)?;
    let mut catalog = before.clone();
    let scan = catalog.scan(project_root, &mut lock, &AtomicBool::new(false))?;
    let mut report = RelinkReport {
        scan,
        ..RelinkReport::default()
    };
    let only = request
        .path
        .as_deref()
        .map(|path| catalog.missing_path(path))
        .transpose()?;
    let mut found: Vec<(String, MediaMatch)> = Vec::new();
    match (&only, &request.to) {
        (Some(path), Some(to)) => {
            let to = media_path(to)?;
            if catalog.get(&to).is_none_or(|media| media.missing) {
                return Err(MediaCatalogError::Target { path: to });
            }
            let by = MatchBy::Chosen;
            found.push((path.clone(), MediaMatch { path: to, by }));
        }
        (None, Some(to)) => {
            return Err(MediaCatalogError::Target { path: to.clone() });
        }
        (_, None) => {
            for (path, search) in catalog.search() {
                if only.as_deref().is_some_and(|only| only != path) {
                    continue;
                }
                let path = path.to_string();
                match search {
                    Search::Found(to) => found.push((path, to)),
                    Search::Several(candidates) => {
                        report.ambiguous.push(AmbiguousMedia { path, candidates });
                    }
                    Search::Nothing => report.unmatched.push(path),
                }
            }
        }
    }

    let mut redirects = Redirects::load(project_root).map_err(MediaCatalogError::Redirects)?;
    let mut taken = BTreeSet::new();
    let mut plans = Vec::new();
    for (from, to) in &found {
        let plan = plan_sidecar(project_root, from, &to.path, &mut taken)?;
        report.relinked.push(RelinkedMedia {
            from: from.clone(),
            to: to.path.clone(),
            by: to.by,
            sidecar: plan.outcome,
        });
        plans.push(plan);
    }
    if request.dry_run {
        return Ok((before, report));
    }
    if !found.is_empty() {
        apply(
            project_root,
            &mut catalog,
            &mut redirects,
            &report.relinked,
            &plans,
        )?;
    }
    if catalog != before {
        catalog.save(project_root)?;
    }
    if !found.is_empty() {
        let moves: Vec<(String, String)> = found
            .iter()
            .map(|(from, to)| (from.clone(), to.path.clone()))
            .collect();
        report.rewritten =
            rewrite_moved_paths(project_root, &moves, false).map_err(|e| MediaCatalogError::Write {
                path: "assets/".to_string(),
                message: format!(
                    "{e}; the media is relinked, `regia assets fix-redirects` completes the references"
                ),
            })?;
    }
    Ok((catalog, report))
}

/// Moves the sidecars and saves the redirects (both or neither), then updates `catalog` in memory.
fn apply(
    project_root: &Path,
    catalog: &mut MediaCatalog,
    redirects: &mut Redirects,
    relinked: &[RelinkedMedia],
    plans: &[SidecarPlan],
) -> Result<(), MediaCatalogError> {
    let mut moved: Vec<&SidecarPlan> = Vec::new();
    let undo = |moved: &[&SidecarPlan], path: &Path, error: String| {
        let mut message = error;
        for plan in moved {
            if let Err(e) = std::fs::rename(&plan.to, &plan.from) {
                message.push_str(&format!("; {} did not move back: {e}", plan.to.display()));
            }
        }
        MediaCatalogError::Write {
            path: path.display().to_string(),
            message,
        }
    };
    for plan in plans.iter().filter(|plan| plan.outcome == SidecarOutcome::Moved) {
        if let Err(e) = std::fs::rename(&plan.from, &plan.to) {
            return Err(undo(&moved, &plan.to, e.to_string()));
        }
        moved.push(plan);
    }
    for (media, plan) in relinked.iter().zip(plans) {
        redirects.record_move(&media.from, &media.to, id_beside(&plan.to));
    }
    if let Err(e) = redirects.save(project_root) {
        return Err(undo(&moved, &Redirects::path_in(project_root), e.to_string()));
    }
    for media in relinked {
        catalog.media.remove(&media.from);
        if let Some(target) = catalog.media.get_mut(&media.to) {
            target.after_loss = false;
        }
    }
    Ok(())
}

/// Drops one missing file from the catalog: it was deleted on purpose. Returns the catalog as saved.
///
/// # Errors
/// The path is not listed or not missing, another scan is running, or the catalog does not load or
/// save.
pub fn forget_media(project_root: &Path, path: &str) -> Result<MediaCatalog, MediaCatalogError> {
    let _lock = ProjectLock::take(project_root)?;
    let mut catalog = MediaCatalog::load(project_root)?;
    let path = catalog.missing_path(path)?;
    catalog.media.remove(&path);
    catalog.save(project_root)?;
    Ok(catalog)
}
