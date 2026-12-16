// SPDX-License-Identifier: MPL-2.0
//! Launched-game IDE code watch, coalesced follow-up reload, structured build diagnostics, and
//! `editor.launch_code_watch` agent surface (`docs/specs/20-hot-reload.md` § 7.1, ADR-14453).
//!
//! While a standalone or Android game is running under [`crate::launch::Launcher`] and watching is
//! enabled, this module observes Rust source files (`*.rs`, `Cargo.toml`) under the project root
//! with a trailing-edge debounce and polls `<project>/.regia/launch/reload-trigger` for explicit
//! IDE build-task triggers. Changes arriving while a reload is already in flight coalesce into one
//! follow-up reload (`reload_owed`) that dispatches as soon as `code_reload.phase` returns to
//! `idle`.

use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use notify::Watcher as _;
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::hot_reload::Debounce;
use crate::launch::{CodeReloadPhase, LaunchState, Launcher};
use crate::viewport_agent::Handler;

/// Default quiet period after the last watched source change before queuing a reload (ms).
pub const DEFAULT_DEBOUNCE_MS: u64 = 500;

/// Maximum debounce delay accepted by `editor.launch_code_watch` (ms).
pub const MAX_DEBOUNCE_MS: u64 = 30_000;

/// Maximum structured diagnostics retained on [`crate::launch::CodeReloadStatus`] and watch status.
pub const MAX_DIAGNOSTICS: usize = 32;

/// Maximum `notify` events drained per editor frame so per-frame work stays bounded; the rest
/// stay queued. Filtering one event is a few path-component compares, and a rebuild writes
/// thousands of files under `target/`, so the batch is large enough to keep up with a build.
const MAX_EVENTS_PER_FRAME: usize = 4096;

/// Relative path under the project state directory (`.regia/`) for the IDE reload trigger file.
pub const TRIGGER_REL_PATH: &str = "launch/reload-trigger";

/// Editor preference key enabling automatic code reload into a running launched game (ADR-14892).
pub const AUTO_RELOAD_PREF: &str = "launch.auto_reload_code";

/// Editor preference key configuring the trailing-edge debounce delay in milliseconds (ADR-14892).
pub const DEBOUNCE_MS_PREF: &str = "launch.code_reload_debounce_ms";

/// Error codes answered by `editor.launch_code_watch` (documented on `book/agents/editor-launch.md`).
pub mod codes {
    /// `debounce_ms` exceeded [`super::MAX_DEBOUNCE_MS`].
    pub const BAD_DEBOUNCE: &str = "launch_watch_bad_debounce";
    /// A parameter had the wrong JSON type.
    pub const BAD_PARAMS: &str = "launch_watch_bad_params";

    /// Every code of this module, for coverage checks.
    pub const ALL: &[&str] = &[BAD_DEBOUNCE, BAD_PARAMS];
}

/// One compiler or packaging diagnostic captured from a launched-game code reload build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReloadDiagnostic {
    /// Severity level (`"error"` or `"warning"`).
    pub level: String,
    /// Optional compiler diagnostic code (for example `"E0308"`).
    pub code: Option<String>,
    /// Primary diagnostic message text.
    pub message: String,
    /// Source path reported by the compiler, when available.
    pub file: Option<String>,
    /// 1-based line number of the primary span, when available.
    pub line: Option<u32>,
    /// 1-based column number of the primary span, when available.
    pub column: Option<u32>,
}

impl CodeReloadDiagnostic {
    /// Formats the diagnostic as a single Output Log line containing a `file:line[:col]` link
    /// recognized by [`crate::log_links::parse_links`].
    #[must_use]
    pub fn format_log_line(&self) -> String {
        let code_part = self.code.as_deref().map(|c| format!("[{c}]")).unwrap_or_default();
        match (&self.file, self.line, self.column) {
            (Some(file), Some(line), Some(col)) => {
                format!("{file}:{line}:{col}: {}{code_part}: {}", self.level, self.message)
            }
            (Some(file), Some(line), None) => {
                format!("{file}:{line}: {}{code_part}: {}", self.level, self.message)
            }
            (Some(file), None, _) => {
                format!("{file}: {}{code_part}: {}", self.level, self.message)
            }
            (None, _, _) => format!("{}{code_part}: {}", self.level, self.message),
        }
    }

    /// Serializes this diagnostic for `editor.launch_status.code_reload.diagnostics` and
    /// `editor.launch_code_watch`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "level": self.level,
            "code": self.code,
            "message": self.message,
            "file": self.file,
            "line": self.line,
            "column": self.column,
        })
    }
}

/// Parses cargo `--message-format=json-render-diagnostics` stdout records into structured
/// [`CodeReloadDiagnostic`] entries, falling back to plain stderr lines when no JSON error
/// diagnostics were emitted (for example, packaging commands or non-cargo tools).
#[must_use]
pub fn parse_cargo_diagnostics(stdout: &str, stderr_tail: &[String]) -> Vec<CodeReloadDiagnostic> {
    let mut out = Vec::new();
    let mut has_error = false;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if record.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(msg) = record.get("message") else {
            continue;
        };
        let Some(level) = msg.get("level").and_then(Value::as_str) else {
            continue;
        };
        if level != "error" && level != "warning" {
            continue;
        }
        let Some(text) = msg.get("message").and_then(Value::as_str) else {
            continue;
        };
        if text.starts_with("aborting due to ") || text.starts_with("For more information about this error") {
            continue;
        }
        let code = msg
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let spans = msg.get("spans").and_then(Value::as_array);
        let primary = spans.and_then(|list| {
            list.iter()
                .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
                .or_else(|| list.first())
        });
        let file = primary
            .and_then(|s| s.get("file_name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let line = primary
            .and_then(|s| s.get("line_start"))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let column = primary
            .and_then(|s| s.get("column_start"))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        if level == "error" {
            has_error = true;
        }
        out.push(CodeReloadDiagnostic {
            level: level.to_owned(),
            code,
            message: text.to_owned(),
            file,
            line,
            column,
        });
        if out.len() >= MAX_DIAGNOSTICS {
            return out;
        }
    }

    if !has_error {
        for raw in stderr_tail {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            let is_err = lower.starts_with("error")
                || lower.contains("could not compile")
                || trimmed.starts_with("--> ");
            if !is_err {
                continue;
            }
            let (file, line, column) = parse_location_hint(trimmed);
            out.push(CodeReloadDiagnostic {
                level: "error".to_owned(),
                code: None,
                message: trimmed.to_owned(),
                file,
                line,
                column,
            });
            if out.len() >= MAX_DIAGNOSTICS {
                break;
            }
        }
    }
    out
}

/// Extracts `path:line[:col]` from a plain compiler stderr line such as `--> src/main.rs:14:5`.
fn parse_location_hint(line: &str) -> (Option<String>, Option<u32>, Option<u32>) {
    let candidate = line.strip_prefix("-->").map_or(line, str::trim);
    for token in candidate.split_whitespace() {
        let token = token.trim_matches(|c| matches!(c, ',' | ';' | '(' | ')' | '\'' | '"'));
        let mut parts = token.rsplitn(3, ':');
        let Some(last) = parts.next() else {
            continue;
        };
        let Some(mid) = parts.next() else {
            continue;
        };
        let first = parts.next();
        if let (Ok(col), Ok(ln), Some(path)) = (last.parse::<u32>(), mid.parse::<u32>(), first)
            && path.ends_with(".rs")
        {
            return (Some(path.to_owned()), Some(ln), Some(col));
        }
        if let Ok(ln) = last.parse::<u32>()
            && mid.ends_with(".rs")
            && first.is_none()
        {
            return (Some(mid.to_owned()), Some(ln), None);
        }
    }
    (None, None, None)
}

/// Directories excluded from IDE code watching because they hold build outputs, VCS state,
/// engine metadata, or cooked/source assets rather than Rust code.
const IGNORED_DIRS: &[&str] = &[
    "target",
    ".git",
    ".regia",
    ".ferrite",
    "assets",
    "build",
    "node_modules",
];

/// Returns `true` when `path` is a watched Rust source file (`*.rs`) or `Cargo.toml` manifest
/// under `project_root`, excluding build artifacts, VCS/engine directories, assets, and editor
/// temporary/backup files.
#[must_use]
pub fn is_watched_code_path(project_root: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(project_root).unwrap_or(path);
    for comp in rel.components() {
        if let Component::Normal(segment) = comp
            && let Some(text) = segment.to_str()
            && IGNORED_DIRS.iter().any(|dir| {
                // Windows and default macOS volumes are case-insensitive: `Target/` is `target/`.
                if cfg!(any(windows, target_os = "macos")) {
                    dir.eq_ignore_ascii_case(text)
                } else {
                    *dir == text
                }
            })
        {
            return false;
        }
    }
    let Some(name) = rel.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if name.starts_with(".#")
        || name.ends_with('~')
        || name.ends_with(".tmp")
        || name.ends_with(".swp")
        || name.ends_with(".swo")
        || name.ends_with(".bak")
    {
        return false;
    }
    if name == "Cargo.toml" {
        return true;
    }
    Path::new(name).extension().and_then(|ext| ext.to_str()) == Some("rs")
}

/// Configuration for automatic launched-game code reload on IDE saves and trigger files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCodeWatchConfig {
    /// Automatically queue a launched-game code reload when watched sources or the trigger file change.
    pub enabled: bool,
    /// Trailing-edge debounce delay in milliseconds after the last watched source change.
    pub debounce_ms: u64,
    /// Also poll `<project>/.regia/launch/reload-trigger` for explicit IDE build-task triggers.
    pub watch_trigger: bool,
}

impl Default for LaunchCodeWatchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            watch_trigger: true,
        }
    }
}

/// Creations, writes, renames, and removals; ignores reads and access-time metadata updates so
/// cargo or the launcher reading `Cargo.toml` cannot trigger a reload loop.
fn is_content_event(kind: &notify::EventKind) -> bool {
    matches!(
        kind,
        notify::EventKind::Create(_) | notify::EventKind::Modify(_) | notify::EventKind::Remove(_)
    ) && !matches!(
        kind,
        notify::EventKind::Modify(notify::event::ModifyKind::Metadata(
            notify::event::MetadataKind::AccessTime
        ))
    )
}

/// `notify` watcher wrapped in a mutex around the receiver so [`LaunchCodeWatch`] is `Send + Sync`.
struct CodeSourceWatcher {
    _watcher: notify::RecommendedWatcher,
    rx: Mutex<Receiver<Result<notify::Event, notify::Error>>>,
    /// The project root with symlinks resolved, when that differs from the path as given.
    canonical_root: Option<PathBuf>,
}

impl CodeSourceWatcher {
    fn open(root: &Path) -> Result<Self, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = notify::RecommendedWatcher::new(tx, notify::Config::default())
            .map_err(|error| error.to_string())?;
        watcher
            .watch(root, notify::RecursiveMode::Recursive)
            .map_err(|error| error.to_string())?;
        let canonical_root = std::fs::canonicalize(root).ok().filter(|c| c != root);
        Ok(Self {
            _watcher: watcher,
            rx: Mutex::new(rx),
            canonical_root,
        })
    }

    #[cfg(test)]
    fn from_parts(
        watcher: notify::RecommendedWatcher,
        rx: Receiver<Result<notify::Event, notify::Error>>,
        canonical_root: Option<PathBuf>,
    ) -> Self {
        Self {
            _watcher: watcher,
            rx: Mutex::new(rx),
            canonical_root,
        }
    }

    /// Maps an event path reported under the canonical root (macOS FSEvents reports
    /// `/private/var/...` for `/var/...`, and resolves a symlinked project folder) back under
    /// `project_root`, so the ignore filter sees project-relative components only.
    fn rebase(&self, project_root: &Path, path: PathBuf) -> PathBuf {
        if path.starts_with(project_root) {
            return path;
        }
        match self
            .canonical_root
            .as_deref()
            .and_then(|canonical| path.strip_prefix(canonical).ok())
        {
            Some(rel) => project_root.join(rel),
            None => path,
        }
    }

    /// Drains at most [`MAX_EVENTS_PER_FRAME`] events and returns the watched source paths among
    /// them, plus whether the OS reported a lost or overflowed event queue (a save may have been
    /// missed). Events past the cap stay queued for the next frame: a build writing thousands of
    /// files under an ignored directory is filtered out, never mistaken for a source change.
    fn drain_paths(&self, project_root: &Path) -> (Vec<PathBuf>, bool) {
        let mut paths = Vec::new();
        let mut rescan = false;
        let Ok(rx) = self.rx.lock() else {
            return (paths, false);
        };
        for _ in 0..MAX_EVENTS_PER_FRAME {
            let Ok(event) = rx.try_recv() else {
                break;
            };
            match event {
                Ok(ev) => {
                    if ev.need_rescan() {
                        rescan = true;
                    }
                    if is_content_event(&ev.kind) {
                        for path in ev.paths {
                            let path = self.rebase(project_root, path);
                            if is_watched_code_path(project_root, &path) {
                                paths.push(path);
                            }
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        target: crate::launch::LOG_TARGET,
                        "launch code watch error: {error}; treating sources as changed"
                    );
                    rescan = true;
                }
            }
        }
        (paths, rescan)
    }
}

/// Point-in-time snapshot of [`LaunchCodeWatch`], returned by `editor.launch_code_watch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCodeWatchSnapshot {
    /// Whether automatic reload on IDE saves / triggers is enabled.
    pub enabled: bool,
    /// Whether an active OS file watcher is attached to the launched project.
    pub watching: bool,
    /// Configured debounce quiet period in milliseconds.
    pub debounce_ms: u64,
    /// Whether the IDE trigger file is polled.
    pub watch_trigger: bool,
    /// Path of the IDE trigger file for the active project, if a project is known.
    pub trigger_path: Option<String>,
    /// Watched source change events accumulated since the last queued reload.
    pub pending_changes: u64,
    /// `true` when an edit or trigger arrived during an active reload and one follow-up reload is owed.
    pub reload_owed: bool,
    /// Total code reloads automatically queued by this watcher.
    pub triggered_reloads: u64,
    /// Most recently observed changed source file (project-relative) or `"reload-trigger"`.
    pub last_changed: Option<String>,
    /// Watcher startup error, when `notify` could not watch the project directory, or why
    /// trigger polling stopped (the trigger file could not be removed).
    pub watch_error: Option<String>,
    /// Structured diagnostics from the active launch's most recent code reload.
    pub diagnostics: Vec<CodeReloadDiagnostic>,
}

impl LaunchCodeWatchSnapshot {
    /// Serializes this snapshot to the JSON payload returned by `editor.launch_code_watch`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "watching": self.watching,
            "debounce_ms": self.debounce_ms,
            "watch_trigger": self.watch_trigger,
            "trigger_path": self.trigger_path,
            "pending_changes": self.pending_changes,
            "reload_owed": self.reload_owed,
            "triggered_reloads": self.triggered_reloads,
            "last_changed": self.last_changed,
            "watch_error": self.watch_error,
            "diagnostics": self.diagnostics.iter().map(CodeReloadDiagnostic::to_json).collect::<Vec<_>>(),
        })
    }
}

/// Editor resource that watches Rust sources and IDE reload triggers for a running launched game.
#[derive(Resource)]
pub struct LaunchCodeWatch {
    config: LaunchCodeWatchConfig,
    watched_root: Option<PathBuf>,
    watcher: Option<CodeSourceWatcher>,
    watch_error: Option<String>,
    debounce: Debounce,
    pending_changes: u64,
    immediate_trigger: bool,
    reload_owed: bool,
    triggered_reloads: u64,
    last_changed: Option<String>,
}

impl Default for LaunchCodeWatch {
    fn default() -> Self {
        Self::new(LaunchCodeWatchConfig::default())
    }
}

impl LaunchCodeWatch {
    /// Creates a new watcher resource with the given configuration.
    #[must_use]
    pub fn new(config: LaunchCodeWatchConfig) -> Self {
        let quiet = Duration::from_millis(config.debounce_ms);
        Self {
            config,
            watched_root: None,
            watcher: None,
            watch_error: None,
            debounce: Debounce::new(quiet),
            pending_changes: 0,
            immediate_trigger: false,
            reload_owed: false,
            triggered_reloads: 0,
            last_changed: None,
        }
    }

    /// Returns the IDE trigger file path (`<project>/.regia/launch/reload-trigger`).
    #[must_use]
    pub fn trigger_path(project_root: &Path) -> PathBuf {
        regia_core::brand::project_state_dir(project_root).join(TRIGGER_REL_PATH)
    }

    /// Current configuration.
    #[must_use]
    pub fn config(&self) -> &LaunchCodeWatchConfig {
        &self.config
    }

    /// Enables or disables automatic launched-game code reload. Disabling drops the active OS
    /// watcher and clears pending changes.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.config.enabled = enabled;
        if !enabled {
            self.stop_watcher();
            self.clear_pending();
        }
    }

    /// Updates the debounce quiet period in milliseconds.
    ///
    /// # Errors
    ///
    /// Returns an error message when `debounce_ms` exceeds [`MAX_DEBOUNCE_MS`].
    pub fn set_debounce_ms(&mut self, debounce_ms: u64) -> Result<(), String> {
        if debounce_ms > MAX_DEBOUNCE_MS {
            return Err(format!(
                "debounce_ms must be at most {MAX_DEBOUNCE_MS} (got {debounce_ms})"
            ));
        }
        if self.config.debounce_ms == debounce_ms {
            return Ok(());
        }
        self.config.debounce_ms = debounce_ms;
        self.debounce = Debounce::new(Duration::from_millis(debounce_ms));
        Ok(())
    }

    /// Watcher startup error or trigger-polling error, if any.
    #[must_use]
    pub fn watch_error(&self) -> Option<&str> {
        self.watch_error.as_deref()
    }

    /// Enables or disables polling `<project>/.regia/launch/reload-trigger`.
    pub fn set_watch_trigger(&mut self, watch_trigger: bool) {
        self.config.watch_trigger = watch_trigger;
        if !watch_trigger {
            self.immediate_trigger = false;
        }
    }

    /// Records a source-file save at `now` for deterministic testing and watcher event delivery.
    /// Returns `true` when `path` matches the watched Rust/Cargo filter.
    pub fn note_source_change(&mut self, path: &Path, now: Instant) -> bool {
        let root = self.watched_root.as_deref().unwrap_or_else(|| Path::new(""));
        if !is_watched_code_path(root, path) {
            return false;
        }
        self.pending_changes = self.pending_changes.saturating_add(1);
        let rel = self
            .watched_root
            .as_deref()
            .and_then(|r| path.strip_prefix(r).ok())
            .unwrap_or(path);
        self.last_changed = Some(rel.display().to_string());
        self.debounce.poke(now);
        true
    }

    /// Records an immediate IDE trigger (bypassing the trailing-edge debounce window).
    pub fn note_trigger(&mut self) {
        self.pending_changes = self.pending_changes.saturating_add(1);
        self.last_changed = Some("reload-trigger".to_owned());
        self.immediate_trigger = true;
    }

    /// Captures a point-in-time snapshot of the watcher and any diagnostics from `launcher`.
    #[must_use]
    pub fn snapshot(
        &self,
        project_root: Option<&Path>,
        launcher: Option<&Launcher>,
    ) -> LaunchCodeWatchSnapshot {
        let diagnostics = launcher
            .and_then(Launcher::status)
            .map(|s| s.code_reload.diagnostics)
            .unwrap_or_default();
        let trigger_path = project_root.map(|root| Self::trigger_path(root).display().to_string());
        LaunchCodeWatchSnapshot {
            enabled: self.config.enabled,
            watching: self.watcher.is_some(),
            debounce_ms: self.config.debounce_ms,
            watch_trigger: self.config.watch_trigger,
            trigger_path,
            pending_changes: self.pending_changes,
            reload_owed: self.reload_owed,
            triggered_reloads: self.triggered_reloads,
            last_changed: self.last_changed.clone(),
            watch_error: self.watch_error.clone(),
            diagnostics,
        }
    }

    fn stop_watcher(&mut self) {
        self.watcher = None;
        self.watched_root = None;
        self.watch_error = None;
    }

    fn clear_pending(&mut self) {
        self.pending_changes = 0;
        self.immediate_trigger = false;
        self.reload_owed = false;
        self.debounce = Debounce::new(Duration::from_millis(self.config.debounce_ms));
    }

    fn ensure_watching(&mut self, project_root: &Path) {
        if self.watcher.is_some() && self.watched_root.as_deref() == Some(project_root) {
            return;
        }
        self.stop_watcher();
        match CodeSourceWatcher::open(project_root) {
            Ok(watcher) => {
                self.watcher = Some(watcher);
                self.watched_root = Some(project_root.to_path_buf());
                self.watch_error = None;
                tracing::info!(
                    target: crate::launch::LOG_TARGET,
                    root = %project_root.display(),
                    debounce_ms = self.config.debounce_ms,
                    "launched-game code watch started"
                );
            }
            Err(error) => {
                self.watched_root = Some(project_root.to_path_buf());
                self.watch_error = Some(error.clone());
                tracing::warn!(
                    target: crate::launch::LOG_TARGET,
                    "launch code watch could not open {}: {error}",
                    project_root.display()
                );
            }
        }
    }
}

/// Resolves the active project root for a running launch: prefers the launcher's project root,
/// falling back to [`crate::agent_ext::EditorProject`].
fn active_project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<Launcher>()
        .and_then(Launcher::current_project)
        .or_else(|| {
            world
                .get_resource::<crate::agent_ext::EditorProject>()
                .and_then(|p| p.root.clone())
        })
}

/// Pumps the launched-game code watcher once per frame using [`Instant::now`].
/// Returns `true` when this pump queued a code reload on [`Launcher`].
pub fn pump_launch_code_watch(world: &mut World) -> bool {
    pump_launch_code_watch_at(world, Instant::now())
}

/// Whether automatic launched-game code reload is currently enabled on `world`.
#[must_use]
pub fn is_auto_reload_enabled(world: &World) -> bool {
    world
        .get_resource::<LaunchCodeWatch>()
        .is_some_and(|w| w.config().enabled)
}

/// Applies the `launch.auto_reload_code` editor preference into [`LaunchCodeWatch`].
pub(crate) fn apply_auto_reload_pref(world: &mut World, enabled: bool) {
    let mut watch = world.remove_resource::<LaunchCodeWatch>().unwrap_or_default();
    watch.set_enabled(enabled);
    world.insert_resource(watch);
    if enabled {
        pump_launch_code_watch(world);
    }
}

/// Applies the `launch.code_reload_debounce_ms` editor preference into [`LaunchCodeWatch`].
pub(crate) fn apply_debounce_pref(world: &mut World, debounce_ms: u64) {
    let mut watch = world.remove_resource::<LaunchCodeWatch>().unwrap_or_default();
    let _ = watch.set_debounce_ms(debounce_ms);
    world.insert_resource(watch);
}

/// Mirrors `enabled` into [`crate::editor_prefs::EditorPreferences`] (`launch.auto_reload_code`)
/// when present on `world` so UI toggles and palette runs persist across sessions without touching
/// the undo stack.
pub(crate) fn sync_auto_reload_pref(world: &mut World, enabled: bool) {
    if let Some(mut prefs) = world.get_resource_mut::<crate::editor_prefs::EditorPreferences>() {
        let _ = prefs.set(AUTO_RELOAD_PREF, &crate::editor_prefs::PrefValue::Bool(enabled));
    }
}

/// Localized status text reported after toggling automatic launched-game code reload.
#[must_use]
pub(crate) fn auto_reload_status_text(enabled: bool) -> String {
    if enabled {
        tr!(
            "ed-launch-code-watch-auto-reload-on",
            "Auto-reload launched game code: on"
        )
    } else {
        tr!(
            "ed-launch-code-watch-auto-reload-off",
            "Auto-reload launched game code: off"
        )
    }
}

/// Enables or disables automatic launched-game code reload from the launch bar or palette,
/// syncing `launch.auto_reload_code` in [`crate::editor_prefs::EditorPreferences`] (off the undo
/// stack).
pub fn set_auto_reload_enabled(world: &mut World, enabled: bool) -> bool {
    apply_auto_reload_pref(world, enabled);
    sync_auto_reload_pref(world, enabled);
    enabled
}

/// Palette command handler for `launch.toggle_auto_reload_code`: flips automatic code reload and
/// returns the localized status line.
pub fn run_toggle_command(world: &mut World) -> String {
    let next = !is_auto_reload_enabled(world);
    set_auto_reload_enabled(world, next);
    let note = auto_reload_status_text(next);
    if let Some(mut launcher) = world.get_resource_mut::<Launcher>() {
        launcher.set_status_note(&note);
    }
    note
}

/// Deterministic entry point for pumping [`LaunchCodeWatch`] at `now`.
///
/// Bounded per frame (`MAX_EVENTS_PER_FRAME` notify events drained; no project directory scan).
/// Returns `true` when this call queued a code reload on [`Launcher`].
pub fn pump_launch_code_watch_at(world: &mut World, now: Instant) -> bool {
    let _span = tracing::trace_span!(target: crate::launch::LOG_TARGET, "launch_code_watch").entered();
    crate::notifications::observe_launch_code_reload(world);
    if !world.contains_resource::<LaunchCodeWatch>() {
        return false;
    }

    let project_root = active_project_root(world);
    let run_phase = world.get_resource::<Launcher>().and_then(Launcher::run_phase);
    let launch_running = run_phase.is_some_and(|(state, _)| state == LaunchState::Running);
    let reload_phase = run_phase.map_or(CodeReloadPhase::Idle, |(_, phase)| phase);

    let mut watch = world.remove_resource::<LaunchCodeWatch>().unwrap_or_default();

    if !watch.config.enabled {
        watch.stop_watcher();
        watch.clear_pending();
        world.insert_resource(watch);
        return false;
    }

    if !launch_running {
        watch.stop_watcher();
        watch.clear_pending();
        world.insert_resource(watch);
        return false;
    }

    let Some(root) = project_root else {
        watch.stop_watcher();
        world.insert_resource(watch);
        return false;
    };

    watch.ensure_watching(&root);

    // 1. Drain bounded OS file-watch events.
    if let Some(watcher) = &watch.watcher {
        let (paths, rescan) = watcher.drain_paths(&root);
        for path in paths {
            watch.note_source_change(&path, now);
        }
        if rescan {
            watch.pending_changes = watch.pending_changes.saturating_add(1);
            watch.last_changed = Some("(watch rescan)".to_owned());
            watch.debounce.poke(now);
        }
    }

    // 2. Poll explicit IDE trigger file (<project>/.regia/launch/reload-trigger).
    if watch.config.watch_trigger {
        let trigger = LaunchCodeWatch::trigger_path(&root);
        if trigger.is_file() {
            match std::fs::remove_file(&trigger) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    // A trigger that stays on disk would queue a reload on every frame: honor it
                    // once, then stop polling until the agent turns `watch_trigger` back on.
                    let message = format!(
                        "cannot remove {}: {error}; trigger polling stopped",
                        trigger.display()
                    );
                    tracing::warn!(target: crate::launch::LOG_TARGET, "{message}");
                    watch.config.watch_trigger = false;
                    watch.watch_error = Some(message);
                }
            }
            watch.note_trigger();
        }
    }

    // 3. Determine whether a reload is due now (explicit trigger, expired debounce, or owed follow-up).
    let due = watch.immediate_trigger
        || watch.debounce.take_ready(now)
        || (watch.reload_owed && reload_phase == CodeReloadPhase::Idle);

    let mut queued = false;
    if due {
        let attempt = world.get_resource::<Launcher>().map(Launcher::reload_code);
        match attempt {
            Some(Ok(())) => {
                watch.triggered_reloads = watch.triggered_reloads.saturating_add(1);
                watch.pending_changes = 0;
                watch.immediate_trigger = false;
                watch.reload_owed = false;
                queued = true;
                tracing::info!(
                    target: crate::launch::LOG_TARGET,
                    changed = watch.last_changed.as_deref().unwrap_or(""),
                    "launched-game code watch queued reload #{}",
                    watch.triggered_reloads
                );
            }
            Some(Err(err)) if err.code == crate::launch::codes::RELOAD_BUSY => {
                // Another reload is already running: coalesce into one follow-up reload.
                watch.immediate_trigger = false;
                watch.reload_owed = true;
            }
            Some(Err(_)) | None => {
                // Launch stopped or does not support code reload: drop stale requests.
                watch.clear_pending();
            }
        }
    }

    world.insert_resource(watch);
    queued
}

// ---------------------------------------------------------------------------
// Agent method: editor.launch_code_watch
// ---------------------------------------------------------------------------

fn bad_params(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        codes::BAD_PARAMS,
        message,
        "pass optional enabled (bool), debounce_ms (0..=30000), watch_trigger (bool), check_now (bool)",
    )
}

fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(bad_params(format!("{key} must be a boolean"))),
    }
}

fn opt_u64(params: &Value, key: &str) -> Result<Option<u64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| bad_params(format!("{key} must be a non-negative integer"))),
    }
}

/// `editor.launch_code_watch`: reads or configures launched-game IDE code watching.
fn editor_launch_code_watch(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !params.is_object() && !params.is_null() {
        return Err(bad_params("params must be a JSON object"));
    }
    let enabled = opt_bool(params, "enabled")?;
    let debounce_ms = opt_u64(params, "debounce_ms")?;
    let watch_trigger = opt_bool(params, "watch_trigger")?;
    let check_now = opt_bool(params, "check_now")?.unwrap_or(false);

    if let Some(ms) = debounce_ms
        && ms > MAX_DEBOUNCE_MS
    {
        return Err(RpcError::new(
            INVALID_PARAMS,
            codes::BAD_DEBOUNCE,
            format!("debounce_ms must be at most {MAX_DEBOUNCE_MS} (got {ms})"),
            format!("choose debounce_ms between 0 and {MAX_DEBOUNCE_MS}"),
        ));
    }

    if enabled.is_some()
        || debounce_ms.is_some()
        || watch_trigger.is_some()
        || check_now
        || !world.contains_resource::<LaunchCodeWatch>()
    {
        let mut watch = world.remove_resource::<LaunchCodeWatch>().unwrap_or_default();
        if let Some(ms) = debounce_ms {
            let _ = watch.set_debounce_ms(ms);
        }
        if let Some(flag) = watch_trigger {
            watch.set_watch_trigger(flag);
        }
        if let Some(flag) = enabled {
            watch.set_enabled(flag);
        }
        world.insert_resource(watch);
    }

    // Pump once when settings changed or `check_now` was asked so `watching` reflects live state.
    if enabled.is_some() || check_now || watch_trigger.is_some() {
        pump_launch_code_watch(world);
    }

    let project = active_project_root(world);
    let launcher = world.get_resource::<Launcher>();
    let snapshot = world
        .get_resource::<LaunchCodeWatch>()
        .map(|w| w.snapshot(project.as_deref(), launcher))
        .unwrap_or_else(|| LaunchCodeWatch::default().snapshot(project.as_deref(), launcher));
    Ok(snapshot.to_json())
}

/// Extension agent method for launched-game IDE code watching (`editor.launch_code_watch`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.launch_code_watch",
            tool: "launch_code_watch",
            description: "Read or configure automatic code reload into the running launched game on IDE \
                saves (*.rs, Cargo.toml) and <project>/.regia/launch/reload-trigger (COD-01, spec 20 § 7.1, \
                ADR-14453). Edits arriving mid-reload coalesce into one follow-up reload (reload_owed). \
                Refusals: launch_watch_bad_debounce, launch_watch_bad_params.",
            params: &[
                ParamSchema {
                    name: "enabled",
                    kind: "boolean",
                    required: false,
                    description: "Enable or disable automatic launched-game code reload on IDE saves and triggers.",
                },
                ParamSchema {
                    name: "debounce_ms",
                    kind: "integer",
                    required: false,
                    description: "Quiet delay in milliseconds (0..=30000) after the last source save before reloading.",
                },
                ParamSchema {
                    name: "watch_trigger",
                    kind: "boolean",
                    required: false,
                    description: "Enable or disable polling <project>/.regia/launch/reload-trigger.",
                },
                ParamSchema {
                    name: "check_now",
                    kind: "boolean",
                    required: false,
                    description: "true pumps pending source and trigger events immediately before answering.",
                },
            ],
            result: "{ enabled, watching, debounce_ms, watch_trigger, trigger_path, pending_changes, reload_owed, triggered_reloads, last_changed, watch_error, diagnostics }",
            mutating: true,
            permission: Permission::Build,
        },
        editor_launch_code_watch as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_debounce_matches_hot_reload_quiet_period() {
        assert_eq!(
            Duration::from_millis(DEFAULT_DEBOUNCE_MS),
            crate::hot_reload::QUIET
        );
    }

    #[test]
    fn parse_cargo_diagnostics_skips_aborting_summary_when_errors_exist() {
        let stdout = r#"{"reason":"compiler-message","message":{"message":"cannot find value `foo`","code":{"code":"E0425"},"level":"error","spans":[{"file_name":"game/src/lib.rs","line_start":12,"column_start":5,"is_primary":true}]}}
{"reason":"compiler-message","message":{"message":"aborting due to 1 previous error","code":null,"level":"error","spans":[]}}"#;
        let parsed = parse_cargo_diagnostics(stdout, &[]);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].code.as_deref(), Some("E0425"));
        assert_eq!(parsed[0].file.as_deref(), Some("game/src/lib.rs"));
        assert_eq!(parsed[0].line, Some(12));
        assert_eq!(parsed[0].column, Some(5));
    }

    #[test]
    fn note_source_change_ignores_non_code_and_tracks_relative_path() {
        let mut watch = LaunchCodeWatch::default();
        let root = PathBuf::from("/tmp/example-project");
        watch.watched_root = Some(root.clone());
        let now = Instant::now();
        assert!(!watch.note_source_change(&root.join("assets/a.png"), now));
        assert_eq!(watch.pending_changes, 0);
        assert!(watch.note_source_change(&root.join("game/src/player.rs"), now));
        assert_eq!(watch.pending_changes, 1);
        assert_eq!(watch.last_changed.as_deref(), Some("game/src/player.rs"));
    }

    /// A watcher fed from a test channel instead of the OS.
    fn fed_watcher(
        canonical_root: Option<PathBuf>,
    ) -> (
        CodeSourceWatcher,
        std::sync::mpsc::Sender<Result<notify::Event, notify::Error>>,
    ) {
        let (unused_tx, _unused_rx) = std::sync::mpsc::channel();
        let os = notify::RecommendedWatcher::new(unused_tx, notify::Config::default()).expect("watcher");
        let (tx, rx) = std::sync::mpsc::channel();
        (CodeSourceWatcher::from_parts(os, rx, canonical_root), tx)
    }

    fn modified(path: PathBuf) -> Result<notify::Event, notify::Error> {
        Ok(
            notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Data(
                notify::event::DataChange::Content,
            )))
            .add_path(path),
        )
    }

    #[test]
    fn build_output_storm_is_not_a_source_change() {
        let root = PathBuf::from("/work/proj");
        let (watcher, tx) = fed_watcher(None);
        for i in 0..2000 {
            tx.send(modified(
                root.join(format!("launcher/target/debug/deps/x{i}.rlib")),
            ))
            .expect("send");
        }
        let (paths, rescan) = watcher.drain_paths(&root);
        assert!(paths.is_empty(), "{paths:?}");
        assert!(!rescan, "ignored build output must not count as a source change");

        tx.send(modified(root.join("launcher/src/main.rs")))
            .expect("send");
        let mut found = Vec::new();
        for _ in 0..8 {
            let (paths, rescan) = watcher.drain_paths(&root);
            assert!(!rescan);
            found.extend(paths);
        }
        assert_eq!(found, vec![root.join("launcher/src/main.rs")]);
    }

    #[test]
    fn rescan_flag_counts_as_a_possible_change() {
        let root = PathBuf::from("/work/proj");
        let (watcher, tx) = fed_watcher(None);
        tx.send(Ok(
            notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan)
        ))
        .expect("send");
        let (_, rescan) = watcher.drain_paths(&root);
        assert!(rescan, "a rescan means saves may have been missed");
    }

    #[test]
    fn canonical_event_paths_map_back_to_the_project_root() {
        let root = PathBuf::from("/work/build/proj");
        let canonical = PathBuf::from("/private/work/build/proj");
        let (watcher, tx) = fed_watcher(Some(canonical.clone()));
        tx.send(modified(canonical.join("launcher/src/main.rs")))
            .expect("send");
        let (paths, _) = watcher.drain_paths(&root);
        assert_eq!(paths, vec![root.join("launcher/src/main.rs")]);
    }

    #[test]
    fn access_events_do_not_trigger_reload() {
        assert!(!is_content_event(&notify::EventKind::Access(
            notify::event::AccessKind::Open(notify::event::AccessMode::Read)
        )));
        assert!(!is_content_event(&notify::EventKind::Modify(
            notify::event::ModifyKind::Metadata(notify::event::MetadataKind::AccessTime)
        )));
        assert!(is_content_event(&notify::EventKind::Modify(
            notify::event::ModifyKind::Data(notify::event::DataChange::Content)
        )));
        assert!(is_content_event(&notify::EventKind::Create(
            notify::event::CreateKind::File
        )));
        assert!(is_content_event(&notify::EventKind::Remove(
            notify::event::RemoveKind::File
        )));
    }
}
