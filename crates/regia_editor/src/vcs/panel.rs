// SPDX-License-Identifier: MPL-2.0
//! The Revision Control window (View ▸ Revision Control, palette `view.toggle_revision_control`,
//! the status bar's revision slot; ADR-7837): the Staged and Changes lists with checkboxes, Stage,
//! Unstage and Discard (confirmed), the diff of a file, the commit message, Commit (validated
//! first) and Amend last commit (confirmed), the History tab (the project's or one file's), the
//! Stashes tab (stash, apply, drop confirmed), the branch picker with Create branch, Merge into
//! current and Delete branch (both confirmed), and Set up revision control while the project has
//! none.
//!
//! Every control is a focusable egui widget (keyboard: Tab, Space/Enter), sized by the editor's
//! `appearance.ui_scale`, colored from theme tokens. Controls queue an [`Op`]; the ops run once
//! per frame after the draw ([`draw_and_apply`] guards with `cumulative_frame_nr`, since egui may
//! run a panel's UI twice in one frame), through the same functions the agent methods call.

use std::collections::BTreeSet;

use regia_ecs::prelude::*;

use super::{
    Branches, FileDiff, FileStatus, LogEntry, RepoStatus, RevisionControl as _, StashEntry, VcsState,
    VcsStatus,
};

/// The window's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VcsTab {
    /// Staged and unstaged lists, diff, commit.
    #[default]
    Changes,
    /// The log.
    History,
    /// The stash list.
    Stashes,
}

/// A branch operation waiting for its confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchConfirm {
    /// Merge the branch into the current one.
    Merge(String),
    /// Delete the branch (`true`: although its commits are not merged).
    Delete(String, bool),
}

/// What a control asked for; applied after the draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Poll now.
    Refresh,
    /// Stage these paths.
    Stage(Vec<String>),
    /// Unstage these paths.
    Unstage(Vec<String>),
    /// Discard these paths (after the confirmation).
    Discard(Vec<String>),
    /// Commit the staged changes (`true`: warnings accepted).
    Commit(bool),
    /// Show the diff of a path (`true`: staged).
    Diff(String, bool),
    /// Switch to a branch.
    Switch(String),
    /// Create a branch from the name field and switch to it.
    CreateBranch,
    /// Load the history of the project (`None`) or a path.
    History(Option<String>),
    /// Bring the Problems tab forward (the link next to a commit that validation refused,
    /// KI-ED-062).
    OpenProblems,
    /// Set up revision control with the author fields (the no-repository state).
    SetUp,
    /// Merge a branch into the current one (after the confirmation).
    MergeBranch(String),
    /// Delete a branch (after the confirmation; `true`: although it is not merged).
    DeleteBranch(String, bool),
    /// Amend the last commit with the staged changes and the message field (after the
    /// confirmation; `true`: warnings accepted).
    Amend(bool),
    /// Stash the uncommitted changes with the stash message field.
    StashPush,
    /// Apply a stash entry.
    StashApply(usize),
    /// Drop a stash entry (after the confirmation).
    StashDrop(usize),
    /// `git fetch --prune` on a worker job.
    Fetch,
    /// A fast-forward pull on a worker job (`git fetch`, then `git merge --ff-only`). A dirty work
    /// tree is `dirty_conflict`.
    Pull,
    /// `git push` on a worker job.
    Push,
    /// Stop the running fetch, pull or push.
    CancelRemote,
}

/// The window's state (an editor-world resource; view state only, never on the undo stack).
#[derive(Resource, Debug, Clone, Default)]
pub struct VcsPanel {
    /// The window is shown.
    pub open: bool,
    /// The tab shown.
    pub tab: VcsTab,
    /// Checked rows: `s:<path>` (Staged list) and `u:<path>` (Changes list).
    pub checked: BTreeSet<String>,
    /// The diff shown.
    pub diff: Option<FileDiff>,
    /// The structural, side by side diff of the shown RON asset (`None`: the file is not a RON
    /// asset, or a side is missing: see [`VcsPanel::structural_note`]).
    pub structural: Option<crate::diff_view::DiffWindow>,
    /// Why the shown diff has no structural view.
    pub structural_note: String,
    /// Show the text diff although a structural one exists (the Text toggle).
    pub text_diff: bool,
    /// The commit message being written.
    pub message: String,
    /// The new-branch name field.
    pub new_branch: String,
    /// The history shown: whose (`None`: the project) and its rows.
    pub history_path: Option<String>,
    /// History rows.
    pub history: Vec<LogEntry>,
    /// The local branches (loaded when the window opens and after branch operations).
    pub branches: Branches,
    /// Paths waiting for the Discard confirmation.
    pub confirm_discard: Option<Vec<String>>,
    /// Validation warnings waiting for Commit anyway.
    pub confirm_warnings: Option<String>,
    /// The setup form's author name (optional; with the email).
    pub author_name: String,
    /// The setup form's author email (optional; with the name).
    pub author_email: String,
    /// The branch picked for Merge into current and Delete branch.
    pub branch_target: String,
    /// A merge or delete waiting for its confirmation.
    pub confirm_branch: Option<BranchConfirm>,
    /// Amend last commit is waiting for its confirmation.
    pub confirm_amend: bool,
    /// The waiting validation warnings belong to an amend (Commit anyway amends).
    pub warnings_for_amend: bool,
    /// The stash message field.
    pub stash_message: String,
    /// The stash entries (loaded with Refresh and after stash operations).
    pub stashes: Vec<StashEntry>,
    /// The stash entry waiting for the Drop confirmation.
    pub confirm_drop: Option<usize>,
    /// The last result line (`true`: an error).
    pub notice: Option<(bool, String)>,
    /// Ops queued by this frame's draw.
    pub pending: Vec<Op>,
    /// Ops applied (counts each applied op once).
    pub ops_applied: u64,
    applied_frame: Option<u64>,
    loaded: bool,
    /// The last commit was refused by validation, whose report is in the Problems panel: the
    /// window offers a link to it until the next op.
    problems_link: bool,
    /// Cached live entity names for changed `.entity.ron` rows, synced once per VCS poll.
    entity_names: std::sync::Arc<std::collections::BTreeMap<regia_core::id::Guid, String>>,
    entity_names_generation: Option<u64>,
    /// Progress line of the fetch, pull or push job (`fetching`, `pulling`, `pushing`, `done`).
    pub remote_line: String,
    /// A fetch, pull or push job is running. The buttons stay disabled.
    pub remote_busy: bool,
    /// Upstream from the last finished remote job.
    pub remote_upstream: String,
    /// Commits ahead of upstream after the last successful remote job.
    pub remote_ahead: u32,
    /// Commits behind upstream after the last successful remote job.
    pub remote_behind: u32,
}

impl VcsPanel {
    /// Whether the window shows the "Open Problems" link: the last commit was refused by
    /// validation (`validation_failed`, or `validation_warnings` while Commit anyway waits).
    #[must_use]
    pub fn problems_link(&self) -> bool {
        self.problems_link
    }
}

/// Shows or hides the window (View ▸ Revision Control, the status bar slot, the palette).
pub fn toggle(world: &mut World) -> bool {
    let open = {
        let mut panel = world.get_resource_or_insert_with(VcsPanel::default);
        panel.open = !panel.open;
        if panel.open {
            panel.loaded = false;
        }
        panel.open
    };
    if open {
        super::request_refresh(world);
    }
    open
}

/// Opens the window on the History tab for `path` (`None`: the whole project): the Content
/// Browser's Show history and `editor.vcs_log { open: true }`.
pub fn show_history(world: &mut World, path: Option<&str>) {
    let mut panel = world.get_resource_or_insert_with(VcsPanel::default);
    panel.open = true;
    panel.tab = VcsTab::History;
    panel.pending.push(Op::History(path.map(str::to_string)));
}

/// The floating window, drawn over the dock while open.
pub fn window(ctx: &egui::Context, world: &mut World) {
    if !world.get_resource::<VcsPanel>().is_some_and(|p| p.open) {
        return;
    }
    let _span = tracing::info_span!("vcs_panel").entered();
    let mut open = true;
    egui::Window::new(tr!("ed-vcs-revision-control", "Revision Control"))
        .default_pos(crate::tool_windows::default_pos(ctx, "Revision Control"))
        .open(&mut open)
        .default_width(560.0)
        .show(ctx, |ui| draw_and_apply(ui, world));
    if !open && let Some(mut panel) = world.get_resource_mut::<VcsPanel>() {
        panel.open = false;
    }
}

/// Draws the panel into `ui` and applies the ops it queued (once per frame).
pub fn draw_and_apply(ui: &mut egui::Ui, world: &mut World) {
    super::remote::poll(world);
    let mut panel = world.remove_resource::<VcsPanel>().unwrap_or_default();
    if let Some(remote) = world.get_resource::<super::remote::VcsRemote>() {
        panel.remote_line = remote.line.clone();
        panel.remote_busy = remote.busy;
        panel.remote_upstream = remote.upstream.clone();
        panel.remote_ahead = remote.ahead;
        panel.remote_behind = remote.behind;
    }
    if !panel.loaded {
        panel.loaded = true;
        panel.pending.push(Op::Refresh);
    }
    let generation = world.get_resource::<VcsStatus>().map(|s| s.generation);
    if panel.entity_names_generation != generation {
        panel.entity_names_generation = generation;
        panel.entity_names = super::entity_names_cache(world);
    }
    let state = world.get_resource::<VcsStatus>().map(|s| s.state.clone());
    panel_ui(ui, &mut panel, state.as_ref());
    let frame = ui.ctx().cumulative_frame_nr();
    if panel.applied_frame == Some(frame) {
        // A second UI pass in the same frame: its controls repeat the first pass's clicks.
        panel.pending.clear();
    } else if !panel.pending.is_empty() {
        panel.applied_frame = Some(frame);
        apply(world, &mut panel);
        let after_gen = world.get_resource::<VcsStatus>().map(|s| s.generation);
        if panel.entity_names_generation != after_gen {
            panel.entity_names_generation = after_gen;
            panel.entity_names = super::entity_names_cache(world);
        }
    }
    world.insert_resource(panel);
    super::remote::poll(world);
}

/// Runs the queued ops through the shared functions.
pub fn apply(world: &mut World, panel: &mut VcsPanel) {
    let ops = std::mem::take(&mut panel.pending);
    for op in ops {
        panel.ops_applied += 1;
        // The Problems link belongs to the commit that was refused: any other op (or a commit
        // that goes through) ends it.
        if !matches!(op, Op::Commit(_) | Op::Amend(_) | Op::OpenProblems | Op::Refresh) {
            panel.problems_link = false;
        }
        let result: Result<Option<String>, super::VcsError> = match op {
            Op::Refresh => {
                reload(world, panel);
                Ok(None)
            }
            Op::Stage(paths) => super::agent::stage(world, &paths).map(|()| {
                panel
                    .checked
                    .retain(|k| !paths.iter().any(|p| k == &format!("u:{p}")));
                Some(format!("Staged {} file(s)", paths.len()))
            }),
            Op::Unstage(paths) => super::agent::unstage(world, &paths).map(|()| {
                panel
                    .checked
                    .retain(|k| !paths.iter().any(|p| k == &format!("s:{p}")));
                Some(format!("Unstaged {} file(s)", paths.len()))
            }),
            Op::Discard(paths) => {
                panel.confirm_discard = None;
                super::agent::discard(world, &paths).map(|done| {
                    panel
                        .checked
                        .retain(|k| !paths.iter().any(|p| k == &format!("u:{p}")));
                    panel.diff = None;
                    panel.structural = None;
                    Some(format!("Discarded changes to {} file(s)", done.len()))
                })
            }
            Op::Commit(allow_warnings) => {
                panel.confirm_warnings = None;
                panel.warnings_for_amend = false;
                panel.problems_link = false;
                match super::agent::commit(world, &panel.message, allow_warnings) {
                    Ok((id, _)) => {
                        panel.message.clear();
                        panel.checked.clear();
                        panel.diff = None;
                        panel.structural = None;
                        Ok(Some(format!("Committed {}", short(&id))))
                    }
                    Err(error) if error.code == "validation_warnings" => {
                        panel.confirm_warnings = Some(error.message);
                        panel.problems_link = true;
                        Ok(None)
                    }
                    Err(error) => {
                        panel.problems_link = error.code == "validation_failed";
                        Err(error)
                    }
                }
            }
            Op::Diff(path, staged) => super::driver(world)
                .and_then(|d| d.diff(&path, staged))
                .map(|diff| {
                    panel.diff = Some(diff);
                    match structural_diff(world, &path, staged) {
                        Ok(window) => {
                            panel.structural = window;
                            panel.structural_note.clear();
                        }
                        Err(note) => {
                            panel.structural = None;
                            panel.structural_note = note;
                        }
                    }
                    None
                }),
            Op::Switch(name) => super::agent::branch(world, "switch", Some(&name), true).map(|b| {
                panel.branches = b;
                panel.confirm_branch = None;
                panel.diff = None;
                panel.structural = None;
                Some(format!("Switched to {name}"))
            }),
            Op::CreateBranch => {
                let name = panel.new_branch.trim().to_string();
                super::agent::branch(world, "create", Some(&name), true).map(|b| {
                    panel.branches = b;
                    panel.new_branch.clear();
                    panel.confirm_branch = None;
                    Some(format!("Created and switched to {name}"))
                })
            }
            Op::OpenProblems => {
                crate::command_palette::run(world, "window.open_problems");
                Ok(None)
            }
            Op::SetUp => apply_setup(world, panel),
            Op::MergeBranch(name) => {
                panel.confirm_branch = None;
                super::agent::branch_with(world, "merge", Some(&name), true, false).map(
                    |(branches, outcome)| {
                        panel.branches = branches;
                        panel.branch_target.clear();
                        if outcome.as_ref().is_none_or(|m| !m.up_to_date) {
                            panel.diff = None;
                            panel.structural = None;
                        }
                        Some(match outcome {
                            Some(m) if m.up_to_date => tr!(
                                "ed-vcs-already-up-to-date-with",
                                "Already up to date with { $branch }",
                                branch = name
                            ),
                            Some(m) if m.fast_forward => tr!(
                                "ed-vcs-fast-forwarded-to",
                                "Fast-forwarded to { $branch }",
                                branch = name
                            ),
                            _ => tr!("ed-vcs-merged", "Merged { $branch }", branch = name),
                        })
                    },
                )
            }
            Op::DeleteBranch(name, force) => {
                panel.confirm_branch = None;
                match super::agent::branch_with(world, "delete", Some(&name), true, force) {
                    Ok((branches, _)) => {
                        panel.branches = branches;
                        panel.branch_target.clear();
                        Ok(Some(tr!(
                            "ed-vcs-deleted-branch",
                            "Deleted branch { $branch }",
                            branch = name
                        )))
                    }
                    Err(error) => {
                        if error.code == "not_merged" && !force {
                            // The second confirmation: delete anyway, losing its commits.
                            panel.confirm_branch = Some(BranchConfirm::Delete(name, true));
                        }
                        Err(error)
                    }
                }
            }
            Op::Amend(allow_warnings) => {
                panel.confirm_amend = false;
                panel.confirm_warnings = None;
                panel.warnings_for_amend = false;
                panel.problems_link = false;
                let message = panel.message.trim().to_string();
                let message = (!message.is_empty()).then_some(message.as_str());
                match super::agent::amend(world, message, allow_warnings) {
                    Ok((id, _)) => {
                        panel.message.clear();
                        panel.checked.clear();
                        panel.diff = None;
                        panel.structural = None;
                        Ok(Some(tr!(
                            "ed-vcs-amended-the-last-commit",
                            "Amended the last commit: { $id }",
                            id = short(&id)
                        )))
                    }
                    Err(error) if error.code == "validation_warnings" => {
                        panel.confirm_warnings = Some(error.message);
                        panel.warnings_for_amend = true;
                        panel.problems_link = true;
                        Ok(None)
                    }
                    Err(error) => {
                        panel.problems_link = error.code == "validation_failed";
                        Err(error)
                    }
                }
            }
            Op::StashPush => {
                let result = super::agent::stash_push(world, &panel.stash_message);
                load_stashes(world, panel);
                result.map(|entry| {
                    panel.stash_message.clear();
                    panel.checked.clear();
                    panel.diff = None;
                    panel.structural = None;
                    Some(tr!(
                        "ed-vcs-stashed-the-changes-as",
                        "Stashed the changes as entry { $index }",
                        index = entry.index
                    ))
                })
            }
            Op::StashApply(index) => {
                let result = super::agent::stash_apply(world, index);
                load_stashes(world, panel);
                if result.is_ok()
                    || result
                        .as_ref()
                        .is_err_and(|e| e.code == "merge_conflicts" || e.code == "git_failed")
                {
                    panel.diff = None;
                    panel.structural = None;
                }
                result.map(|()| {
                    Some(tr!(
                        "ed-vcs-applied-stash-entry",
                        "Applied stash entry { $index }",
                        index = index
                    ))
                })
            }
            Op::StashDrop(index) => {
                panel.confirm_drop = None;
                let result = super::agent::stash_drop(world, index);
                load_stashes(world, panel);
                result.map(|()| {
                    Some(tr!(
                        "ed-vcs-dropped-stash-entry",
                        "Dropped stash entry { $index }",
                        index = index
                    ))
                })
            }
            Op::History(path) => super::driver(world)
                .and_then(|d| d.log(path.as_deref(), super::agent::DEFAULT_LOG_LIMIT))
                .map(|entries| {
                    panel.history = entries;
                    panel.history_path = path;
                    panel.tab = VcsTab::History;
                    None
                }),
            Op::Fetch => super::remote::start(world, super::remote::RemoteKind::Fetch)
                .map(|id| Some(format!("Fetching ({id})"))),
            Op::Pull => super::remote::start(world, super::remote::RemoteKind::Pull)
                .map(|id| Some(format!("Pulling ({id})"))),
            Op::Push => super::remote::start(world, super::remote::RemoteKind::Push)
                .map(|id| Some(format!("Pushing ({id})"))),
            Op::CancelRemote => {
                super::remote::cancel(world);
                Ok(None)
            }
        };
        match result {
            Ok(Some(text)) => panel.notice = Some((false, text)),
            Ok(None) => {}
            Err(error) => panel.notice = Some((true, error.message)),
        }
    }
}

/// Refreshes the status, the branch list and the stash list.
fn reload(world: &mut World, panel: &mut VcsPanel) {
    super::refresh_now(world);
    if let Ok(driver) = super::driver(world) {
        panel.branches = driver.branches().unwrap_or_default();
    }
    load_stashes(world, panel);
}

fn load_stashes(world: &World, panel: &mut VcsPanel) {
    panel.stashes = super::agent::stash_list(world).unwrap_or_default();
    if panel
        .confirm_drop
        .is_some_and(|index| index >= panel.stashes.len())
    {
        panel.confirm_drop = None;
    }
}

/// Set up revision control: both author fields or neither.
fn apply_setup(world: &mut World, panel: &mut VcsPanel) -> Result<Option<String>, super::VcsError> {
    let name = panel.author_name.trim().to_string();
    let email = panel.author_email.trim().to_string();
    let identity = match (name.is_empty(), email.is_empty()) {
        (true, true) => None,
        (false, false) => Some(super::setup::Identity { name, email }),
        _ => {
            return Err(super::VcsError::new(
                "invalid_identity",
                tr!(
                    "ed-vcs-give-both-the-author-name",
                    "Give both the author name and email, or neither."
                ),
            ));
        }
    };
    let report = super::agent::set_up(world, identity.as_ref())?;
    reload(world, panel);
    Ok(Some(tr!(
        "ed-vcs-revision-control-is-set-up",
        "Revision control is set up: { $count } files in the first commit",
        count = report.committed
    )))
}

/// Where one side of a structural diff reads its text.
#[derive(Clone, Copy)]
enum Source {
    /// The last commit.
    Head,
    /// The index.
    Index,
    /// The working tree.
    Work,
}

/// The structural diff of a RON asset row: the Staged row compares `HEAD` with the index, the
/// Changes row the index with the working tree (what the text diff beside it shows), through
/// [`crate::asset_diff::diff_texts`]. `Ok(None)` for a file that is not a RON asset (the text diff
/// is all there is); `Err` carries why a RON asset has no structural view (a side is missing, or
/// is not valid RON).
pub(super) fn structural_diff(
    world: &World,
    path: &str,
    staged: bool,
) -> Result<Option<crate::diff_view::DiffWindow>, String> {
    use crate::asset_diff::{self, AssetDiff, DiffSide, Git};
    let Some(kind) = asset_diff::AssetKind::of_path(path) else {
        return Ok(None);
    };
    let root = super::project_root(world).ok_or_else(|| "no project is open".to_string())?;
    let git = Git {
        program: super::git_program(world).0.into_os_string(),
        ceiling: None,
    };
    let note = |e: asset_diff::DiffError| e.message;
    let prefix = git.prefix(&root).map_err(note)?;
    let head = git.resolve(&root, "HEAD").map_err(note)?;
    let layout = asset_diff::layout_sidecar(path);
    let side = |source: Source| -> Result<(DiffSide, String, Option<String>), String> {
        let (rev, hash) = match source {
            Source::Head => (Some("HEAD".to_string()), Some(head.clone())),
            Source::Index => (Some("index".to_string()), None),
            Source::Work => (None, None),
        };
        let show = |rel: &str| -> Result<Option<String>, String> {
            match source {
                Source::Work => Ok(std::fs::read_to_string(root.join(rel)).ok()),
                Source::Head => git.show(&root, &head, &format!("{prefix}{rel}")).map_err(note),
                // `git show :<path>` reads the index.
                Source::Index => git.show(&root, "", &format!("{prefix}{rel}")).map_err(note),
            }
        };
        let text = show(path)?.ok_or_else(|| {
            "No structural view: the file is missing on one side (added, deleted or untracked)".to_string()
        })?;
        let layout = if kind.has_layout_sidecar() {
            show(&layout)?
        } else {
            None
        };
        Ok((
            DiffSide {
                rev,
                hash,
                path: path.to_string(),
            },
            text,
            layout,
        ))
    };
    let (from, to) = if staged {
        (Source::Head, Source::Index)
    } else {
        (Source::Index, Source::Work)
    };
    let (old, old_text, old_layout) = side(from)?;
    let (new, new_text, new_layout) = side(to)?;
    let body = asset_diff::diff_texts(
        kind,
        &old_text,
        old_layout.as_deref(),
        &new_text,
        new_layout.as_deref(),
    )
    .map_err(|e| format!("No structural view: {}", e.message))?;
    Ok(Some(crate::diff_view::DiffWindow::for_result(
        &root,
        AssetDiff {
            path: path.to_string(),
            kind,
            old,
            new,
            body,
        },
    )))
}

fn short(id: &str) -> &str {
    id.get(..10).unwrap_or(id)
}

/// The panel's controls; they only queue ops.
pub fn panel_ui(ui: &mut egui::Ui, panel: &mut VcsPanel, state: Option<&VcsState>) {
    let status = match state {
        Some(VcsState::Ready(status)) => status.clone(),
        other => {
            let text = match other {
                Some(VcsState::NoRevisionControl) => {
                    "No revision control: the project is not in a git repository.".to_string()
                }
                Some(VcsState::NoProject) => "No project is open.".to_string(),
                Some(VcsState::Unavailable(error)) => {
                    format!("Revision control is unavailable: {}", error.message)
                }
                _ => "Reading the revision-control status…".to_string(),
            };
            ui.label(text);
            if matches!(other, Some(VcsState::NoRevisionControl)) {
                setup_form(ui, panel);
            }
            if ui.button(tr!("ed-vcs-refresh", "Refresh")).clicked() {
                panel.pending.push(Op::Refresh);
            }
            notice_line(ui, panel);
            return;
        }
    };
    branch_row(ui, panel, &status);
    ui.horizontal(|ui| {
        ui.selectable_value(&mut panel.tab, VcsTab::Changes, tr!("ed-vcs-changes", "Changes"));
        if ui
            .selectable_value(&mut panel.tab, VcsTab::History, tr!("ed-vcs-history", "History"))
            .clicked()
        {
            panel.pending.push(Op::History(panel.history_path.clone()));
        }
        if ui
            .selectable_value(&mut panel.tab, VcsTab::Stashes, tr!("ed-vcs-stashes", "Stashes"))
            .clicked()
        {
            panel.pending.push(Op::Refresh);
        }
    });
    ui.separator();
    match panel.tab {
        VcsTab::Changes => changes_tab(ui, panel, &status),
        VcsTab::History => history_tab(ui, panel),
        VcsTab::Stashes => stashes_tab(ui, panel, &status),
    }
    notice_line(ui, panel);
    if panel.problems_link && panel.confirm_warnings.is_none() {
        problems_link(ui, panel);
    }
}

fn notice_line(ui: &mut egui::Ui, panel: &VcsPanel) {
    if let Some((error, text)) = &panel.notice {
        ui.separator();
        if *error {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).accents.error_text,
                text.as_str(),
            );
        } else {
            ui.weak(text.as_str());
        }
    }
}

/// The no-repository state: optional author fields and Set up revision control.
fn setup_form(ui: &mut egui::Ui, panel: &mut VcsPanel) {
    ui.weak(tr!(
        "ed-vcs-setup-creates-a-git-repository",
        "Set up creates a git repository in the project folder, ignores build output and per-user editor state, stores binary assets with git LFS (lockable), and commits the project."
    ));
    egui::Grid::new("vcs-setup-form").num_columns(2).show(ui, |ui| {
        let label = ui.label(tr!("ed-vcs-author-name", "Author name"));
        ui.add(
            crate::controls::floor_singleline(ui, &mut panel.author_name)
                .desired_width(200.0)
                .hint_text(tr!("ed-vcs-optional", "Optional")),
        )
        .labelled_by(label.id);
        ui.end_row();
        let label = ui.label(tr!("ed-vcs-author-email", "Author email"));
        ui.add(
            crate::controls::floor_singleline(ui, &mut panel.author_email)
                .desired_width(200.0)
                .hint_text(tr!("ed-vcs-optional", "Optional")),
        )
        .labelled_by(label.id);
        ui.end_row();
    });
    if ui
        .button(tr!("ed-vcs-set-up-revision-control", "Set up revision control"))
        .on_hover_text(tr!(
            "ed-vcs-the-author-is-needed-only",
            "The author is needed only when git has no user name and email configured"
        ))
        .clicked()
    {
        panel.pending.push(Op::SetUp);
    }
}

/// The link from a refused commit to the Problems panel, which holds the validation report.
fn problems_link(ui: &mut egui::Ui, panel: &mut VcsPanel) {
    if ui
        .button(tr!("ed-vcs-open-problems", "Open Problems"))
        .on_hover_text(tr!(
            "ed-vcs-the-validation-report-of-the",
            "The validation report of the refused commit is in the Problems panel"
        ))
        .clicked()
    {
        panel.pending.push(Op::OpenProblems);
    }
}

fn branch_row(ui: &mut egui::Ui, panel: &mut VcsPanel, status: &RepoStatus) {
    let current_branch = status.branch.as_deref();
    let current_label = current_branch.unwrap_or("(detached)");
    ui.horizontal(|ui| {
        let mut switch_to = None;
        egui::ComboBox::from_label(tr!("ed-vcs-branch", "Branch"))
            .selected_text(current_label)
            .show_ui(ui, |ui| {
                for name in &panel.branches.list {
                    let selected = current_branch == Some(name.as_str());
                    if ui.selectable_label(selected, name.as_str()).clicked() && !selected {
                        switch_to = Some(name.clone());
                    }
                }
            });
        if let Some(chosen) = switch_to {
            panel.pending.push(Op::Switch(chosen));
        }
        let label = ui.label(tr!("ed-vcs-new-branch", "New branch"));
        ui.add(crate::controls::floor_singleline(ui, &mut panel.new_branch).desired_width(120.0))
            .labelled_by(label.id);
        let can_create = !panel.new_branch.trim().is_empty();
        if ui
            .add_enabled(
                can_create,
                egui::Button::new(tr!("ed-vcs-create-branch", "Create branch")),
            )
            .clicked()
        {
            panel.pending.push(Op::CreateBranch);
        }
        if ui.button(tr!("ed-vcs-refresh", "Refresh")).clicked() {
            panel.pending.push(Op::Refresh);
        }
        let remote_busy = panel.remote_busy;
        if ui
            .add_enabled(!remote_busy, egui::Button::new(tr!("ed-vcs-fetch", "Fetch")))
            .clicked()
        {
            panel.pending.push(Op::Fetch);
        }
        if ui
            .add_enabled(!remote_busy, egui::Button::new(tr!("ed-vcs-pull", "Pull")))
            .clicked()
        {
            panel.pending.push(Op::Pull);
        }
        if ui
            .add_enabled(!remote_busy, egui::Button::new(tr!("ed-vcs-push", "Push")))
            .clicked()
        {
            panel.pending.push(Op::Push);
        }
        if remote_busy && ui.button(tr!("ed-vcs-cancel", "Cancel")).clicked() {
            panel.pending.push(Op::CancelRemote);
        }
    });
    if !panel.remote_line.is_empty() {
        ui.weak(panel.remote_line.as_str());
    }
    if !panel.remote_upstream.is_empty() {
        ui.weak(tr!(
            "ed-vcs-upstream-counts",
            "{ $upstream }: { $ahead } ahead, { $behind } behind",
            upstream = panel.remote_upstream.as_str(),
            ahead = panel.remote_ahead,
            behind = panel.remote_behind
        ));
    }
    let is_other_branch = |candidate: &str| -> bool {
        !candidate.is_empty()
            && current_branch != Some(candidate)
            && panel.branches.list.iter().any(|name| name == candidate)
    };
    if !is_other_branch(&panel.branch_target) {
        panel.branch_target.clear();
    }
    if let Some(confirm) = &panel.confirm_branch {
        let target = match confirm {
            BranchConfirm::Merge(name) | BranchConfirm::Delete(name, _) => name.as_str(),
        };
        if !is_other_branch(target) {
            panel.confirm_branch = None;
        }
    }
    ui.horizontal(|ui| {
        let none_label = if panel.branch_target.is_empty() {
            Some(tr!("ed-vcs-none", "(none)"))
        } else {
            None
        };
        let shown = none_label.as_deref().unwrap_or(panel.branch_target.as_str());
        let mut pick_other = None;
        egui::ComboBox::from_label(tr!("ed-vcs-other-branch", "Other branch"))
            .selected_text(shown)
            .show_ui(ui, |ui| {
                for name in &panel.branches.list {
                    if current_branch == Some(name.as_str()) {
                        continue;
                    }
                    let selected = panel.branch_target == *name;
                    if ui.selectable_label(selected, name.as_str()).clicked() {
                        pick_other = Some(name.clone());
                    }
                }
            });
        if let Some(target) = pick_other {
            panel.branch_target = target;
        }
        let picked = !panel.branch_target.is_empty();
        if ui
            .add_enabled(
                picked && status.head.is_some(),
                egui::Button::new(tr!("ed-vcs-merge-into-current", "Merge into current…")),
            )
            .clicked()
        {
            panel.confirm_branch = Some(BranchConfirm::Merge(panel.branch_target.clone()));
        }
        if ui
            .add_enabled(
                picked,
                egui::Button::new(tr!("ed-vcs-delete-branch", "Delete branch…")),
            )
            .clicked()
        {
            panel.confirm_branch = Some(BranchConfirm::Delete(panel.branch_target.clone(), false));
        }
    });
    if let Some(confirm) = panel.confirm_branch.clone() {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            let (text, button, op) = match &confirm {
                BranchConfirm::Merge(name) => (
                    tr!(
                        "ed-vcs-merge-into-conflicts-undo-the",
                        "Merge { $branch } into { $current }? A merge with conflicts is undone and changes nothing.",
                        branch = name,
                        current = current_label
                    ),
                    tr!("ed-vcs-merge", "Merge"),
                    Op::MergeBranch(name.clone()),
                ),
                BranchConfirm::Delete(name, false) => (
                    tr!(
                        "ed-vcs-delete-branch-this-cannot-be",
                        "Delete branch { $branch }? This cannot be undone.",
                        branch = name
                    ),
                    tr!("ed-vcs-delete", "Delete"),
                    Op::DeleteBranch(name.clone(), false),
                ),
                BranchConfirm::Delete(name, true) => (
                    tr!(
                        "ed-vcs-has-commits-that-are-not",
                        "{ $branch } has commits that are not in { $current }. Delete it anyway and lose them?",
                        branch = name,
                        current = current_label
                    ),
                    tr!("ed-vcs-delete-anyway", "Delete anyway"),
                    Op::DeleteBranch(name.clone(), true),
                ),
            };
            ui.label(text);
            ui.horizontal(|ui| {
                if ui.button(button).clicked() {
                    panel.pending.push(op);
                }
                if ui.button(tr!("ed-vcs-cancel", "Cancel")).clicked() {
                    panel.confirm_branch = None;
                }
            });
        });
    }
}

/// One list row: a checkbox named by the readable entity or file label, the badge letter, and a
/// Diff toggle.
fn file_row(ui: &mut egui::Ui, panel: &mut VcsPanel, file: &FileStatus, staged: bool) {
    let key = format!("{}:{}", if staged { "s" } else { "u" }, file.path);
    let state = if staged {
        super::RevisionState::from_change(file.staged)
    } else {
        file.state()
    };
    let presentation = crate::level_storage::format_vcs_row(&file.path, &panel.entity_names);
    ui.horizontal(|ui| {
        let mut on = panel.checked.contains(&key);
        let mut response = ui.checkbox(&mut on, presentation.label.as_str());
        if let Some(tip) = &presentation.tooltip {
            response = response.on_hover_text(tip.as_str());
        }
        if response.changed() {
            if on {
                panel.checked.insert(key.clone());
            } else {
                panel.checked.remove(&key);
            }
        }
        ui.colored_label(state.color(ui.ctx()), state.letter())
            .on_hover_text(state.describe());
        let shown = panel
            .diff
            .as_ref()
            .is_some_and(|d| d.path == file.path && d.staged == staged);
        if ui
            .selectable_label(shown, tr!("ed-vcs-diff", "Diff"))
            .on_hover_text(tr!(
                "ed-vcs-show-the-diff-of",
                "Show the diff of { $path }",
                path = file.path
            ))
            .clicked()
        {
            panel.pending.push(Op::Diff(file.path.clone(), staged));
        }
    });
}

fn checked_in(panel: &VcsPanel, prefix: &str) -> Vec<String> {
    panel
        .checked
        .iter()
        .filter_map(|k| k.strip_prefix(prefix).map(str::to_string))
        .collect()
}

fn changes_tab(ui: &mut egui::Ui, panel: &mut VcsPanel, status: &RepoStatus) {
    let _span = tracing::trace_span!(target: "regia_editor", "vcs_changes_tab").entered();
    // Checks of rows that left a list are dropped.
    panel.checked.retain(|k| match k.split_once(':') {
        Some(("s", path)) => status.file(path).is_some_and(FileStatus::is_staged),
        Some(("u", path)) => status.file(path).is_some_and(FileStatus::is_unstaged),
        _ => false,
    });
    let staged: Vec<FileStatus> = status.staged().cloned().collect();
    let unstaged: Vec<FileStatus> = status.unstaged().cloned().collect();
    let row_height = ui
        .spacing()
        .interact_size
        .y
        .max(ui.text_style_height(&egui::TextStyle::Body) + 4.0);
    let list_height = row_height * 8.0;
    ui.strong(tr!("ed-vcs-staged", "Staged ({ $len })", len = staged.len()));
    egui::ScrollArea::vertical()
        .id_salt("vcs-staged")
        .max_height(list_height)
        .show_rows(ui, row_height, staged.len(), |ui, range| {
            for file in &staged[range] {
                file_row(ui, panel, file, true);
            }
        });
    let picked_staged = checked_in(panel, "s:");
    if ui
        .add_enabled(
            !picked_staged.is_empty(),
            egui::Button::new(tr!("ed-vcs-unstage", "Unstage")),
        )
        .clicked()
    {
        panel.pending.push(Op::Unstage(picked_staged));
    }
    ui.separator();
    ui.strong(tr!(
        "ed-vcs-changes-2",
        "Changes ({ $len })",
        len = unstaged.len()
    ));
    egui::ScrollArea::vertical()
        .id_salt("vcs-unstaged")
        .max_height(list_height)
        .show_rows(ui, row_height, unstaged.len(), |ui, range| {
            for file in &unstaged[range] {
                file_row(ui, panel, file, false);
            }
        });
    let picked = checked_in(panel, "u:");
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                !picked.is_empty(),
                egui::Button::new(tr!("ed-vcs-stage", "Stage")),
            )
            .clicked()
        {
            panel.pending.push(Op::Stage(picked.clone()));
        }
        if ui
            .add_enabled(
                !picked.is_empty(),
                egui::Button::new(tr!("ed-vcs-discard", "Discard…")),
            )
            .clicked()
        {
            panel.confirm_discard = Some(picked.clone());
        }
    });
    if let Some(paths) = panel.confirm_discard.clone() {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(tr!("ed-vcs-discard-the-unstaged-changes-to", "Discard the unstaged changes to { $len ->\n    [one] { $len } file\n   *[other] { $len } files\n}? Untracked files are deleted. This cannot be undone.", len = paths.len()));
            ui.horizontal(|ui| {
                if ui.button(tr!("ed-vcs-discard-2", "Discard")).clicked() {
                    panel.pending.push(Op::Discard(paths.clone()));
                }
                if ui.button(tr!("ed-vcs-cancel", "Cancel")).clicked() {
                    panel.confirm_discard = None;
                }
            });
        });
    }
    ui.separator();
    diff_view(ui, panel);
    ui.separator();
    let label = ui.label(tr!("ed-vcs-commit-message", "Commit message"));
    ui.add(
        egui::TextEdit::multiline(&mut panel.message)
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .hint_text(tr!("ed-vcs-what-changed-and-why", "What changed and why")),
    )
    .labelled_by(label.id);
    let can_commit = !staged.is_empty() && !panel.message.trim().is_empty();
    ui.horizontal(|ui| {
        if ui
            .add_enabled(can_commit, egui::Button::new(tr!("ed-vcs-commit", "Commit")))
            .clicked()
        {
            panel.pending.push(Op::Commit(false));
        }
        if ui
            .add_enabled(
                status.head.is_some(),
                egui::Button::new(tr!("ed-vcs-amend-last-commit", "Amend last commit…")),
            )
            .on_hover_text(tr!(
                "ed-vcs-replace-the-last-commit-with",
                "Replace the last commit with its changes plus the staged ones"
            ))
            .clicked()
        {
            panel.confirm_amend = true;
        }
    });
    if panel.confirm_amend {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(if panel.message.trim().is_empty() {
                tr!(
                    "ed-vcs-amend-keeping-its-message",
                    "Replace the last commit with its changes plus the staged ones, keeping its message?"
                )
            } else {
                tr!(
                    "ed-vcs-amend-with-the-message-above",
                    "Replace the last commit with its changes plus the staged ones, with the message above?"
                )
            });
            ui.horizontal(|ui| {
                if ui.button(tr!("ed-vcs-amend", "Amend")).clicked() {
                    panel.pending.push(Op::Amend(false));
                }
                if ui.button(tr!("ed-vcs-cancel", "Cancel")).clicked() {
                    panel.confirm_amend = false;
                }
            });
        });
    }
    if let Some(warnings) = panel.confirm_warnings.clone() {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.colored_label(crate::theme::ui_tokens(ui.ctx()).accents.alert, warnings);
            ui.horizontal(|ui| {
                if ui.button(tr!("ed-vcs-commit-anyway", "Commit anyway")).clicked() {
                    panel.pending.push(if panel.warnings_for_amend {
                        Op::Amend(true)
                    } else {
                        Op::Commit(true)
                    });
                }
                if ui.button(tr!("ed-vcs-cancel", "Cancel")).clicked() {
                    panel.confirm_warnings = None;
                    panel.warnings_for_amend = false;
                }
                if panel.problems_link {
                    problems_link(ui, panel);
                }
            });
        });
    }
}

fn diff_view(ui: &mut egui::Ui, panel: &mut VcsPanel) {
    let Some(diff) = &panel.diff else {
        ui.weak(tr!(
            "ed-vcs-choose-diff-on-a-row",
            "Choose Diff on a row to see its changes."
        ));
        return;
    };
    let side = if diff.staged { "staged" } else { "unstaged" };
    let display = crate::level_storage::format_vcs_row(&diff.path, &panel.entity_names);
    let heading = ui.strong(format!("{} ({side})", display.label));
    if let Some(tip) = &display.tooltip {
        heading.on_hover_text(tip.as_str());
        ui.weak(diff.path.as_str());
    }
    if panel.structural.is_some() {
        // A RON asset: the structural view is the default, with a toggle back to the text.
        let structural = !panel.text_diff;
        ui.horizontal(|ui| {
            if ui
                .selectable_label(structural, tr!("ed-vcs-structural", "Structural"))
                .on_hover_text(tr!(
                    "ed-vcs-side-by-side-what-changed",
                    "Side by side: what changed in the asset's fields or graph"
                ))
                .clicked()
            {
                panel.text_diff = false;
            }
            if ui
                .selectable_label(!structural, tr!("ed-vcs-text", "Text"))
                .on_hover_text(tr!("ed-vcs-the-unified-text-diff", "The unified text diff"))
                .clicked()
            {
                panel.text_diff = true;
            }
        });
        if structural && let Some(window) = panel.structural.as_mut() {
            let height = ui.spacing().interact_size.y * 16.0;
            ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
                crate::diff_view::window_ui(ui, window);
            });
            return;
        }
    } else if !panel.structural_note.is_empty() {
        ui.weak(panel.structural_note.as_str());
    }
    match diff.kind {
        "binary" => {
            let size = |s: Option<u64>| s.map_or_else(|| "none".to_string(), |n| format!("{n} bytes"));
            ui.label(tr!(
                "ed-vcs-binary-file-changed-before-after",
                "Binary file changed: { $n } before, { $n2 } after.",
                n = size(diff.old_size),
                n2 = size(diff.new_size)
            ));
        }
        "text" => {
            let tokens = crate::theme::ui_tokens(ui.ctx());
            let font = egui::TextStyle::Monospace.resolve(ui.style());
            egui::ScrollArea::both()
                .id_salt("vcs-diff")
                .max_height(ui.spacing().interact_size.y * 12.0)
                .show(ui, |ui| {
                    for line in diff.text.lines() {
                        let color = if line.starts_with('+') && !line.starts_with("+++") {
                            tokens.accents.ok
                        } else if line.starts_with('-') && !line.starts_with("---") {
                            tokens.accents.error_text
                        } else if line.starts_with("@@") {
                            tokens.accents.log_info
                        } else {
                            tokens.text
                        };
                        ui.label(egui::RichText::new(line).font(font.clone()).color(color));
                    }
                    if diff.truncated {
                        ui.weak(tr!("ed-vcs-diff-cut-too-long-to", "(diff cut: too long to show)"));
                    }
                });
        }
        _ => {
            ui.weak(tr!("ed-vcs-no-changes", "No changes."));
        }
    }
}

fn history_tab(ui: &mut egui::Ui, panel: &mut VcsPanel) {
    ui.horizontal(|ui| {
        match &panel.history_path {
            Some(path) => ui.strong(tr!("ed-vcs-history-of", "History of { $path }", path = path)),
            None => ui.strong(tr!("ed-vcs-history-of-the-project", "History of the project")),
        };
        if panel.history_path.is_some() && ui.button(tr!("ed-vcs-all-history", "All history")).clicked() {
            panel.pending.push(Op::History(None));
        }
    });
    if panel.history.is_empty() {
        ui.weak(tr!("ed-vcs-no-commits", "No commits."));
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("vcs-history")
        .max_height(ui.spacing().interact_size.y * 16.0)
        .show(ui, |ui| {
            egui::Grid::new("vcs-history-grid").striped(true).show(ui, |ui| {
                for entry in &panel.history {
                    ui.monospace(short(&entry.id));
                    ui.label(entry.date.get(..10).unwrap_or(&entry.date));
                    ui.label(entry.author.as_str());
                    ui.label(entry.summary.as_str());
                    ui.end_row();
                }
            });
        });
}

/// The Stashes tab: the message field, Stash changes, and each entry with Apply and Drop.
fn stashes_tab(ui: &mut egui::Ui, panel: &mut VcsPanel, status: &RepoStatus) {
    let _span = tracing::trace_span!(target: "regia_editor", "vcs_stashes_tab").entered();
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-vcs-stash-message", "Stash message"));
        ui.add(
            crate::controls::floor_singleline(ui, &mut panel.stash_message)
                .desired_width(220.0)
                .hint_text(tr!("ed-vcs-optional", "Optional")),
        )
        .labelled_by(label.id);
        if ui
            .add_enabled(
                status.changed_count() > 0 && status.head.is_some(),
                egui::Button::new(tr!("ed-vcs-stash-changes", "Stash changes")),
            )
            .on_hover_text(tr!(
                "ed-vcs-set-the-uncommitted-changes-aside",
                "Set the project's uncommitted changes aside, new files included; the files return to the last commit"
            ))
            .clicked()
        {
            panel.pending.push(Op::StashPush);
        }
    });
    ui.separator();
    if panel.stashes.is_empty() {
        ui.weak(tr!("ed-vcs-no-stashed-changes", "No stashed changes."));
        return;
    }
    let row_height = ui
        .spacing()
        .interact_size
        .y
        .max(ui.text_style_height(&egui::TextStyle::Body) + 4.0);
    let list_height = row_height * 10.0;
    let mut apply_index = None;
    let mut drop_index = None;
    egui::ScrollArea::vertical()
        .id_salt("vcs-stashes")
        .max_height(list_height)
        .show_rows(ui, row_height, panel.stashes.len(), |ui, range| {
            for entry in &panel.stashes[range] {
                ui.horizontal(|ui| {
                    ui.monospace(entry.index.to_string());
                    ui.label(entry.message.as_str());
                    ui.weak(entry.date.as_str());
                    if ui
                        .button(tr!("ed-vcs-apply", "Apply"))
                        .on_hover_text(tr!(
                            "ed-vcs-bring-back-stash-entry",
                            "Bring back stash entry { $index }; it stays in the list",
                            index = entry.index
                        ))
                        .clicked()
                    {
                        apply_index = Some(entry.index);
                    }
                    if ui
                        .button(tr!("ed-vcs-drop", "Drop…"))
                        .on_hover_text(tr!(
                            "ed-vcs-delete-stash-entry",
                            "Delete stash entry { $index }",
                            index = entry.index
                        ))
                        .clicked()
                    {
                        drop_index = Some(entry.index);
                    }
                });
            }
        });
    if let Some(index) = apply_index {
        panel.pending.push(Op::StashApply(index));
    }
    if let Some(index) = drop_index {
        panel.confirm_drop = Some(index);
    }
    if let Some(index) = panel.confirm_drop {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(tr!(
                "ed-vcs-drop-stash-entry-this-cannot",
                "Drop stash entry { $index }? Its changes are lost. This cannot be undone.",
                index = index
            ));
            ui.horizontal(|ui| {
                if ui.button(tr!("ed-vcs-drop-confirm", "Drop")).clicked() {
                    panel.pending.push(Op::StashDrop(index));
                }
                if ui.button(tr!("ed-vcs-cancel", "Cancel")).clicked() {
                    panel.confirm_drop = None;
                }
            });
        });
    }
}
