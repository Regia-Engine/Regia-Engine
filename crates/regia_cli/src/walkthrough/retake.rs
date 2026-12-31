// SPDX-License-Identifier: MPL-2.0
//! The project as it is before a step, kept by a `--record` run so that `--retake STEP` films one
//! step again without the ones before it (ADR-16955).
//!
//! A state is the tutorial's folders on disk. What only a running editor knows is not in it, so a
//! state is kept only where nothing is unsaved, and [`States::find`] passes over one whose later
//! steps would miss something: an entity id kept before it, or an undo that reaches back over it.
//! The steps between the state and the wanted one run again, with their checks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use regia_agent::tutorial::page::TutorialPage;
use regia_agent::tutorial::{TutorialStep, agent_steps};
use serde::{Deserialize, Serialize};

use super::record::TAKE_FOLDER;
use super::release::ReleaseId;

/// Version of `state.json`. A state of another version is not used.
const SCHEMA: u32 = 1;
const STATE_FILE: &str = "state.json";
/// The folders of a run a state holds.
const PARTS: [&str; 2] = ["home", "projects"];
/// Marks a folder that a build tool makes again.
const CACHE_TAG: &str = "CACHEDIR.TAG";
/// Calls that only change the open level, which `editor.save_level` writes.
const LEVEL_EDITS: &[&str] = &[
    "editor.spawn",
    "editor.add_component",
    "editor.set_property",
    "editor.set_transform",
    "editor.undo",
    "editor.redo",
];

/// Whether `editor.save_level` writes everything `method` changes.
pub fn is_level_edit(method: &str) -> bool {
    LEVEL_EDITS.contains(&method)
}

/// `state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StateFile {
    schema: u32,
    /// What the steps before the state do, and the release that ran them.
    key: String,
    /// The folder commands run in, relative to the projects folder, with `/` between names.
    folder: String,
    vars: BTreeMap<String, String>,
}

/// Where a retake starts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Start {
    /// The first step to run.
    pub index: usize,
    /// The folder commands run in, relative to the projects folder; empty for that folder itself.
    pub folder: String,
    /// The values the steps before it kept.
    pub vars: BTreeMap<String, String>,
    /// The state's folder; `None` to start with empty folders.
    state: Option<PathBuf>,
}

/// The states of one tutorial.
#[derive(Debug, Clone)]
pub struct States {
    folder: PathBuf,
    /// The step ids and, for each, the key of a state before it.
    steps: Vec<(String, String)>,
    home: PathBuf,
    projects: PathBuf,
}

impl States {
    /// The states of `page` in `folder`, for a run whose folders are `home` and `projects`.
    ///
    /// # Errors
    ///
    /// `projects` cannot be resolved.
    pub fn new(
        folder: &Path,
        page: &TutorialPage,
        release: &ReleaseId,
        home: &Path,
        projects: &Path,
    ) -> Result<Self> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(format!("{}\n{:?}\n", release.version, release.commit).as_bytes());
        let mut steps = Vec::with_capacity(page.steps.len());
        for step in &page.steps {
            steps.push((step.id.clone(), hasher.finalize().to_hex().to_string()));
            for action in &step.actions {
                hasher.update(what_it_does(action).as_bytes());
                hasher.update(b"\n");
            }
        }
        Ok(Self {
            folder: folder.to_path_buf(),
            steps,
            home: home.to_path_buf(),
            projects: std::fs::canonicalize(projects)
                .with_context(|| format!("resolving {}", projects.display()))?,
        })
    }

    /// Deletes the states of an earlier run.
    ///
    /// # Errors
    ///
    /// They cannot be deleted.
    pub fn clear(&self) -> Result<()> {
        match std::fs::remove_dir_all(&self.folder) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("deleting {}", self.folder.display()))
            }
            _ => Ok(()),
        }
    }

    /// Keeps the run's folders as they are before step number `index`.
    ///
    /// # Errors
    ///
    /// A folder cannot be copied.
    pub fn save(&self, index: usize, cwd: &Path, vars: &BTreeMap<String, String>) -> Result<()> {
        let Some((id, key)) = self.steps.get(index) else {
            bail!("no step number {index}");
        };
        let inside = cwd
            .strip_prefix(&self.projects)
            .with_context(|| format!("{} is outside the projects folder", cwd.display()))?;
        let names: Vec<_> = inside.iter().map(|n| n.to_string_lossy()).collect();
        let folder = self.folder.join(id);
        if folder.exists() {
            std::fs::remove_dir_all(&folder).with_context(|| format!("deleting {}", folder.display()))?;
        }
        for (part, from) in PARTS.iter().zip([&self.home, &self.projects]) {
            copy_tree(from, &folder.join(part)).with_context(|| format!("copying {}", from.display()))?;
        }
        let state = StateFile {
            schema: SCHEMA,
            key: key.clone(),
            folder: names.join("/"),
            vars: vars.clone(),
        };
        // Written last: a copy that was interrupted has no state file and is not used.
        let path = folder.join(STATE_FILE);
        std::fs::write(&path, serde_json::to_string_pretty(&state)? + "\n")
            .with_context(|| format!("writing {}", path.display()))
    }

    /// The latest usable start for filming step number `target` of `page`. The empty folders before
    /// the first step can always be used.
    #[must_use]
    pub fn find(&self, page: &TutorialPage, target: usize) -> Start {
        (1..=target)
            .rev()
            .find_map(|index| self.usable(page, index, target))
            .unwrap_or_default()
    }

    fn usable(&self, page: &TutorialPage, index: usize, target: usize) -> Option<Start> {
        let (id, key) = self.steps.get(index)?;
        let state = self.folder.join(id);
        let text = std::fs::read_to_string(state.join(STATE_FILE)).ok()?;
        let file: StateFile = serde_json::from_str(&text).ok()?;
        if file.schema != SCHEMA || file.key != *key || looks_back(page, index, target, &file.vars) {
            return None;
        }
        Some(Start {
            index,
            folder: file.folder,
            vars: file.vars,
            state: Some(state),
        })
    }

    /// Puts the folders of `start` into this run's.
    ///
    /// # Errors
    ///
    /// A folder cannot be copied.
    pub fn restore(&self, start: &Start) -> Result<()> {
        let Some(state) = &start.state else {
            return Ok(());
        };
        for (part, to) in PARTS.iter().zip([&self.home, &self.projects]) {
            let from = state.join(part);
            copy_tree(&from, to).with_context(|| format!("restoring {}", from.display()))?;
        }
        Ok(())
    }
}

/// What `action` does, without its line: moving a step in the page does not change it.
fn what_it_does(action: &TutorialStep) -> String {
    let mut action = action.clone();
    match &mut action {
        TutorialStep::Cli { line, .. } | TutorialStep::Cd { line, .. } => *line = 0,
        TutorialStep::Agent(call) => call.line = 0,
    }
    format!("{action:?}")
}

/// Whether a step from `index` to `target` needs what the editor before `index` knew: a value of
/// `vars`, which are mostly ids of a running editor, or its undo history.
fn looks_back(page: &TutorialPage, index: usize, target: usize, vars: &BTreeMap<String, String>) -> bool {
    let mut old: BTreeSet<&str> = vars.keys().map(String::as_str).collect();
    for step in page.steps.iter().take(target + 1).skip(index) {
        for call in agent_steps(&step.actions) {
            let used = std::cell::Cell::new(false);
            let _ = call.params_with(|name| {
                used.set(used.get() || old.contains(name));
                Some("0".to_owned())
            });
            if used.get() || matches!(call.method.as_str(), "editor.undo" | "editor.redo") {
                return true;
            }
            if let Some((name, _)) = &call.keep {
                old.remove(name.as_str());
            }
        }
    }
    false
}

/// Copies what is in `from` into `to`, without the folders a build makes again, the recordings, the
/// address and token of the editor that runs on the project, and its autosaves: an editor started
/// on a copy with autosaves offers to recover them, in a dialog over the first pictures.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (path, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            let name = entry.file_name();
            let of_the_session =
                (name == "agent" || name == "autosave") && from.file_name().is_some_and(|n| n == ".regia");
            if of_the_session || name == TAKE_FOLDER || path.join(CACHE_TAG).is_file() {
                continue;
            }
            copy_tree(&path, &target)?;
        } else if kind.is_file() {
            match std::fs::copy(&path, &target) {
                // A running editor replaces its files, so one may go between the listing and the copy.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                other => drop(other?),
            }
        } else {
            copy_link(&path, &target)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_link(from: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
}

/// Making a link needs a right that most Windows accounts lack, so the file it leads to is copied.
#[cfg(not(unix))]
fn copy_link(from: &Path, to: &Path) -> std::io::Result<()> {
    if from.is_dir() {
        copy_tree(from, to)
    } else {
        std::fs::copy(from, to).map(drop)
    }
}
