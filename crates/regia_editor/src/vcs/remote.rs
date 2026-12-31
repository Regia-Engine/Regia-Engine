// SPDX-License-Identifier: MPL-2.0
//! Fetch, pull and push for the Revision Control window (KI-ED-062).
//!
//! Each operation is one cancellable job (`vcs:<n>`) on a worker thread. The window shows the
//! same progress line `agent.job_status` reports, and a failure uses the same code and message
//! on the job and on the window's result line. A pull while the work tree has uncommitted
//! changes (anything that is not ignored) is refused with `dirty_conflict` before it
//! contacts the server. Fetch still runs. Push runs `git push` (uncommitted files are not in the
//! push). A pull is `git fetch` and then `git merge --ff-only`. A cancel ends a git that is talking
//! to the server; it never interrupts the merge, which writes the work tree.
//!
//! Git calls set `GIT_TERMINAL_PROMPT=0` (every git call) and `GIT_SSH_COMMAND=ssh -o BatchMode=yes`
//! so a missing credential fails instead of prompting.
//!
//! Tests install a [`FakeRemote`]: no network, a delay gate, a dirty-conflict flag and a scripted
//! failure. The production path is used only when no fake is installed.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

use regia_agent::jobs::{JobHandle, JobRegistry};
use regia_ecs::prelude::*;
use serde_json::json;

use super::{GitDriver, VcsError};

/// Which remote operation a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteKind {
    /// `git fetch --prune`.
    Fetch,
    /// `git fetch`, then `git merge --ff-only @{upstream}`; refused when the work tree is dirty.
    Pull,
    /// `git push`.
    Push,
}

impl RemoteKind {
    /// The protocol name (`fetch`, `pull`, `push`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Pull => "pull",
            Self::Push => "push",
        }
    }

    /// The progress line shown while the job runs.
    #[must_use]
    pub fn progress(self) -> &'static str {
        match self {
            Self::Fetch => "fetching",
            Self::Pull => "pulling",
            Self::Push => "pushing",
        }
    }
}

/// Knobs a test flips between jobs. Shared with the worker.
#[derive(Debug, Clone, Default)]
pub struct FakeControl {
    /// Pull and push fail with `dirty_conflict` and write nothing. Fetch ignores this.
    pub dirty_conflict: bool,
    /// Fail with this code and message after the delay, without writing.
    pub fail: Option<(&'static str, String)>,
    /// Bytes written on success (the file a pull would update).
    pub write: Option<(PathBuf, Vec<u8>)>,
    /// Ahead count copied onto the panel when the job succeeds.
    pub ahead: u32,
    /// Behind count copied onto the panel when the job succeeds.
    pub behind: u32,
    /// Upstream name copied onto the panel when the job succeeds.
    pub upstream: String,
}

/// The half of a fake the worker holds.
#[derive(Clone)]
pub struct FakeRemote {
    entered: Sender<ThreadId>,
    release: Arc<Mutex<Receiver<()>>>,
    control: Arc<Mutex<FakeControl>>,
    applied: Arc<AtomicBool>,
    progress: Arc<Mutex<Vec<String>>>,
}

impl std::fmt::Debug for FakeRemote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeRemote")
    }
}

/// The half of a fake the test holds: the worker's thread id, the release signal, and the knobs.
pub struct FakeRemoteGate {
    /// The worker sends its thread id, then waits for [`FakeRemoteGate::release`].
    pub entered: Receiver<ThreadId>,
    /// One `()` lets the worker leave the delay.
    pub release: Sender<()>,
    /// Shared with the worker. Change it before releasing the delay.
    pub control: Arc<Mutex<FakeControl>>,
    /// Set when a job applies its write. A cancel or a refusal leaves it false.
    pub applied: Arc<AtomicBool>,
    /// Progress lines the worker recorded.
    pub progress: Arc<Mutex<Vec<String>>>,
}

impl FakeRemote {
    /// A fake whose worker blocks until the gate releases it.
    #[must_use]
    pub fn pair() -> (Self, FakeRemoteGate) {
        let (entered_tx, entered_rx) = channel();
        let (release_tx, release_rx) = channel();
        let control = Arc::new(Mutex::new(FakeControl::default()));
        let applied = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(Vec::new()));
        let fake = Self {
            entered: entered_tx,
            release: Arc::new(Mutex::new(release_rx)),
            control: Arc::clone(&control),
            applied: Arc::clone(&applied),
            progress: Arc::clone(&progress),
        };
        let gate = FakeRemoteGate {
            entered: entered_rx,
            release: release_tx,
            control,
            applied,
            progress,
        };
        (fake, gate)
    }
}

/// What the worker decided. Filled before the job is marked finished.
struct RemoteOutcome {
    /// `None` on success.
    code: Option<String>,
    message: String,
    /// Progress line to keep. A failure keeps the in-flight line (`fail` does not clear it).
    line: String,
    ahead: u32,
    behind: u32,
    upstream: String,
    cancelled: bool,
    /// Pull succeeded: refresh open documents from disk.
    reload: bool,
}

impl RemoteOutcome {
    fn failed(code: &str, message: &str, line: &str) -> Self {
        Self {
            code: Some(code.to_string()),
            message: message.to_string(),
            line: line.to_string(),
            ahead: 0,
            behind: 0,
            upstream: String::new(),
            cancelled: false,
            reload: false,
        }
    }

    fn cancelled(line: &str) -> Self {
        Self {
            cancelled: true,
            ..Self::failed("cancelled", "the remote job was cancelled (cancelled)", line)
        }
    }

    fn done(kind: RemoteKind, (ahead, behind, upstream): (u32, u32, String)) -> Self {
        Self {
            code: None,
            message: format!("{} done", kind.name()),
            line: "done".to_string(),
            ahead,
            behind,
            upstream,
            cancelled: false,
            reload: kind == RemoteKind::Pull,
        }
    }
}

struct RemoteInflight {
    id: String,
    handle: JobHandle,
    outcome: Arc<Mutex<Option<RemoteOutcome>>>,
    done: Mutex<Receiver<()>>,
}

impl std::fmt::Debug for RemoteInflight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteInflight").field("id", &self.id).finish()
    }
}

/// The remote-job state (an editor-world resource).
#[derive(Resource, Debug, Default)]
pub struct VcsRemote {
    fake: Option<FakeRemote>,
    inflight: Option<RemoteInflight>,
    /// The progress line, matching `agent.job_status`'s `message`.
    pub line: String,
    /// A job is running.
    pub busy: bool,
    /// The job id while one is running, and of the last job after it ends.
    pub job_id: Option<String>,
    /// `None` until a job fails.
    pub error_code: Option<String>,
    /// The failure message, also copied to the panel notice.
    pub error_message: Option<String>,
    /// Upstream from the last successful job.
    pub upstream: String,
    /// Commits ahead of upstream.
    pub ahead: u32,
    /// Commits behind upstream.
    pub behind: u32,
}

/// Installs `fake` so the next fetch, pull or push does not run git.
pub fn install_fake(world: &mut World, fake: FakeRemote) {
    let mut remote = world.get_resource_or_insert_with(VcsRemote::default);
    remote.fake = Some(fake);
}

/// Starts `kind` on a worker. Answers the job id (`vcs:<n>`).
///
/// # Errors
///
/// `remote_busy` when a job is already running, or a project/git error when no fake is installed
/// and the project is not a work tree. A dirty pull and a scripted failure are job results, not
/// errors from this function: the job exists and reports them.
pub fn start(world: &mut World, kind: RemoteKind) -> Result<String, VcsError> {
    if world.get_resource::<VcsRemote>().is_some_and(|r| r.busy) {
        return Err(VcsError::new(
            "remote_busy",
            "a fetch, pull or push is already running (remote_busy)",
        ));
    }
    let fake = world.get_resource::<VcsRemote>().and_then(|r| r.fake.clone());
    let driver = if fake.is_none() {
        Some(super::driver(world)?)
    } else {
        None
    };
    let line = kind.progress().to_string();
    let (id, handle) = world
        .get_resource_or_insert_with::<JobRegistry>(Default::default)
        .start("vcs", line.clone(), true);
    handle.progress(Some(0.0), line.clone());
    world
        .get_resource_or_insert_with(crate::editor_jobs::EditorJobs::default)
        .register(&id, handle.clone());
    let outcome = Arc::new(Mutex::new(None));
    let (done_tx, done_rx) = channel();
    let outcome_worker = Arc::clone(&outcome);
    let handle_worker = handle.clone();
    let id_worker = id.clone();
    let spawned = std::thread::Builder::new()
        .name("vcs-remote".into())
        .spawn(move || {
            run_job(kind, fake, driver, &handle_worker, &outcome_worker);
            let (line, cancelled, failed) = {
                let slot = outcome_worker.lock().unwrap_or_else(|e| e.into_inner());
                slot.as_ref().map_or((line, false, false), |o| {
                    (o.line.clone(), o.cancelled, o.code.is_some())
                })
            };
            // The line is set before the job ends, so job_status keeps it. A command that ended
            // before a late cancel did its work, so its job is done, not cancelled.
            handle_worker.progress(None, line);
            if cancelled || !failed {
                handle_worker.finish_as(json!({ "job": id_worker, "op": kind.name() }), cancelled);
            }
            let _ = done_tx.send(());
        });
    if let Err(error) = spawned {
        handle.fail("git_failed", format!("could not start the remote job: {error}"));
        return Err(VcsError::new(
            "git_failed",
            format!("could not start the remote job: {error}"),
        ));
    }
    let mut remote = world.get_resource_or_insert_with(VcsRemote::default);
    remote.line = kind.progress().to_string();
    remote.busy = true;
    remote.job_id = Some(id.clone());
    remote.error_code = None;
    remote.error_message = None;
    remote.inflight = Some(RemoteInflight {
        id: id.clone(),
        handle,
        outcome,
        done: Mutex::new(done_rx),
    });
    Ok(id)
}

/// Asks the running job to stop: a git that is talking to the server is ended. A cancelled fetch
/// or pull leaves the files unchanged; a cancelled push may already have reached the server. A
/// command that has ended keeps its result.
pub fn cancel(world: &mut World) {
    if let Some(remote) = world.get_resource::<VcsRemote>()
        && let Some(job) = &remote.inflight
    {
        job.handle.request_cancel();
    }
}

/// Takes a finished job's outcome (tests and the window). `block` waits until the worker has
/// stored it. A job still inside its delay stays running until the delay is released.
pub fn poll_wait(world: &mut World, block: bool) {
    let applied = {
        let Some(mut remote) = world.get_resource_mut::<VcsRemote>() else {
            return;
        };
        let Some(job) = remote.inflight.as_ref() else {
            return;
        };
        let ready = {
            let Ok(rx) = job.done.lock() else {
                return;
            };
            // A worker that died without a signal is ready too: its job must not stay busy.
            if block {
                let _ = rx.recv();
                true
            } else {
                !matches!(rx.try_recv(), Err(TryRecvError::Empty))
            }
        };
        if !ready {
            return;
        }
        let outcome = job
            .outcome
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| {
                let message = "the remote job ended without a result (git_failed)";
                job.handle.fail("git_failed", message);
                RemoteOutcome::failed("git_failed", message, &remote.line)
            });
        remote.inflight = None;
        remote.busy = false;
        remote.line = outcome.line;
        if let Some(code) = &outcome.code {
            remote.error_code = Some(code.clone());
            remote.error_message = Some(outcome.message.clone());
        }
        if outcome.code.is_none() {
            remote.ahead = outcome.ahead;
            remote.behind = outcome.behind;
            remote.upstream = outcome.upstream;
        }
        Some((outcome.code.is_some(), outcome.message, outcome.reload))
    };
    let Some((notice_error, notice, reload)) = applied else {
        return;
    };
    if let Some(mut panel) = world.get_resource_mut::<super::panel::VcsPanel>() {
        if notice_error {
            panel.notice = Some((true, notice));
        } else if !notice.is_empty() {
            panel.notice = Some((false, notice));
        }
    }
    if reload {
        super::agent::after_tree_change(world);
    }
}

/// [`poll_wait`] without waiting.
pub fn poll(world: &mut World) {
    poll_wait(world, false);
}

/// [`poll_wait`] until the worker has finished.
pub fn finish(world: &mut World) {
    poll_wait(world, true);
}

fn run_job(
    kind: RemoteKind,
    fake: Option<FakeRemote>,
    driver: Option<GitDriver>,
    handle: &JobHandle,
    outcome: &Mutex<Option<RemoteOutcome>>,
) {
    let result = if let Some(fake) = fake {
        run_fake(kind, &fake, handle)
    } else if let Some(driver) = driver {
        run_git(kind, &driver, handle)
    } else {
        Err(VcsError::new("no_project", "no project is open"))
    };
    // The outcome is stored before the job is marked, so whoever sees the job ended finds it.
    let store = |value| *outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
    match result {
        Ok(counts) => {
            handle.progress(Some(1.0), "done");
            store(RemoteOutcome::done(kind, counts));
        }
        Err(error) if error.code == "cancelled" => store(RemoteOutcome::cancelled(kind.progress())),
        Err(error) => {
            store(RemoteOutcome::failed(error.code, &error.message, kind.progress()));
            handle.fail(error.code, error.message);
        }
    }
}

fn cancelled_job() -> VcsError {
    VcsError::new("cancelled", "the remote job was cancelled (cancelled)")
}

fn dirty_conflict() -> VcsError {
    VcsError::new(
        "dirty_conflict",
        "uncommitted changes would be overwritten (dirty_conflict)",
    )
}

/// The scripted stand-in: waits at the gate, then answers what the knobs say.
fn run_fake(kind: RemoteKind, fake: &FakeRemote, handle: &JobHandle) -> Result<(u32, u32, String), VcsError> {
    let _ = fake.entered.send(std::thread::current().id());
    if let Ok(rx) = fake.release.lock() {
        let _ = rx.recv();
    }
    if handle.cancel_requested() {
        return Err(cancelled_job());
    }
    let control = fake.control.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Ok(mut log) = fake.progress.lock() {
        log.push(kind.progress().to_string());
    }
    if control.dirty_conflict && kind != RemoteKind::Fetch {
        return Err(dirty_conflict());
    }
    if let Some((code, message)) = control.fail {
        return Err(VcsError::new(code, message));
    }
    if let Some((path, bytes)) = control.write {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                VcsError::new(
                    "git_failed",
                    format!("cannot create {}: {error}", parent.display()),
                )
            })?;
        }
        std::fs::write(&path, &bytes).map_err(|error| {
            VcsError::new("git_failed", format!("cannot write {}: {error}", path.display()))
        })?;
    }
    fake.applied.store(true, Ordering::Release);
    Ok((control.ahead, control.behind, control.upstream))
}

/// The real git calls. A cancel ends git while it talks to the server.
fn run_git(kind: RemoteKind, driver: &GitDriver, handle: &JobHandle) -> Result<(u32, u32, String), VcsError> {
    let cancelled = || handle.cancel_requested();
    if cancelled() {
        return Err(cancelled_job());
    }
    if kind == RemoteKind::Pull && driver.worktree_dirty().map_err(|e| classify(kind, &e))? {
        return Err(dirty_conflict());
    }
    match kind {
        RemoteKind::Fetch => driver.fetch(&cancelled),
        RemoteKind::Pull => driver.pull_ff_only(&cancelled),
        RemoteKind::Push => driver.push(&cancelled),
    }
    .map_err(|e| classify(kind, &e))?;
    Ok(driver.ahead_behind())
}

/// Maps git's stderr onto the remote error codes. The message stays git's text.
fn classify(kind: RemoteKind, error: &VcsError) -> VcsError {
    let text = error.message.to_ascii_lowercase();
    // A wrong address and an unreachable host also end with "could not read from remote".
    let unreachable =
        text.contains("does not appear to be a git repository") || text.contains("could not resolve host");
    let code = if text.contains("authentication")
        || text.contains("permission denied")
        || text.contains("could not read username")
        || text.contains("could not read password")
        || (text.contains("could not read from remote") && !unreachable)
    {
        "auth_failed"
    } else if kind == RemoteKind::Push
        && (text.contains("rejected")
            || text.contains("non-fast-forward")
            || text.contains("non fast-forward")
            || text.contains("failed to push"))
    {
        "push_rejected"
    } else if kind == RemoteKind::Pull
        && (text.contains("not possible to fast-forward")
            || text.contains("not fast-forward")
            || text.contains("diverged"))
    {
        "not_fast_forward"
    } else if kind == RemoteKind::Pull && text.contains("would be overwritten") {
        // A file changed between the check and the merge; git refused to replace it.
        "dirty_conflict"
    } else {
        error.code
    };
    VcsError::new(code, error.message.clone())
}
