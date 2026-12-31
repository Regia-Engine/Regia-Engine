// SPDX-License-Identifier: MPL-2.0
//! Agent surface of revision control (ADR-7837, `book/agents/revision-control.md`):
//! `editor.vcs_status`, `editor.vcs_stage`, `editor.vcs_unstage`, `editor.vcs_discard`,
//! `editor.vcs_commit`, `editor.vcs_diff`, `editor.vcs_log`, `editor.vcs_branch`, `editor.vcs_setup`,
//! `editor.vcs_amend`, `editor.vcs_stash`, `editor.vcs_fetch`, `editor.vcs_pull` and
//! `editor.vcs_push`. The panel's controls call the same functions
//! ([`stage`], [`commit`], [`set_up`], ...).

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError, UNSUPPORTED};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::World;
use serde_json::{Value, json};

use super::{RevisionControl as _, VcsError, VcsState};
use crate::viewport_agent::Handler;

/// Every error code the methods answer (the book page lists them).
pub const ERROR_CODES: &[&str] = &[
    "no_project",
    "no_revision_control",
    "git_not_found",
    "git_failed",
    "invalid_path",
    "nothing_staged",
    "empty_message",
    "conflicts",
    "confirm_required",
    "validation_failed",
    "validation_warnings",
    "invalid_branch",
    "unknown_branch",
    "branch_exists",
    "dirty_tree",
    "invalid_action",
    "already_set_up",
    "invalid_identity",
    "no_identity",
    "branch_current",
    "not_merged",
    "merge_conflicts",
    "no_commits",
    "nothing_to_stash",
    "stash_not_found",
    "dirty_conflict",
    "push_rejected",
    "not_fast_forward",
    "auth_failed",
    "cancelled",
    "remote_busy",
];

/// History rows `editor.vcs_log` answers when `limit` is absent.
pub const DEFAULT_LOG_LIMIT: usize = 100;

const PATHS_PARAM: ParamSchema = ParamSchema {
    name: "paths",
    kind: "array",
    required: true,
    description: "Project-relative paths (`/`-separated), as editor.vcs_status lists them.",
};

const CONFIRM_PARAM: ParamSchema = ParamSchema {
    name: "confirm",
    kind: "boolean",
    required: false,
    description: "Must be true for the actions that change history or drop changes (the panel's confirmation).",
};

/// The fourteen methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.vcs_status",
                tool: "vcs_status",
                description: "Revision-control status of the project (git): the branch, every changed, untracked, ignored and conflicted path with its badge state, the Staged and Changes lists, and the background poll counters. A project outside a git work tree answers state no_revision_control.",
                params: &[],
                result: "{ state, system, branch, detached, head, files: [{ path, orig_path, state, staged, unstaged }], staged: [path], unstaged: [path], changed, polls_started, polls_finished, error }",
                mutating: false,
                permission: Permission::Read,
            },
            status_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_stage",
                tool: "vcs_stage",
                description: "Stages paths (new, changed and deleted files alike): the panel's Stage.",
                params: &[PATHS_PARAM],
                result: "{ staged: [path], unstaged: [path] }",
                mutating: true,
                permission: Permission::Assets,
            },
            stage_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_unstage",
                tool: "vcs_unstage",
                description: "Takes paths out of the index; their working-tree changes stay: the panel's Unstage.",
                params: &[PATHS_PARAM],
                result: "{ staged: [path], unstaged: [path] }",
                mutating: true,
                permission: Permission::Assets,
            },
            unstage_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_discard",
                tool: "vcs_discard",
                description: "Drops the unstaged changes of paths: tracked files return to their staged (or committed) contents, untracked files are deleted. Needs confirm: true (the panel's confirmation). Staged changes stay; unstage first to drop them too.",
                params: &[
                    PATHS_PARAM,
                    ParamSchema {
                        name: "confirm",
                        kind: "boolean",
                        required: true,
                        description: "Must be true: discarding cannot be undone.",
                    },
                ],
                result: "{ discarded: [path], staged: [path], unstaged: [path] }",
                mutating: true,
                permission: Permission::Assets,
            },
            discard_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_commit",
                tool: "vcs_commit",
                description: "Validates the staged assets (the project's validators, as Validate runs them), then commits the staged changes with message. A validation error refuses the commit (validation_failed; the report goes to the Problems panel); warnings refuse it with validation_warnings unless allow_warnings is true. paths, when given, are staged first.",
                params: &[
                    ParamSchema {
                        name: "message",
                        kind: "string",
                        required: true,
                        description: "The commit message.",
                    },
                    ParamSchema {
                        name: "paths",
                        kind: "array",
                        required: false,
                        description: "Paths to stage before committing.",
                    },
                    ParamSchema {
                        name: "allow_warnings",
                        kind: "boolean",
                        required: false,
                        description: "Commit even when validation reports warnings (the panel's Commit anyway).",
                    },
                ],
                result: "{ commit, validated: [path], warnings: [string] }",
                mutating: true,
                permission: Permission::Assets,
            },
            commit_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_diff",
                tool: "vcs_diff",
                description: "The diff of one path: staged (index against HEAD) or unstaged (working tree against the index; an untracked file shows as all new). kind is text (unified diff), binary (sizes before and after) or unchanged.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "Project-relative path.",
                    },
                    ParamSchema {
                        name: "staged",
                        kind: "boolean",
                        required: false,
                        description: "Diff the staged change (default false: the unstaged one).",
                    },
                ],
                result: "{ path, staged, kind, text, old_size, new_size, truncated }",
                mutating: false,
                permission: Permission::Read,
            },
            diff_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_log",
                tool: "vcs_log",
                description: "History, newest first: of the project, or of one path following renames (the Content Browser's Show history). The panel's History tab shows the same rows.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "A project path: that file's history.",
                    },
                    ParamSchema {
                        name: "limit",
                        kind: "integer",
                        required: false,
                        description: "Rows at most (default 100, at most 500).",
                    },
                    ParamSchema {
                        name: "open",
                        kind: "boolean",
                        required: false,
                        description: "Also show it in the Revision Control window's History tab.",
                    },
                ],
                result: "{ path, entries: [{ id, author, email, date, summary }] }",
                mutating: false,
                permission: Permission::Read,
            },
            log_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_branch",
                tool: "vcs_branch",
                description: "Branches: list, switch (refused with dirty_tree while tracked files have changes), create (at HEAD; switches to it unless switch is false), delete (another branch; refused with not_merged when its commits are not in the current branch, unless force) or merge (another branch into the current one; a merge that stops on conflicts is undone and answers merge_conflicts). delete and merge need confirm: true.",
                params: &[
                    ParamSchema {
                        name: "action",
                        kind: "string",
                        required: true,
                        description: "list | switch | create | delete | merge.",
                    },
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: false,
                        description: "The branch (switch, create, delete, merge).",
                    },
                    ParamSchema {
                        name: "switch",
                        kind: "boolean",
                        required: false,
                        description: "create: switch to the new branch (default true).",
                    },
                    CONFIRM_PARAM,
                    ParamSchema {
                        name: "force",
                        kind: "boolean",
                        required: false,
                        description: "delete: delete even when its commits are not in the current branch (they are lost).",
                    },
                ],
                result: "{ current, branches: [string], merge? }",
                mutating: true,
                permission: Permission::Assets,
            },
            branch_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_setup",
                tool: "vcs_setup",
                description: "Sets up revision control for a project that is not in a git work tree: initializes a repository in the project directory, adds the missing ignore rules (build output, per-user editor state) to .gitignore and the git LFS lockable lines for the binary formats to .gitattributes, enables git LFS when it is installed, and commits everything not ignored. author_name and author_email, when given, go into the new repository's configuration first (needed when git has no identity).",
                params: &[
                    ParamSchema {
                        name: "author_name",
                        kind: "string",
                        required: false,
                        description: "user.name for the new repository (with author_email).",
                    },
                    ParamSchema {
                        name: "author_email",
                        kind: "string",
                        required: false,
                        description: "user.email for the new repository (with author_name).",
                    },
                ],
                result: "{ root, ignore_added: [string], attributes_added: [string], lfs, commit, committed }",
                mutating: true,
                permission: Permission::Assets,
            },
            setup_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_amend",
                tool: "vcs_amend",
                description: "Replaces the last commit with one holding its changes plus the staged ones, validated as editor.vcs_commit validates; message replaces its message (absent: the old message stays). Needs confirm: true.",
                params: &[
                    ParamSchema {
                        name: "message",
                        kind: "string",
                        required: false,
                        description: "The new commit message (default: keep the old one).",
                    },
                    ParamSchema {
                        name: "paths",
                        kind: "array",
                        required: false,
                        description: "Paths to stage before amending.",
                    },
                    ParamSchema {
                        name: "allow_warnings",
                        kind: "boolean",
                        required: false,
                        description: "Amend even when validation reports warnings.",
                    },
                    ParamSchema {
                        name: "confirm",
                        kind: "boolean",
                        required: true,
                        description: "Must be true: amending rewrites the last commit.",
                    },
                ],
                result: "{ commit, validated: [path], warnings: [string] }",
                mutating: true,
                permission: Permission::Assets,
            },
            amend_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_stash",
                tool: "vcs_stash",
                description: "The stash: list, push (sets the project's uncommitted changes, untracked files included, aside; the tree returns to HEAD), apply (brings an entry back; it stays listed; refused with dirty_tree while tracked files have changes) or drop (deletes an entry; needs confirm: true). The open level reloads when its file changed (asking first when it has unsaved edits).",
                params: &[
                    ParamSchema {
                        name: "action",
                        kind: "string",
                        required: true,
                        description: "list | push | apply | drop.",
                    },
                    ParamSchema {
                        name: "message",
                        kind: "string",
                        required: false,
                        description: "push: the entry's message.",
                    },
                    ParamSchema {
                        name: "index",
                        kind: "integer",
                        required: false,
                        description: "apply, drop: the entry (0 is the newest; editor.vcs_stash { action: \"list\" } lists them).",
                    },
                    CONFIRM_PARAM,
                ],
                result: "{ stashes: [{ index, id, message, date }], entry? }",
                mutating: true,
                permission: Permission::Assets,
            },
            stash_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_fetch",
                tool: "vcs_fetch",
                description: "Starts git fetch --prune as a cancellable job. Answers { job, op } at once. Progress and errors are agent.job_status (message fetching, then done). A second fetch, pull or push while one runs is remote_busy.",
                params: &[],
                result: "{ job, op }",
                mutating: true,
                permission: Permission::Assets,
            },
            fetch_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_pull",
                tool: "vcs_pull",
                description: "Starts a fast-forward pull (git fetch, then git merge --ff-only) as a cancellable job. A work tree with unignored changes is refused with dirty_conflict before either step runs. Answers { job, op } at once. A history that cannot fast-forward is not_fast_forward.",
                params: &[],
                result: "{ job, op }",
                mutating: true,
                permission: Permission::Assets,
            },
            pull_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vcs_push",
                tool: "vcs_push",
                description: "Starts git push as a cancellable job. Uncommitted files are not part of the push. A rejected or non-fast-forward push is push_rejected. Answers { job, op } at once. Missing credentials are auth_failed (git is not prompted).",
                params: &[],
                result: "{ job, op }",
                mutating: true,
                permission: Permission::Assets,
            },
            push_method as Handler,
        ),
    ]
}

fn fetch_method(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    remote_start(world, super::remote::RemoteKind::Fetch)
}

fn pull_method(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    remote_start(world, super::remote::RemoteKind::Pull)
}

fn push_method(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    remote_start(world, super::remote::RemoteKind::Push)
}

fn remote_start(world: &mut World, kind: super::remote::RemoteKind) -> Result<Value, RpcError> {
    match super::remote::start(world, kind) {
        Ok(id) => Ok(json!({ "job": id, "op": kind.name() })),
        Err(error) => Err(rpc_error(&error)),
    }
}

/// The protocol error of a revision-control failure.
#[must_use]
pub fn rpc_error(error: &VcsError) -> RpcError {
    let (code, hint) = match error.code {
        "no_project" => (UNSUPPORTED, "open a project first (editor.open_project)"),
        "no_revision_control" => (
            UNSUPPORTED,
            "the project is not in a git work tree; set it up with editor.vcs_setup",
        ),
        "already_set_up" => (UNSUPPORTED, "the project already has revision control"),
        "no_identity" => (
            UNSUPPORTED,
            "pass author_name and author_email, or set git's user.name and user.email",
        ),
        "stash_not_found" => (
            NOT_FOUND,
            "editor.vcs_stash { action: \"list\" } lists the entries",
        ),
        "not_merged" => (
            UNSUPPORTED,
            "merge it first, or pass force: true to lose its commits",
        ),
        "merge_conflicts" => (UNSUPPORTED, "resolve the conflicts with git"),
        "git_not_found" => (UNSUPPORTED, "install git, or set the preference vcs.git_command"),
        "unknown_branch" => (
            NOT_FOUND,
            "editor.vcs_branch { action: \"list\" } lists the branches",
        ),
        "invalid_path" | "invalid_branch" | "invalid_action" | "confirm_required" | "empty_message"
        | "invalid_identity" => (INVALID_PARAMS, "check the parameters against the method's schema"),
        "validation_failed" => (
            UNSUPPORTED,
            "fix the errors the Problems panel lists, then commit again",
        ),
        "validation_warnings" => (UNSUPPORTED, "fix the warnings, or pass allow_warnings: true"),
        "dirty_tree" => (UNSUPPORTED, "commit, stash or discard the changes first"),
        "dirty_conflict" => (UNSUPPORTED, "commit, stash or discard the changes first"),
        "push_rejected" => (
            UNSUPPORTED,
            "the remote refused the push; fetch and reconcile, then push again",
        ),
        "not_fast_forward" => (
            UNSUPPORTED,
            "the histories diverged; fetch and reconcile before pulling",
        ),
        "auth_failed" => (
            UNSUPPORTED,
            "git could not authenticate; its own credentials apply, and the editor does not prompt",
        ),
        "cancelled" => (
            UNSUPPORTED,
            "the job was cancelled before it changed the work tree",
        ),
        "remote_busy" => (UNSUPPORTED, "wait for the running fetch, pull or push to finish"),
        _ => (UNSUPPORTED, "see the message"),
    };
    RpcError::new(code, error.code, error.message.clone(), hint)
}

fn paths_param(params: &Value) -> Result<Vec<String>, VcsError> {
    let items = params
        .get("paths")
        .and_then(Value::as_array)
        .ok_or_else(|| VcsError::new("invalid_path", "`paths` (array of project paths) is required"))?;
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| VcsError::new("invalid_path", format!("{item} is not a path string")))
        })
        .collect()
}

/// The status as the protocol answers it.
#[must_use]
pub fn status_json(world: &World, state: &VcsState) -> Value {
    let counters = world.get_resource::<super::VcsStatus>();
    let (started, finished) = counters.map_or((0, 0), |c| (c.polls_started, c.polls_finished));
    match state {
        VcsState::Ready(status) => json!({
            "state": state.name(),
            "system": "git",
            "branch": status.branch,
            "detached": status.detached,
            "head": status.head,
            "files": status.files.iter().map(super::FileStatus::to_json).collect::<Vec<_>>(),
            "staged": status.staged().map(|f| f.path.clone()).collect::<Vec<_>>(),
            "unstaged": status.unstaged().map(|f| f.path.clone()).collect::<Vec<_>>(),
            "changed": status.changed_count(),
            "polls_started": started,
            "polls_finished": finished,
            "error": Value::Null,
        }),
        VcsState::Unavailable(error) => json!({
            "state": state.name(),
            "system": "git",
            "error": { "code": error.code, "message": error.message },
            "polls_started": started,
            "polls_finished": finished,
        }),
        _ => json!({
            "state": state.name(),
            "system": Value::Null,
            "error": Value::Null,
            "polls_started": started,
            "polls_finished": finished,
        }),
    }
}

fn lists(world: &mut World) -> Value {
    match super::refresh_now(world) {
        VcsState::Ready(status) => json!({
            "staged": status.staged().map(|f| f.path.clone()).collect::<Vec<_>>(),
            "unstaged": status.unstaged().map(|f| f.path.clone()).collect::<Vec<_>>(),
        }),
        _ => json!({ "staged": [], "unstaged": [] }),
    }
}

/// Stages `paths` and refreshes the badges.
///
/// # Errors
/// See [`super::RevisionControl::stage`].
pub fn stage(world: &mut World, paths: &[String]) -> Result<(), VcsError> {
    let result = super::driver(world)?.stage(paths);
    super::refresh_now(world);
    result
}

/// Unstages `paths` and refreshes the badges.
///
/// # Errors
/// See [`super::RevisionControl::unstage`].
pub fn unstage(world: &mut World, paths: &[String]) -> Result<(), VcsError> {
    let result = super::driver(world)?.unstage(paths);
    super::refresh_now(world);
    result
}

/// Discards the unstaged changes of `paths`, refreshes the badges and the content index.
///
/// # Errors
/// See [`super::RevisionControl::discard`].
pub fn discard(world: &mut World, paths: &[String]) -> Result<Vec<String>, VcsError> {
    let result = super::driver(world)?.discard(paths);
    if result.as_ref().is_ok_and(|done| !done.is_empty()) {
        crate::content_index::invalidate(world);
    }
    super::refresh_now(world);
    result
}

/// What pre-commit validation found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitCheck {
    /// Staged assets that were validated.
    pub validated: Vec<String>,
    /// `asset: validator: message` per failure.
    pub errors: Vec<String>,
    /// `asset: message` per warning.
    pub warnings: Vec<String>,
}

/// Validates the staged files that are assets of the loaded registry with the project's rules
/// (`config/validation.ron`), as the Content Browser's Validate does. The report goes to the
/// Problems panel when it found anything. Nothing is validated when no registry is loaded.
#[must_use]
pub fn check_staged(world: &mut World, staged: &[String]) -> CommitCheck {
    use regia_asset_pipeline::validators::{
        Outcome, RunSettings, Scope, Severity, Trigger, ValidatorRegistry,
    };
    let _span = tracing::info_span!("vcs_commit_validation", paths = staged.len()).entered();
    let mut check = CommitCheck::default();
    let Some(set) = crate::asset_panels::registry_set(world) else {
        return check;
    };
    let file = match crate::asset_panels::project_rules(world) {
        Ok(file) => file,
        Err(error) => {
            check.errors.push(format!("config/validation.ron: {error}"));
            return check;
        }
    };
    let mut registry = ValidatorRegistry::with_rules(&file);
    crate::extension::validators::add_enabled(world, &mut registry);
    // The set names registry assets relative to `assets/` and some rows by project path: both.
    let mut scope: Vec<String> = staged.to_vec();
    scope.extend(
        staged
            .iter()
            .filter_map(|p| p.strip_prefix("assets/").map(str::to_string)),
    );
    let settings = RunSettings {
        scope: Scope::Changed(scope),
        trigger: Trigger::Manual,
        exclude: file.exclude.clone(),
        ..RunSettings::default()
    };
    let report = registry.run_with(&set, &settings);
    let mut validated: Vec<String> = report.results.iter().map(|r| r.asset.clone()).collect();
    validated.sort();
    validated.dedup();
    check.validated = validated;
    for result in &report.results {
        if result.outcome == Outcome::Fail {
            let why = result
                .findings
                .iter()
                .find(|f| f.severity == Severity::Error)
                .map(|f| f.text.clone())
                .or_else(|| result.messages.first().cloned())
                .unwrap_or_else(|| "failed".to_string());
            check
                .errors
                .push(format!("{}: {}: {why}", result.asset, result.validator));
        }
        for finding in result.findings.iter().filter(|f| f.severity == Severity::Warning) {
            check.warnings.push(format!("{}: {}", result.asset, finding.text));
        }
    }
    if !check.errors.is_empty() || !check.warnings.is_empty() {
        world
            .get_resource_or_insert_with(crate::asset_panels::AssetPanels::default)
            .problems
            .set_report(report);
    }
    check
}

/// Errors block (`validation_failed`); warnings block (`validation_warnings`) unless
/// `allow_warnings`. `what` names the operation in the message.
fn gate_check(check: &CommitCheck, allow_warnings: bool, what: &str) -> Result<(), VcsError> {
    if !check.errors.is_empty() {
        return Err(VcsError::new(
            "validation_failed",
            format!(
                "validation failed; the {what} was not made (details in the Problems panel): {}",
                check.errors.join("; ")
            ),
        ));
    }
    if !check.warnings.is_empty() && !allow_warnings {
        return Err(VcsError::new(
            "validation_warnings",
            format!("validation reported warnings: {}", check.warnings.join("; ")),
        ));
    }
    Ok(())
}

/// Validates the staged assets, then commits. Errors block (`validation_failed`); warnings block
/// (`validation_warnings`) unless `allow_warnings`.
///
/// # Errors
/// The validation codes, or see [`super::RevisionControl::commit`].
pub fn commit(
    world: &mut World,
    message: &str,
    allow_warnings: bool,
) -> Result<(String, CommitCheck), VcsError> {
    let driver = super::driver(world)?;
    if message.trim().is_empty() {
        return Err(VcsError::new("empty_message", "a commit needs a message"));
    }
    let status = driver.status()?;
    let staged: Vec<String> = status
        .staged()
        .filter(|f| f.staged != super::Change::Deleted)
        .map(|f| f.path.clone())
        .collect();
    let check = check_staged(world, &staged);
    gate_check(&check, allow_warnings, "commit")?;
    let result = driver.commit(message);
    super::refresh_now(world);
    if result.is_ok() {
        // The committed files the user still locks are offered for unlock (ADR-7864).
        super::locks::note_committed(world, &staged);
    }
    result.map(|id| (id, check))
}

fn status_method(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let state = super::refresh_now(world);
    Ok(status_json(world, &state))
}

fn stage_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let paths = paths_param(params).map_err(|e| rpc_error(&e))?;
    stage(world, &paths).map_err(|e| rpc_error(&e))?;
    Ok(lists(world))
}

fn unstage_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let paths = paths_param(params).map_err(|e| rpc_error(&e))?;
    unstage(world, &paths).map_err(|e| rpc_error(&e))?;
    Ok(lists(world))
}

fn discard_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let paths = paths_param(params).map_err(|e| rpc_error(&e))?;
    if params.get("confirm").and_then(Value::as_bool) != Some(true) {
        return Err(rpc_error(&VcsError::new(
            "confirm_required",
            "discarding cannot be undone: pass confirm: true",
        )));
    }
    let discarded = discard(world, &paths).map_err(|e| rpc_error(&e))?;
    let mut answer = lists(world);
    answer["discarded"] = json!(discarded);
    Ok(answer)
}

fn commit_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| rpc_error(&VcsError::new("empty_message", "`message` (string) is required")))?;
    if params.get("paths").is_some() {
        let paths = paths_param(params).map_err(|e| rpc_error(&e))?;
        stage(world, &paths).map_err(|e| rpc_error(&e))?;
    }
    let allow = params
        .get("allow_warnings")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (id, check) = commit(world, message, allow).map_err(|e| rpc_error(&e))?;
    Ok(json!({
        "commit": id,
        "validated": check.validated,
        "warnings": check.warnings,
    }))
}

fn diff_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| rpc_error(&VcsError::new("invalid_path", "`path` (string) is required")))?;
    let staged = params.get("staged").and_then(Value::as_bool).unwrap_or(false);
    let diff = super::driver(world)
        .and_then(|d| d.diff(path, staged))
        .map_err(|e| rpc_error(&e))?;
    Ok(diff.to_json())
}

fn log_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params.get("path").and_then(Value::as_str).map(str::to_string);
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_LOG_LIMIT, |n| {
            usize::try_from(n).unwrap_or(super::git::LOG_LIMIT_MAX)
        });
    let entries = super::driver(world)
        .and_then(|d| d.log(path.as_deref(), limit))
        .map_err(|e| rpc_error(&e))?;
    if params.get("open").and_then(Value::as_bool) == Some(true) {
        super::panel::show_history(world, path.as_deref());
    }
    Ok(json!({
        "path": path,
        "entries": entries.iter().map(super::LogEntry::to_json).collect::<Vec<_>>(),
    }))
}

/// After an operation that rewrote files in the work tree (switch, merge, stash): the browser
/// rescans, the badges refresh, and the open level reloads when its file changed (asking first
/// when it has unsaved edits, [`crate::asset_watch::on_level_changed`]).
pub fn after_tree_change(world: &mut World) {
    crate::content_index::invalidate(world);
    super::refresh_now(world);
    let level = world
        .get_resource::<crate::level_io::OpenLevel>()
        .and_then(|open| open.path.clone());
    if let Some(path) = level {
        crate::asset_watch::on_level_changed(world, &path);
    }
}

/// `editor.vcs_branch` and the panel's branch controls. `delete` and `merge` are the caller's
/// confirmed actions; `force` deletes a branch whose commits are not in the current one.
///
/// # Errors
/// `invalid_action`, or see [`super::RevisionControl::switch_branch`],
/// [`super::RevisionControl::create_branch`], [`super::RevisionControl::delete_branch`] and
/// [`super::RevisionControl::merge_branch`].
pub fn branch(
    world: &mut World,
    action: &str,
    name: Option<&str>,
    switch: bool,
) -> Result<super::Branches, VcsError> {
    branch_with(world, action, name, switch, false).map(|(branches, _)| branches)
}

/// [`branch`] with the `force` flag of `delete`, answering the merge outcome of `merge`.
///
/// # Errors
/// See [`branch`].
pub fn branch_with(
    world: &mut World,
    action: &str,
    name: Option<&str>,
    switch: bool,
    force: bool,
) -> Result<(super::Branches, Option<super::MergeOutcome>), VcsError> {
    let driver = super::driver(world)?;
    let need_name = || name.ok_or_else(|| VcsError::new("invalid_branch", "`name` is required"));
    let mut merged = None;
    let changed = match action {
        "list" => false,
        "switch" => {
            driver.switch_branch(need_name()?)?;
            true
        }
        "create" => {
            driver.create_branch(need_name()?, switch)?;
            switch
        }
        "delete" => {
            driver.delete_branch(need_name()?, force)?;
            false
        }
        "merge" => {
            let outcome = driver.merge_branch(need_name()?)?;
            let changed = !outcome.up_to_date;
            merged = Some(outcome);
            changed
        }
        other => {
            return Err(VcsError::new(
                "invalid_action",
                format!("action {other:?}: use list, switch, create, delete or merge"),
            ));
        }
    };
    if changed {
        // A switch or merge can change every file.
        after_tree_change(world);
    }
    Ok((driver.branches()?, merged))
}

/// A present parameter of the wrong JSON type is refused, not read as absent.
fn typed<'a, T>(
    params: &'a Value,
    key: &str,
    expected: &str,
    read: impl Fn(&'a Value) -> Option<T>,
) -> Result<Option<T>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => read(value)
            .map(Some)
            .ok_or_else(|| RpcError::wrong_type(key, expected)),
    }
}

fn confirmed(params: &Value, what: &str) -> Result<(), RpcError> {
    if typed(params, "confirm", "a boolean", Value::as_bool)? == Some(true) {
        Ok(())
    } else {
        Err(rpc_error(&VcsError::new(
            "confirm_required",
            format!("{what}: pass confirm: true"),
        )))
    }
}

fn branch_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = typed(params, "action", "a string", Value::as_str)?.unwrap_or("list");
    let name = typed(params, "name", "a string", Value::as_str)?;
    let switch = typed(params, "switch", "a boolean", Value::as_bool)?.unwrap_or(true);
    let force = typed(params, "force", "a boolean", Value::as_bool)?.unwrap_or(false);
    match action {
        "delete" => confirmed(params, "deleting a branch cannot be undone from the editor")?,
        "merge" => confirmed(params, "merging changes the current branch")?,
        _ => {}
    }
    let (branches, merged) = branch_with(world, action, name, switch, force).map_err(|e| rpc_error(&e))?;
    let mut answer = json!({ "current": branches.current, "branches": branches.list });
    if let Some(outcome) = merged {
        answer["merge"] = json!({
            "head": outcome.head,
            "up_to_date": outcome.up_to_date,
            "fast_forward": outcome.fast_forward,
        });
    }
    Ok(answer)
}

/// Sets up revision control for the open project ([`super::setup::set_up`]), then refreshes the
/// badges and the lock support.
///
/// # Errors
/// `no_project`, or see [`super::setup::set_up`].
pub fn set_up(
    world: &mut World,
    identity: Option<&super::setup::Identity>,
) -> Result<super::setup::SetupReport, VcsError> {
    let root = super::project_root(world).ok_or_else(|| VcsError::new("no_project", "no project is open"))?;
    let result = super::setup::set_up(&root, &super::git_program(world), identity);
    crate::content_index::invalidate(world);
    super::refresh_now(world);
    super::locks::request_refresh(world);
    result
}

fn setup_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = typed(params, "author_name", "a string", Value::as_str)?;
    let email = typed(params, "author_email", "a string", Value::as_str)?;
    let identity = match (name, email) {
        (None, None) => None,
        (Some(name), Some(email)) => Some(super::setup::Identity {
            name: name.to_string(),
            email: email.to_string(),
        }),
        _ => {
            return Err(rpc_error(&VcsError::new(
                "invalid_identity",
                "give author_name and author_email together",
            )));
        }
    };
    let report = set_up(world, identity.as_ref()).map_err(|e| rpc_error(&e))?;
    Ok(report.to_json())
}

/// Validates the staged assets as [`commit`] does, then amends the last commit (`message`
/// `None` keeps its message).
///
/// # Errors
/// The validation codes, or see [`super::RevisionControl::amend`].
pub fn amend(
    world: &mut World,
    message: Option<&str>,
    allow_warnings: bool,
) -> Result<(String, CommitCheck), VcsError> {
    let driver = super::driver(world)?;
    if message.is_some_and(|m| m.trim().is_empty()) {
        return Err(VcsError::new(
            "empty_message",
            "the new message is empty: leave it out to keep the old one",
        ));
    }
    let status = driver.status()?;
    let staged: Vec<String> = status
        .staged()
        .filter(|f| f.staged != super::Change::Deleted)
        .map(|f| f.path.clone())
        .collect();
    let check = check_staged(world, &staged);
    gate_check(&check, allow_warnings, "amended commit")?;
    let result = driver.amend(message);
    super::refresh_now(world);
    if result.is_ok() {
        super::locks::note_committed(world, &staged);
    }
    result.map(|id| (id, check))
}

fn amend_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let message = typed(params, "message", "a string", Value::as_str)?;
    let allow = typed(params, "allow_warnings", "a boolean", Value::as_bool)?.unwrap_or(false);
    confirmed(params, "amending rewrites the last commit")?;
    if message.is_some_and(|m| m.trim().is_empty()) {
        return Err(rpc_error(&VcsError::new(
            "empty_message",
            "the new message is empty: leave it out to keep the old one",
        )));
    }
    if params.get("paths").is_some_and(|v| !v.is_null()) {
        let paths = paths_param(params).map_err(|e| rpc_error(&e))?;
        stage(world, &paths).map_err(|e| rpc_error(&e))?;
    }
    let (id, check) = amend(world, message, allow).map_err(|e| rpc_error(&e))?;
    Ok(json!({
        "commit": id,
        "validated": check.validated,
        "warnings": check.warnings,
    }))
}

/// The stash entries, newest first.
///
/// # Errors
/// See [`super::RevisionControl::stash_list`].
pub fn stash_list(world: &World) -> Result<Vec<super::StashEntry>, VcsError> {
    super::driver(world)?.stash_list()
}

/// Sets the project's uncommitted changes aside, then follows the tree change.
///
/// # Errors
/// See [`super::RevisionControl::stash_push`].
pub fn stash_push(world: &mut World, message: &str) -> Result<super::StashEntry, VcsError> {
    let result = super::driver(world)?.stash_push(message);
    if result.is_ok() {
        after_tree_change(world);
    }
    result
}

/// Brings stash entry `index` back, then follows the tree change. Conflicts and other git
/// failures can leave files partially restored, so they refresh the editor too.
///
/// # Errors
/// See [`super::RevisionControl::stash_apply`].
pub fn stash_apply(world: &mut World, index: usize) -> Result<(), VcsError> {
    let result = super::driver(world)?.stash_apply(index);
    let tree_changed = match &result {
        Ok(()) => true,
        Err(error) => error.code == "merge_conflicts" || error.code == "git_failed",
    };
    if tree_changed {
        after_tree_change(world);
    }
    result
}

/// Deletes stash entry `index`.
///
/// # Errors
/// See [`super::RevisionControl::stash_drop`].
pub fn stash_drop(world: &mut World, index: usize) -> Result<(), VcsError> {
    super::driver(world)?.stash_drop(index)
}

fn stash_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = typed(params, "action", "a string", Value::as_str)?.ok_or_else(|| {
        rpc_error(&VcsError::new(
            "invalid_action",
            "`action` (list, push, apply or drop) is required",
        ))
    })?;
    let index = typed(params, "index", "a non-negative integer", |v| {
        v.as_u64().and_then(|n| usize::try_from(n).ok())
    })?;
    let need_index =
        || index.ok_or_else(|| rpc_error(&VcsError::new("stash_not_found", "`index` (integer) is required")));
    let mut entry = Value::Null;
    match action {
        "list" => {}
        "push" => {
            let message = typed(params, "message", "a string", Value::as_str)?.unwrap_or("");
            let pushed = stash_push(world, message).map_err(|e| rpc_error(&e))?;
            entry = pushed.to_json();
        }
        "apply" => {
            let index = need_index()?;
            let target = stash_list(world)
                .map_err(|e| rpc_error(&e))?
                .into_iter()
                .find(|item| item.index == index);
            stash_apply(world, index).map_err(|e| rpc_error(&e))?;
            if let Some(target) = target {
                entry = target.to_json();
            }
        }
        "drop" => {
            let index = need_index()?;
            confirmed(params, "dropping a stash entry cannot be undone")?;
            let target = stash_list(world)
                .map_err(|e| rpc_error(&e))?
                .into_iter()
                .find(|item| item.index == index);
            stash_drop(world, index).map_err(|e| rpc_error(&e))?;
            if let Some(target) = target {
                entry = target.to_json();
            }
        }
        other => {
            return Err(rpc_error(&VcsError::new(
                "invalid_action",
                format!("action {other:?}: use list, push, apply or drop"),
            )));
        }
    }
    let stashes = stash_list(world).map_err(|e| rpc_error(&e))?;
    let mut answer = json!({
        "stashes": stashes.iter().map(super::StashEntry::to_json).collect::<Vec<_>>(),
    });
    if !entry.is_null() {
        answer["entry"] = entry;
    }
    Ok(answer)
}
