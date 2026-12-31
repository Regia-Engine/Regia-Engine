// SPDX-License-Identifier: MPL-2.0
//! The graphics start-up ladder (ADR-16006, `docs/specs/13-renderer.md` § 2).
//!
//! When the adapter or device request fails at start, the window path tries the next safer
//! configuration instead of ending the launch:
//!
//! 1. [`StartupRung::Preferred`]: the backends and default pick of [`crate::backend_policy`].
//! 2. [`StartupRung::OtherNative`]: the native backend the default pick did not prefer. Only where
//!    two are open (Windows: DX12 after Vulkan); skipped elsewhere.
//! 3. [`StartupRung::Reduced`]: the `Mobile` minimum-spec clamp ([`crate::minspec`]): lower
//!    limits and fewer optional features, which a buggy driver path is less likely to hit.
//! 4. [`StartupRung::Software`]: wgpu's fallback adapter (lavapipe, WARP).
//!
//! The rung that worked is written to [`LADDER_RECORD_FILE`] in the settings folder with the
//! engine version, and the next launch starts on it, so a broken preferred driver costs one failed
//! attempt, not one per launch. A record from another engine version is ignored (a new build may
//! work where the old one did not). When every rung fails, the record is removed (the next launch
//! starts at the top again) and the failure turns into a launch refusal that names each rung's
//! error ([`LadderFailure::refusal`]). A device lost while running is not a rung change: that stays
//! with [`crate::gpu_health`].
//!
//! **A picked backend never steps down** (ADR-16870). The steps above are for
//! [`BackendChoice::Auto`]. With [`BackendChoice::UserPicked`] the ladder tries that backend once
//! and, when it fails, returns a [`LadderFailure`] whose [`LadderFailure::picked`] names the backend
//! and offers the next safer choice. It neither follows nor changes the record. The host decides
//! ([`BackendPickFallback`]) or the launch is refused with `picked_backend_failed`, and the user
//! decides.
//!
//! [`LADDER_FAIL_ENV`] names rungs that fail before they touch the GPU: the acceptance tests use
//! it, and a user can force a lower rung with it. [`LADDER_RESET_ENV`] ignores the record for one
//! launch.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use regia_app::prelude::*;

/// The record of the rung that worked, in the settings folder.
pub const LADDER_RECORD_FILE: &str = "gpu-startup-rung";

/// Comma-separated rung names that fail at once without touching the GPU (`preferred`,
/// `other_native`, `reduced`, `software`).
pub const LADDER_FAIL_ENV: &str = "REGIA_GPU_LADDER_FAIL";

/// Any value but empty or `0`: ignore the recorded rung for this launch and start at the top.
pub const LADDER_RESET_ENV: &str = "REGIA_GPU_LADDER_RESET";

/// One configuration the start-up ladder tries, safest last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StartupRung {
    /// The preferred backend and the default adapter pick.
    Preferred,
    /// The other native backend (Windows: DX12).
    OtherNative,
    /// The preferred backends with the `Mobile` minimum-spec limits and features.
    Reduced,
    /// The software fallback adapter.
    Software,
}

impl StartupRung {
    /// Every rung, in climbing order.
    pub const ALL: [StartupRung; 4] = [
        StartupRung::Preferred,
        StartupRung::OtherNative,
        StartupRung::Reduced,
        StartupRung::Software,
    ];

    /// The stable lowercase name: `preferred`, `other_native`, `reduced` or `software`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            StartupRung::Preferred => "preferred",
            StartupRung::OtherNative => "other_native",
            StartupRung::Reduced => "reduced",
            StartupRung::Software => "software",
        }
    }

    /// The rung named `name` ([`Self::name`]), if any.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|rung| rung.name() == name.trim())
    }

    /// The rungs named in a comma-separated list; unknown names are skipped.
    #[must_use]
    pub fn parse_list(text: &str) -> Vec<Self> {
        text.split(',').filter_map(Self::parse).collect()
    }

    /// The instance backends this rung opens on `os` ([`std::env::consts::OS`] spelling).
    /// [`StartupRung::OtherNative`] opens what [`crate::backend_policy::instance_backends_for_os`]
    /// opens minus Vulkan, the backend the default pick prefers; every other rung opens the same
    /// set as today.
    #[must_use]
    pub fn instance_backends(self, os: &str) -> wgpu::Backends {
        let all = crate::backend_policy::instance_backends_for_os(os);
        match self {
            StartupRung::OtherNative => all - wgpu::Backends::VULKAN,
            _ => all,
        }
    }

    /// The minimum-spec clamp this rung's device request uses.
    #[must_use]
    pub fn profile(self) -> Option<crate::minspec::MinspecProfile> {
        (self == StartupRung::Reduced).then_some(crate::minspec::MinspecProfile::Mobile)
    }

    /// Whether this rung asks for the software fallback adapter only.
    #[must_use]
    pub fn software_only(self) -> bool {
        self == StartupRung::Software
    }
}

/// The rungs the ladder climbs on `os`: [`StartupRung::OtherNative`] only where the OS opens two
/// native backends ([`crate::backend_policy::needs_own_default_pick`]).
#[must_use]
pub fn rungs_for_os(os: &str) -> Vec<StartupRung> {
    let two_native =
        crate::backend_policy::needs_own_default_pick(crate::backend_policy::instance_backends_for_os(os));
    StartupRung::ALL
        .into_iter()
        .filter(|rung| *rung != StartupRung::OtherNative || two_native)
        .collect()
}

/// Which graphics backend a launch may start on.
///
/// Windowed apps insert it as a resource before the first window opens; without one the choice is
/// [`BackendChoice::Auto`]. Pass a backend the player chose in a settings menu or on the command
/// line as [`BackendChoice::UserPicked`], never a default of the host's own.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BackendChoice {
    /// The platform's default pick. The start-up ladder steps down when it fails.
    #[default]
    Auto,
    /// The backend the user chose. The ladder never replaces it with another one.
    UserPicked(wgpu::Backend),
}

impl BackendChoice {
    /// Every choice a native platform offers, in menu order. Windows opens Vulkan and DX12, macOS
    /// and iOS Metal, the other platforms Vulkan.
    pub const NATIVE: [BackendChoice; 4] = [
        BackendChoice::Auto,
        BackendChoice::UserPicked(wgpu::Backend::Vulkan),
        BackendChoice::UserPicked(wgpu::Backend::Dx12),
        BackendChoice::UserPicked(wgpu::Backend::Metal),
    ];

    /// The stable lowercase name for settings files, flags and messages: `auto`, `vulkan`, `dx12`
    /// or `metal` (`gl`, `webgpu` and `noop` for the backends no native platform opens).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            BackendChoice::Auto => "auto",
            BackendChoice::UserPicked(backend) => backend.to_str(),
        }
    }

    /// The choice named `name` ([`Self::name`]) among [`Self::NATIVE`], if any.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::NATIVE
            .into_iter()
            .find(|choice| choice.name() == name.trim())
    }

    /// The picked backend; `None` for [`BackendChoice::Auto`].
    #[must_use]
    pub fn picked(self) -> Option<wgpu::Backend> {
        match self {
            BackendChoice::Auto => None,
            BackendChoice::UserPicked(backend) => Some(backend),
        }
    }
}

/// A picked backend that did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendPickFailure {
    /// The backend the user picked.
    pub backend: wgpu::Backend,
    /// Why it did not start.
    pub error: String,
    /// The next safer choice, for the host or the user to accept: on Windows DX12 after Vulkan,
    /// otherwise [`BackendChoice::Auto`], whose ladder ends in the software adapter.
    pub offer: BackendChoice,
}

type PickDecision = dyn Fn(&BackendPickFailure) -> Option<BackendChoice> + Send + Sync;

/// A windowed host's answer to a failed pick (a resource, inserted before the first window opens).
///
/// It returns the choice to start with instead, usually [`BackendPickFailure::offer`], or `None`
/// to refuse the launch. Without the resource a failed pick refuses the launch. A choice that has
/// already failed in this launch is not tried again.
#[derive(Resource, Clone)]
pub struct BackendPickFallback(Arc<PickDecision>);

impl BackendPickFallback {
    /// A fallback that asks `decide`.
    pub fn new(
        decide: impl Fn(&BackendPickFailure) -> Option<BackendChoice> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(decide))
    }
}

impl std::fmt::Debug for BackendPickFallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BackendPickFallback")
    }
}

static PICK_FAILURES: AtomicU64 = AtomicU64::new(0);
static LAST_PICK_FAILURE: Mutex<Option<BackendPickFailure>> = Mutex::new(None);

/// How many picked backends failed to start in this process: an event reader compares it with the
/// count it saw last.
#[must_use]
pub fn pick_failure_count() -> u64 {
    PICK_FAILURES.load(Ordering::Acquire)
}

/// The last picked backend that failed to start in this process.
#[must_use]
pub fn last_pick_failure() -> Option<BackendPickFailure> {
    LAST_PICK_FAILURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// One rung the ladder tried, and its error (`None`: it worked).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RungAttempt {
    /// The rung.
    pub rung: StartupRung,
    /// Why it failed; `None` for the rung that worked.
    pub error: Option<String>,
}

/// A ladder that landed: the attempt's value, the rung it landed on, and every attempt in order.
#[derive(Debug)]
pub struct LadderSuccess<T> {
    /// What the working rung's attempt returned.
    pub value: T,
    /// The rung that worked.
    pub rung: StartupRung,
    /// Every rung tried, the working one last.
    pub attempts: Vec<RungAttempt>,
    /// The choice that started: the ladder's own, or the one a [`BackendPickFallback`] gave.
    pub choice: BackendChoice,
}

/// A ladder on which no rung worked, or a picked backend that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LadderFailure {
    /// Every rung tried, with its error.
    pub attempts: Vec<RungAttempt>,
    /// The failed pick and the safer choice on offer; `None` when the choice was
    /// [`BackendChoice::Auto`].
    pub picked: Option<BackendPickFailure>,
}

impl LadderFailure {
    /// The launch refusal for this failure: `picked_backend_failed` with the offer for a pick,
    /// else `no_usable_gpu`, naming each rung's error.
    #[must_use]
    pub fn refusal(&self) -> regia_platform::launch_refusal::LaunchRefusal {
        use regia_platform::launch_refusal::{LaunchRefusal, RefusalReason};
        LaunchRefusal::new(match &self.picked {
            Some(picked) => RefusalReason::PickedBackendFailed {
                backend: BackendChoice::UserPicked(picked.backend).name().to_owned(),
                error: picked.error.clone(),
                offer: picked.offer.name().to_owned(),
            },
            None => RefusalReason::NoUsableGpu {
                detail: self.detail(),
            },
        })
    }

    /// `<rung>: <error>; <rung>: <error>`.
    #[must_use]
    pub fn detail(&self) -> String {
        self.attempts
            .iter()
            .map(|a| format!("{}: {}", a.rung.name(), a.error.as_deref().unwrap_or("worked")))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

impl std::fmt::Display for LadderFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.refusal().message())
    }
}

impl std::error::Error for LadderFailure {}

/// What the last climb in this process did, for the agent's `startup.report`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LadderReport {
    /// The rung the climb started on.
    pub start: StartupRung,
    /// The rung that worked; `None` when none did.
    pub landed: Option<StartupRung>,
    /// Every rung tried, in order.
    pub attempts: Vec<RungAttempt>,
    /// The record file, where there is a settings folder.
    pub record: Option<PathBuf>,
    /// The backend choice the climb was made for.
    pub choice: BackendChoice,
}

static LAST_REPORT: Mutex<Option<LadderReport>> = Mutex::new(None);

/// The last climb in this process (`None` before the first window device).
#[must_use]
pub fn last_report() -> Option<LadderReport> {
    LAST_REPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// The start-up ladder of one launch: the rungs for this OS, the rung to start on, the record
/// file, the rungs that fail by injection and the user's backend choice.
#[derive(Debug, Clone)]
pub struct StartupLadder {
    os: String,
    choice: BackendChoice,
    /// The highest rung allowed ([`Self::starting_at_most`]); a pick obeys it too.
    ceiling: StartupRung,
    rungs: Vec<StartupRung>,
    start: StartupRung,
    record: Option<PathBuf>,
    injected: Vec<StartupRung>,
}

fn record_text(rung: StartupRung) -> String {
    format!("rung={}\nversion={}\n", rung.name(), env!("CARGO_PKG_VERSION"))
}

/// The rung in a record's text, when it was written by this engine version.
fn recorded_rung(text: &str) -> Option<StartupRung> {
    let mut rung = None;
    let mut version = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("rung=") {
            rung = StartupRung::parse(value);
        } else if let Some(value) = line.strip_prefix("version=") {
            version = Some(value.trim());
        }
    }
    (version == Some(env!("CARGO_PKG_VERSION")))
        .then_some(rung)
        .flatten()
}

impl StartupLadder {
    /// The ladder for `os`, recording in `record_dir` (the settings folder; `None`: nothing is
    /// read or written). Starts on the recorded rung when the record is this engine version's and
    /// the rung exists on `os`, else on the first rung.
    #[must_use]
    pub fn for_os(os: &str, record_dir: Option<&Path>) -> Self {
        let rungs = rungs_for_os(os);
        let record = record_dir.map(|dir| dir.join(LADDER_RECORD_FILE));
        let start = record
            .as_deref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| recorded_rung(&text))
            .filter(|rung| rungs.contains(rung))
            .unwrap_or(rungs[0]);
        Self {
            os: os.to_owned(),
            choice: BackendChoice::Auto,
            ceiling: rungs[0],
            rungs,
            start,
            record,
            injected: Vec::new(),
        }
    }

    /// The ladder for this OS with the environment applied: [`LADDER_RESET_ENV`] starts at the top,
    /// [`LADDER_FAIL_ENV`] injects failures.
    #[must_use]
    pub fn from_env(record_dir: Option<&Path>) -> Self {
        let mut ladder = Self::for_os(std::env::consts::OS, record_dir);
        if regia_core::brand::env_var_os(LADDER_RESET_ENV).is_some_and(|v| !v.is_empty() && v != "0") {
            ladder.start = ladder.rungs[0];
        }
        if let Ok(text) = regia_core::brand::env_var(LADDER_FAIL_ENV) {
            ladder.injected = StartupRung::parse_list(&text);
        }
        ladder
    }

    /// The same ladder with `rungs` failing before their attempt runs.
    #[must_use]
    pub fn with_injected_failures(mut self, rungs: &[StartupRung]) -> Self {
        self.injected = rungs.to_vec();
        self
    }

    /// The same ladder for `choice`. A picked backend is tried once, on the rung it belongs to
    /// ([`StartupRung::OtherNative`] for DX12 on Windows, else [`StartupRung::Preferred`], or the
    /// rung of [`Self::starting_at_most`] when that is lower), and nothing else is tried.
    #[must_use]
    pub fn with_backend_choice(mut self, choice: BackendChoice) -> Self {
        self.choice = choice;
        self
    }

    /// The instance backends `rung` opens for this ladder's choice: the picked backend alone, or
    /// [`StartupRung::instance_backends`]. Empty when the OS never opens the picked backend.
    #[must_use]
    pub fn backends_for(&self, rung: StartupRung) -> wgpu::Backends {
        match self.choice.picked() {
            Some(backend) => {
                crate::backend_policy::instance_backends_for_os(&self.os) & wgpu::Backends::from(backend)
            }
            None => rung.instance_backends(&self.os),
        }
    }

    /// The rung a picked `backend` is tried on.
    fn rung_of_pick(&self, backend: wgpu::Backend) -> StartupRung {
        let other = self.rungs.contains(&StartupRung::OtherNative)
            && StartupRung::OtherNative
                .instance_backends(&self.os)
                .contains(wgpu::Backends::from(backend));
        let rung = if other {
            StartupRung::OtherNative
        } else {
            StartupRung::Preferred
        };
        rung.max(self.ceiling)
    }

    /// The next safer choice after `backend` failed: the native backend the default pick would try
    /// next, else the automatic ladder.
    fn offer_after(&self, backend: wgpu::Backend) -> BackendChoice {
        let native = crate::backend_policy::instance_backends_for_os(&self.os);
        let next = (backend == wgpu::Backend::Vulkan && native.contains(wgpu::Backends::DX12))
            .then_some(wgpu::Backend::Dx12);
        next.map_or(BackendChoice::Auto, BackendChoice::UserPicked)
    }

    /// The same ladder starting no higher than `rung` (the editor's safe mode starts at
    /// [`StartupRung::Reduced`] at the highest). A picked backend stays the picked one.
    #[must_use]
    pub fn starting_at_most(mut self, rung: StartupRung) -> Self {
        self.ceiling = self.ceiling.max(rung);
        if self.start < rung {
            self.start = self
                .rungs
                .iter()
                .copied()
                .find(|r| *r >= rung)
                .unwrap_or(self.start);
        }
        self
    }

    /// Removes the record, so this and the next launch start at the top (`--normal-mode`).
    pub fn clear_record(&mut self) {
        if let Some(path) = &self.record {
            let _ = std::fs::remove_file(path);
        }
        self.start = self.rungs[0];
    }

    /// The rung the climb starts on: the picked backend's, else the recorded or first one.
    #[must_use]
    pub fn start(&self) -> StartupRung {
        self.choice
            .picked()
            .map_or(self.start, |backend| self.rung_of_pick(backend))
    }

    /// The rungs this ladder climbs, in order.
    #[must_use]
    pub fn rungs(&self) -> &[StartupRung] {
        &self.rungs
    }

    /// Tries `attempt` on each rung from [`Self::start`] down until one returns `Ok`, logging
    /// each failure. On success the working rung is recorded; when every rung fails the record is
    /// removed. Never panics; `attempt` is not called for an injected rung.
    ///
    /// With [`BackendChoice::UserPicked`] only the picked backend's rung is tried and the record
    /// stays as it is. The attempt opens [`Self::backends_for`] the rung.
    ///
    /// # Errors
    /// [`LadderFailure`] when no rung worked, or the picked backend failed.
    pub fn climb<T, E: std::fmt::Display>(
        &self,
        mut attempt: impl FnMut(StartupRung) -> Result<T, E>,
    ) -> Result<LadderSuccess<T>, LadderFailure> {
        if let Some(backend) = self.choice.picked() {
            return self.climb_picked(backend, attempt);
        }
        let mut attempts = Vec::new();
        let first = self.rungs.iter().position(|r| *r == self.start).unwrap_or(0);
        if first > 0 {
            tracing::info!(
                target: "regia_render",
                "graphics start-up begins on the recorded rung `{}` ({}); {LADDER_RESET_ENV}=1 starts at the top",
                self.start.name(),
                self.record.as_deref().map_or_else(String::new, |p| p.display().to_string())
            );
        }
        for &rung in &self.rungs[first..] {
            match self.try_rung(rung, &mut attempt) {
                Ok(value) => {
                    attempts.push(RungAttempt { rung, error: None });
                    if rung != self.rungs[0] {
                        tracing::warn!(
                            target: "regia_render",
                            "graphics started on the `{}` rung after {} failed attempt(s)",
                            rung.name(),
                            attempts.len() - 1
                        );
                    }
                    self.write_record(rung);
                    self.store_report(Some(rung), &attempts);
                    return Ok(LadderSuccess {
                        value,
                        rung,
                        attempts,
                        choice: self.choice,
                    });
                }
                Err(error) => {
                    tracing::warn!(target: "regia_render", "graphics rung `{}` failed: {error}", rung.name());
                    attempts.push(RungAttempt {
                        rung,
                        error: Some(error),
                    });
                }
            }
        }
        if let Some(path) = &self.record {
            let _ = std::fs::remove_file(path);
        }
        self.store_report(None, &attempts);
        Err(LadderFailure {
            attempts,
            picked: None,
        })
    }

    fn try_rung<T, E: std::fmt::Display>(
        &self,
        rung: StartupRung,
        attempt: &mut impl FnMut(StartupRung) -> Result<T, E>,
    ) -> Result<T, String> {
        if self.injected.contains(&rung) {
            return Err(format!("failure injected by {LADDER_FAIL_ENV}"));
        }
        attempt(rung).map_err(|err| err.to_string())
    }

    /// The one attempt of a picked backend.
    fn climb_picked<T, E: std::fmt::Display>(
        &self,
        backend: wgpu::Backend,
        mut attempt: impl FnMut(StartupRung) -> Result<T, E>,
    ) -> Result<LadderSuccess<T>, LadderFailure> {
        let rung = self.rung_of_pick(backend);
        let result = if self.backends_for(rung).is_empty() {
            Err("this platform does not open it".to_owned())
        } else {
            self.try_rung(rung, &mut attempt)
        };
        match result {
            Ok(value) => {
                let attempts = vec![RungAttempt { rung, error: None }];
                self.store_report(Some(rung), &attempts);
                Ok(LadderSuccess {
                    value,
                    rung,
                    attempts,
                    choice: self.choice,
                })
            }
            Err(error) => {
                let picked = BackendPickFailure {
                    backend,
                    error: error.clone(),
                    offer: self.offer_after(backend),
                };
                tracing::warn!(
                    target: "regia_render",
                    backend = self.choice.name(),
                    offer = picked.offer.name(),
                    "the picked graphics backend did not start: {error}"
                );
                let attempts = vec![RungAttempt {
                    rung,
                    error: Some(error),
                }];
                self.store_report(None, &attempts);
                *LAST_PICK_FAILURE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(picked.clone());
                PICK_FAILURES.fetch_add(1, Ordering::Release);
                Err(LadderFailure {
                    attempts,
                    picked: Some(picked),
                })
            }
        }
    }

    /// [`Self::climb`], asking `fallback` after a failed pick and climbing again with the choice it
    /// gives. `attempt` also gets the ladder it runs for, whose [`Self::backends_for`] follows
    /// that choice.
    ///
    /// # Errors
    /// The last [`LadderFailure`]: without a fallback, when it answers `None` or a choice that has
    /// failed already, or when no rung of [`BackendChoice::Auto`] worked.
    pub fn climb_or_ask<T, E: std::fmt::Display>(
        &self,
        fallback: Option<&BackendPickFallback>,
        mut attempt: impl FnMut(&StartupLadder, StartupRung) -> Result<T, E>,
    ) -> Result<LadderSuccess<T>, LadderFailure> {
        let mut ladder = self.clone();
        let mut failed = Vec::new();
        loop {
            let failure = match ladder.climb(|rung| attempt(&ladder, rung)) {
                Ok(landed) => return Ok(landed),
                Err(failure) => failure,
            };
            failed.push(ladder.choice);
            let next = failure
                .picked
                .as_ref()
                .zip(fallback)
                .and_then(|(picked, fallback)| (fallback.0)(picked))
                .filter(|choice| !failed.contains(choice));
            let Some(next) = next else {
                return Err(failure);
            };
            tracing::info!(
                target: "regia_render",
                "the host starts graphics with `{}` instead of `{}`",
                next.name(),
                ladder.choice.name()
            );
            ladder.choice = next;
        }
    }

    fn write_record(&self, rung: StartupRung) {
        let Some(path) = &self.record else { return };
        if let Some(dir) = path.parent()
            && let Err(error) = std::fs::create_dir_all(dir)
        {
            tracing::debug!(target: "regia_render", "cannot create {}: {error}", dir.display());
            return;
        }
        if let Err(error) = std::fs::write(path, record_text(rung)) {
            tracing::debug!(target: "regia_render", "cannot record the start-up rung in {}: {error}", path.display());
        }
    }

    fn store_report(&self, landed: Option<StartupRung>, attempts: &[RungAttempt]) {
        *LAST_REPORT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(LadderReport {
            start: self.start(),
            landed,
            attempts: attempts.to_vec(),
            record: self.record.clone(),
            choice: self.choice,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rungs_per_os() {
        assert_eq!(
            rungs_for_os("windows"),
            vec![
                StartupRung::Preferred,
                StartupRung::OtherNative,
                StartupRung::Reduced,
                StartupRung::Software
            ]
        );
        for os in ["linux", "macos", "android", "freebsd"] {
            assert_eq!(
                rungs_for_os(os),
                vec![
                    StartupRung::Preferred,
                    StartupRung::Reduced,
                    StartupRung::Software
                ],
                "{os}"
            );
        }
        assert_eq!(
            StartupRung::OtherNative.instance_backends("windows"),
            wgpu::Backends::DX12
        );
        assert_eq!(
            StartupRung::Preferred.instance_backends("windows"),
            wgpu::Backends::DX12 | wgpu::Backends::VULKAN
        );
    }

    #[test]
    fn records_parse_only_for_this_version() {
        assert_eq!(
            recorded_rung(&record_text(StartupRung::Software)),
            Some(StartupRung::Software)
        );
        assert_eq!(recorded_rung("rung=software\nversion=0.0.0-other\n"), None);
        assert_eq!(recorded_rung("garbage"), None);
    }

    #[test]
    fn safe_mode_starts_no_higher_than_reduced() {
        let ladder = StartupLadder::for_os("linux", None).starting_at_most(StartupRung::Reduced);
        assert_eq!(ladder.start(), StartupRung::Reduced);
        let ladder = StartupLadder::for_os("linux", None)
            .starting_at_most(StartupRung::Software)
            .starting_at_most(StartupRung::Reduced);
        assert_eq!(ladder.start(), StartupRung::Software, "never climbs back up");
    }
}
