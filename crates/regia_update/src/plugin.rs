// SPDX-License-Identifier: MPL-2.0
//! [`UpdatePlugin`]: the update check inside a running game.
//!
//! The plugin inserts an [`Updates`] resource. When the game opts in ([`UpdateSettings::check_on_start`]) it starts
//! one check at startup; the game, a menu or the agent protocol (`update.check`) can start another with
//! [`Updates::start_check`]. A check runs on its own thread ([`Checker::check`]); a system in [`Update`] polls it
//! once per frame without blocking, then verifies the envelope and decides what the release means for this install.
//! Nothing here downloads or installs: the launcher (or [`crate::server::at_start`] for a dedicated server) does
//! that on its next start, outside the running game.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use regia_app::prelude::*;
use semver::Version;

use crate::fetch::{CheckHandle, Checker, FetchError, ReleaseSource};
use crate::install::{Install, InstallLayout, Mode, mode};
use crate::manifest::{Decision, Trust, decide, platform_key, verify};

/// What the game tells the plugin about itself and where its releases live. Every name is the game's.
#[derive(Clone)]
pub struct UpdateSettings {
    /// Where the signed manifest is published.
    pub source: Arc<dyn ReleaseSource>,
    /// The keys (and signing context) a manifest must verify against.
    pub trust: Trust,
    /// The check budget, `User-Agent` and thread name.
    pub checker: Checker,
    /// The file names of this install.
    pub layout: InstallLayout,
    /// The install folder (the one holding the version file). [`crate::server::install_root`] finds it from the
    /// running executable.
    pub root: PathBuf,
    /// The running game's version.
    pub current: Version,
    /// The launcher's version, compared with the manifest's minimum launcher.
    pub launcher: Version,
    /// Start one check when the app starts. Off by default: a game asks the player first, or checks from a menu.
    pub check_on_start: bool,
}

impl std::fmt::Debug for UpdateSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateSettings")
            .field("layout", &self.layout)
            .field("root", &self.root)
            .field("current", &self.current)
            .field("launcher", &self.launcher)
            .field("check_on_start", &self.check_on_start)
            .finish_non_exhaustive()
    }
}

/// Adds [`Updates`] and the systems that start and poll the check.
#[derive(Clone, Debug)]
pub struct UpdatePlugin {
    /// The game's update settings.
    pub settings: UpdateSettings,
}

impl UpdatePlugin {
    /// A plugin for `settings`.
    #[must_use]
    pub fn new(settings: UpdateSettings) -> Self {
        Self { settings }
    }
}

impl Plugin for UpdatePlugin {
    fn build(&self, app: &mut App) {
        let env = |name: &str| -> Option<OsString> { std::env::var_os(name) };
        app.insert_resource(Updates::new(self.settings.clone(), &env))
            .add_systems(Startup, start_on_launch)
            .add_systems(Update, poll_check);
    }
}

/// The update state of the running game: how this install updates, the last check's answer, and a running check.
#[derive(Resource)]
pub struct Updates {
    settings: UpdateSettings,
    mode: Mode,
    decision: Option<Decision>,
    error: Option<String>,
    checks: u32,
    // `Mutex`: the handle holds a channel receiver, which is `Send` but not `Sync`, and a resource must be both.
    pending: Mutex<Option<CheckHandle>>,
}

impl std::fmt::Debug for Updates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Updates")
            .field("mode", &self.mode)
            .field("decision", &self.decision)
            .field("error", &self.error)
            .field("checks", &self.checks)
            .field("checking", &self.checking())
            .finish_non_exhaustive()
    }
}

impl Updates {
    /// The state for `settings`, with the install mode read now. `env` reads the environment (the plugin passes
    /// the process environment; tests pass their own).
    #[must_use]
    pub fn new(settings: UpdateSettings, env: &dyn Fn(&str) -> Option<OsString>) -> Self {
        let mode = mode(&settings.root, &settings.layout, env);
        Self {
            settings,
            mode,
            decision: None,
            error: None,
            checks: 0,
            pending: Mutex::new(None),
        }
    }

    /// The game's settings.
    #[must_use]
    pub fn settings(&self) -> &UpdateSettings {
        &self.settings
    }

    /// Whether this install may update itself, and if not, the sentence that says how the player updates instead.
    #[must_use]
    pub fn mode(&self) -> &Mode {
        &self.mode
    }

    /// The last finished check's answer, `None` before the first one finishes or after a failed one.
    #[must_use]
    pub fn decision(&self) -> Option<&Decision> {
        self.decision.as_ref()
    }

    /// Why the last check failed, as one player-facing sentence.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether a check is running.
    #[must_use]
    pub fn checking(&self) -> bool {
        self.pending.lock().is_ok_and(|pending| pending.is_some())
    }

    /// Checks started since the app started.
    #[must_use]
    pub fn checks(&self) -> u32 {
        self.checks
    }

    /// Starts a check and returns at once; `false` (and nothing new) when one is already running,
    /// or when update checks are off for this run (`--no-update-check`,
    /// [`regia_core::update_check::disabled`], ADR-16006): then no request leaves the process.
    pub fn start_check(&mut self) -> bool {
        if regia_core::update_check::disabled() {
            tracing::info!(target: "regia_update", "update check skipped: update checks are off for this run (--no-update-check)");
            return false;
        }
        let pending = self.pending.get_mut().unwrap_or_else(PoisonError::into_inner);
        if pending.is_some() {
            return false;
        }
        *pending = Some(self.settings.checker.check(Arc::clone(&self.settings.source)));
        self.checks = self.checks.saturating_add(1);
        true
    }

    /// Polls a running check without blocking; returns `true` when it finished on this call.
    pub fn poll(&mut self) -> bool {
        let pending = self.pending.get_mut().unwrap_or_else(PoisonError::into_inner);
        let Some(handle) = pending.as_mut() else {
            return false;
        };
        let Some(result) = handle.poll() else {
            return false;
        };
        *pending = None;
        self.finish(result);
        true
    }

    /// Records a check result: verifies the envelope and decides against the running version, the launcher's
    /// version, this platform and the version rolled back last.
    pub fn finish(&mut self, result: Result<Option<Vec<u8>>, FetchError>) {
        match result {
            Err(err) => {
                tracing::info!(target: "regia_update", "update check failed: {err:?}");
                self.decision = None;
                self.error = Some(err.to_string());
            }
            Ok(None) => {
                self.decision = Some(Decision::UpToDate);
                self.error = None;
            }
            Ok(Some(envelope)) => match verify(&envelope, &self.settings.trust) {
                Ok(manifest) => {
                    let bad = self.install().bad_version();
                    let platform = platform_key();
                    self.decision = Some(decide(
                        &manifest,
                        &self.settings.current,
                        &self.settings.launcher,
                        &platform,
                        bad.as_ref(),
                    ));
                    self.error = None;
                }
                Err(err) => {
                    tracing::warn!(target: "regia_update", "update manifest refused: {err:?}");
                    self.decision = None;
                    self.error = Some(err.to_string());
                }
            },
        }
    }

    /// The install on disk (journal, rolled-back version).
    #[must_use]
    pub fn install(&self) -> Install {
        Install::new(&self.settings.root, &self.settings.layout)
    }

    /// The state as JSON, the result of the agent protocol's `update.status`: `mode`, `mode_text`, `current`,
    /// `launcher`, `platform`, `decision`, `offered`, `halt_message`, `error`, `checking`, `checks`,
    /// `journal_phase` and `bad_version`.
    #[must_use]
    pub fn status_json(&self) -> serde_json::Value {
        let install = self.install();
        let (decision, offered, halt_message) = match &self.decision {
            None => (serde_json::Value::Null, None, None),
            Some(decision) => {
                let (label, offered, halt) = decision_parts(decision);
                (serde_json::Value::from(label), offered, halt)
            }
        };
        serde_json::json!({
            "mode": self.mode.label(),
            "mode_text": match &self.mode {
                Mode::Apply => None,
                Mode::CheckOnly(text) => Some(text.as_str()),
            },
            "current": self.settings.current.to_string(),
            "launcher": self.settings.launcher.to_string(),
            "platform": platform_key(),
            "decision": decision,
            "offered": offered,
            "halt_message": halt_message,
            "error": self.error,
            "checking": self.checking(),
            "checks": self.checks,
            "journal_phase": install.journal().map(|journal| journal.phase.label()),
            "bad_version": install.bad_version().map(|version| version.to_string()),
        })
    }
}

/// The decision's protocol label (`up_to_date`, `halted`, `no_build`, `launcher_too_old`, `known_bad`,
/// `install`), the version it names and a halt's message.
#[must_use]
pub fn decision_parts(decision: &Decision) -> (&'static str, Option<String>, Option<String>) {
    match decision {
        Decision::UpToDate => ("up_to_date", None, None),
        Decision::Halted(message) => ("halted", None, Some(message.clone())),
        Decision::NoBuild(version) => ("no_build", Some(version.to_string()), None),
        Decision::LauncherTooOld(version) => ("launcher_too_old", Some(version.to_string()), None),
        Decision::KnownBad(version) => ("known_bad", Some(version.to_string()), None),
        Decision::Install(version, _) => ("install", Some(version.to_string()), None),
    }
}

fn start_on_launch(mut updates: ResMut<Updates>) {
    if updates.settings.check_on_start {
        updates.start_check();
    }
}

fn poll_check(mut updates: ResMut<Updates>) {
    // `is_some` first: a `ResMut` deref marks the resource changed, and most frames have no check running.
    if updates.checking() {
        updates.poll();
    }
}
