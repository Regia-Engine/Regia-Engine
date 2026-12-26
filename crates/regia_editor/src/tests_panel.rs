// SPDX-License-Identifier: MPL-2.0
//! The Tests panel (`docs/specs/41-functional-tests-and-session-harness.md` § 6): the open level's
//! functional tests with their tags, owner and last verdict, a run of a selection in
//! play-in-editor, the report with its step names, and the placed entity a click opens. Placed
//! tests draw a box and a line to their viewpoint.
//!
//! The run itself is the play world's [`Runner`] (the agent's `functest.*` are the primary
//! surface). The panel queues a run in [`TestsPanel`]; [`pump`] starts it in the play session and
//! brings the report back, so a human and an agent read one model (`editor.tests_panel_state`,
//! `editor.tests_panel_run`, `book/agents/functional-tests.md`).

use std::collections::{BTreeMap, BTreeSet};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_framework::functional::presets::{self as preset_file, TEST_PRESETS_PATH, TestPresetsFile};
use regia_framework::functional::{
    FunctionalTest, RunOptions, Runner, Selection, TestReport, Verdict, discover,
};
use regia_scene::prelude::{EntityGuid, Name};
use serde_json::{Value, json};

use crate::level_io::OpenLevel;
use crate::pie::{PieRequest, PieRequests, PieSession, PieStatus};
use crate::screenshot_compare::{CompareOptions, Picture, Review, Tolerance, TolerancePreset};
use crate::tests_view::{
    self, BUILTIN_PRESETS, GroupBy, MAX_REPEAT, RowStatus, RunSettings, StatusToggles, TestPreset,
    TextFilter, TreeLine, TriState, ViewRow, builtin_preset, check_state, tree_lines, view_rows, visible,
};
use crate::viewport_agent::Handler;

/// One test of the open level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestRow {
    /// Name.
    pub name: String,
    /// Tags.
    pub tags: Vec<String>,
    /// Owner.
    pub owner: String,
    /// What it checks.
    pub description: String,
    /// Disabled tests are listed and skipped.
    pub enabled: bool,
    /// The placed entity.
    pub entity: Entity,
}

/// The progress of the run in the play world.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunProgress {
    /// Tests finished in this repetition.
    pub done: usize,
    /// Tests the repetition takes.
    pub total: usize,
    /// The test running now.
    pub test: Option<String>,
    /// Its current step.
    pub step: Option<String>,
    /// Wall time since the run started.
    pub elapsed_ms: u64,
    /// Expected wall time of the repetition, from the mean time of the finished tests.
    pub estimate_ms: Option<u64>,
    /// The repetition, from 1.
    pub repetition: u32,
    /// A stop was asked for: the current test finishes, the rest stay not run.
    pub stopping: bool,
}

impl RunProgress {
    /// The agent's view.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "done": self.done,
            "total": self.total,
            "test": self.test,
            "step": self.step,
            "elapsed_ms": self.elapsed_ms,
            "estimate_ms": self.estimate_ms,
            "repetition": self.repetition,
            "stopping": self.stopping,
        })
    }
}

/// The filtered and grouped view, rebuilt when its inputs change.
#[derive(Clone, Debug, Default, PartialEq)]
struct ViewCache {
    key: u64,
    rows: Vec<ViewRow>,
    shown: Vec<usize>,
    lines: Vec<TreeLine>,
}

/// The panel's model.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct TestsPanel {
    /// The tests, in run order.
    pub rows: Vec<TestRow>,
    /// The open level the paths name.
    pub level: String,
    /// Names ticked for a run (none: all).
    pub chosen: BTreeSet<String>,
    /// A run waiting for the play session.
    pending: Option<Selection>,
    /// A run is going on in the play world.
    pub running: bool,
    /// The last report (during a run: the report so far).
    pub report: Option<TestReport>,
    /// What the panel last had to say.
    pub status: String,
    /// Filter text ([`crate::tests_view::TextFilter`]).
    pub filter: String,
    /// Which results are shown.
    pub toggles: StatusToggles,
    /// How the tree groups.
    pub group: GroupBy,
    /// Keys of folded groups.
    pub collapsed: BTreeSet<String>,
    /// Saved presets, by name: the project's `config/test_presets.ron` when a project is open
    /// ([`load_presets`]), else the ones saved in this session.
    pub presets: BTreeMap<String, TestPreset>,
    /// Settings of the next run.
    pub run_settings: RunSettings,
    /// Tests the last applied preset names that the level does not have.
    pub missing: Vec<String>,
    /// The running repetition's progress.
    pub progress: RunProgress,
    /// Screenshot reviews of this session, one per test and backend.
    pub reviews: Vec<Review>,
    stop_requested: bool,
    repeats_left: u32,
    /// Level path and project root captured when the run was queued. The per-frame pump reuses
    /// them so a running panel does not rebuild those strings every editor frame.
    launch_level: String,
    launch_root: Option<std::path::PathBuf>,
    last_selection: Option<Selection>,
    started_at: Option<std::time::Instant>,
    revision: u64,
    cache: ViewCache,
    preset_name: String,
    confirm_overwrite: Option<String>,
    presets_root: Option<std::path::PathBuf>,
    /// Effective session targets for this run. Empty when no session is selected.
    pub target_instances: Vec<String>,
}

impl TestsPanel {
    fn view_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (
            self.revision,
            &self.filter,
            self.toggles,
            self.group,
            &self.collapsed,
        )
            .hash(&mut hasher);
        hasher.finish()
    }

    /// Rebuilds the view when the tests, the results, the filter, the toggles, the grouping or
    /// the folded groups changed since the last call.
    pub fn update_view(&mut self) {
        let key = self.view_key().max(1);
        if self.cache.key == key {
            return;
        }
        let rows = view_rows(&self.rows, self.report.as_ref(), &self.level);
        let shown = visible(&rows, &TextFilter::parse(&self.filter), &self.toggles);
        let lines = tree_lines(&rows, &shown, self.group, &self.collapsed);
        self.cache = ViewCache {
            key,
            rows,
            shown,
            lines,
        };
    }

    /// Every test as the view sees it (call [`TestsPanel::update_view`] first).
    #[must_use]
    pub fn view_rows(&self) -> &[ViewRow] {
        &self.cache.rows
    }

    /// The indices of the shown tests into [`TestsPanel::view_rows`].
    #[must_use]
    pub fn shown(&self) -> &[usize] {
        &self.cache.shown
    }

    /// The tree lines of the shown tests.
    #[must_use]
    pub fn lines(&self) -> &[TreeLine] {
        &self.cache.lines
    }

    fn set_report(&mut self, report: Option<TestReport>) {
        self.report = report;
        self.revision += 1;
    }

    /// Selects exactly the shown tests. Answers how many.
    pub fn select_visible(&mut self) -> usize {
        self.update_view();
        self.chosen = self
            .cache
            .shown
            .iter()
            .filter_map(|&i| self.cache.rows.get(i))
            .map(|row| row.name.clone())
            .collect();
        self.chosen.len()
    }

    /// Ticks or unticks every member of a tree line.
    pub fn set_checked(&mut self, members: &[usize], on: bool) {
        for &i in members {
            let Some(row) = self.cache.rows.get(i) else {
                continue;
            };
            if on {
                self.chosen.insert(row.name.clone());
            } else {
                self.chosen.remove(&row.name);
            }
        }
    }

    /// The current selection, view and run settings as a preset named `name`.
    #[must_use]
    pub fn current_preset(&self, name: &str) -> TestPreset {
        TestPreset {
            name: name.to_owned(),
            selection: self.chosen.iter().cloned().collect(),
            filter: self.filter.clone(),
            statuses: self.toggles,
            group: self.group,
            run: self.run_settings,
        }
    }

    /// Saves the current state as preset `name`. An existing preset is replaced only with
    /// `overwrite`; built-in names are refused.
    ///
    /// # Errors
    ///
    /// `bad_params` for an empty, too long or control-character name, `builtin_preset`,
    /// `preset_exists`.
    pub fn save_preset(&mut self, name: &str, overwrite: bool) -> Result<(), RpcError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(reason("bad_params", "a preset needs a name"));
        }
        if BUILTIN_PRESETS.contains(&name) {
            return Err(reason(
                "builtin_preset",
                &format!("`{name}` is a built-in preset"),
            ));
        }
        if let Some(problem) = preset_file::preset_name_problem(name) {
            return Err(reason("bad_params", &format!("the preset name {problem}")));
        }
        if self.presets.contains_key(name) && !overwrite {
            return Err(reason(
                "preset_exists",
                &format!("a preset named `{name}` exists; overwrite it to replace it"),
            ));
        }
        let preset = self.current_preset(name);
        self.presets.insert(name.to_owned(), preset);
        Ok(())
    }

    /// Applies preset `name`: the selection (of the tests the level has), filter, toggles,
    /// grouping and run settings. Answers the selected names the level does not have; they are
    /// also kept in [`TestsPanel::missing`].
    ///
    /// # Errors
    ///
    /// `unknown_preset`.
    pub fn apply_preset(&mut self, name: &str) -> Result<Vec<String>, RpcError> {
        self.update_view();
        let preset = builtin_preset(name, &self.cache.rows)
            .or_else(|| self.presets.get(name).cloned())
            .ok_or_else(|| reason("unknown_preset", &format!("no preset is named `{name}`")))?;
        let (present, missing): (Vec<String>, Vec<String>) = preset
            .selection
            .into_iter()
            .partition(|test| self.rows.iter().any(|row| row.name == *test));
        self.chosen = present.into_iter().collect();
        self.filter = preset.filter;
        self.toggles = preset.statuses;
        self.group = preset.group;
        self.run_settings = preset.run;
        self.missing = missing.clone();
        self.status = if missing.is_empty() {
            format!("preset {name} applied")
        } else {
            format!("preset {name} applied; missing: {}", missing.join(", "))
        };
        Ok(missing)
    }

    /// Deletes a saved preset.
    ///
    /// # Errors
    ///
    /// `builtin_preset`, `unknown_preset`.
    pub fn delete_preset(&mut self, name: &str) -> Result<(), RpcError> {
        if BUILTIN_PRESETS.contains(&name) {
            return Err(reason(
                "builtin_preset",
                &format!("`{name}` is a built-in preset"),
            ));
        }
        self.presets
            .remove(name)
            .map(|_| ())
            .ok_or_else(|| reason("unknown_preset", &format!("no preset is named `{name}`")))
    }

    /// The names of every preset: built-ins first, then the saved ones.
    #[must_use]
    pub fn preset_names(&self) -> Vec<String> {
        BUILTIN_PRESETS
            .iter()
            .map(|name| (*name).to_owned())
            .chain(self.presets.keys().cloned())
            .collect()
    }

    /// The CSV of the shown rows.
    ///
    /// # Errors
    ///
    /// `no_run` before any report, `nothing_visible` when the filter shows nothing,
    /// `export_failed`.
    pub fn export_csv(&mut self) -> Result<(String, usize), RpcError> {
        self.update_view();
        if self.report.is_none() {
            return Err(reason("no_run", "run the tests before exporting their results"));
        }
        if self.cache.shown.is_empty() {
            return Err(reason("nothing_visible", "the filter shows no test"));
        }
        let text =
            tests_view::csv(&self.cache.rows, &self.cache.shown).map_err(|e| reason("export_failed", &e))?;
        Ok((text, self.cache.shown.len()))
    }

    /// The selected shown rows as tab-separated text.
    pub fn selected_tsv(&mut self) -> String {
        self.update_view();
        tests_view::tsv(&self.cache.rows, &self.cache.shown, &self.chosen)
    }

    /// The last verdict of a test.
    #[must_use]
    pub fn verdict_of(&self, name: &str) -> Option<Verdict> {
        self.report
            .as_ref()?
            .tests
            .iter()
            .find(|test| test.name == name)
            .map(|test| test.verdict)
    }
}

/// Reads the project's `config/test_presets.ron` into [`TestsPanel::presets`]. Without an open
/// project the panel keeps the presets of this session.
///
/// # Errors
///
/// `test_presets_unreadable` when the file exists and does not read or parse; the panel keeps
/// what it had and the file is never overwritten.
pub fn load_presets(world: &mut World) -> Result<(), RpcError> {
    let Some(root) = crate::mesh_source::project_root(world) else {
        return Ok(());
    };
    let loaded = preset_file::load(&root);
    let mut panel = world.get_resource_or_insert_with(TestsPanel::default);
    let file = loaded.map_err(|e| {
        let err = reason("test_presets_unreadable", &e.0);
        panel.status.clone_from(&err.message);
        err
    })?;
    panel.presets = file.presets.into_iter().map(|p| (p.name.clone(), p)).collect();
    panel.presets_root = Some(root);
    Ok(())
}

/// Writes the panel's presets to the project's `config/test_presets.ron` (atomically). Nothing to
/// write without an open project.
fn write_presets(world: &mut World) -> Result<(), RpcError> {
    let Some(root) = crate::mesh_source::project_root(world) else {
        return Ok(());
    };
    let file = TestPresetsFile {
        presets: world
            .get_resource_or_insert_with(TestsPanel::default)
            .presets
            .values()
            .cloned()
            .collect(),
        ..TestPresetsFile::default()
    };
    if let Err(e) = preset_file::save(&root, &file) {
        // The file is unchanged: read it back so the panel shows what is stored.
        let _ = load_presets(world);
        return Err(reason("test_presets_io", &e.0));
    }
    Ok(())
}

/// Saves the current selection, view and run settings as preset `name` in the project's presets
/// file, read again first so presets saved meanwhile (another editor, a commit) are kept.
///
/// # Errors
///
/// [`TestsPanel::save_preset`]'s codes, `test_presets_unreadable`, `test_presets_io`.
pub fn save_preset_to_project(world: &mut World, name: &str, overwrite: bool) -> Result<(), RpcError> {
    load_presets(world)?;
    world
        .get_resource_or_insert_with(TestsPanel::default)
        .save_preset(name, overwrite)?;
    write_presets(world)
}

/// Deletes preset `name` from the project's presets file (read again first).
///
/// # Errors
///
/// [`TestsPanel::delete_preset`]'s codes, `test_presets_unreadable`, `test_presets_io`.
pub fn delete_preset_from_project(world: &mut World, name: &str) -> Result<(), RpcError> {
    load_presets(world)?;
    world
        .get_resource_or_insert_with(TestsPanel::default)
        .delete_preset(name)?;
    write_presets(world)
}

/// Applies preset `name` as stored in the project's presets file (or a built-in). Answers the
/// selected tests the level does not have.
///
/// # Errors
///
/// `unknown_preset`, `test_presets_unreadable`.
pub fn apply_saved_preset(world: &mut World, name: &str) -> Result<Vec<String>, RpcError> {
    load_presets(world)?;
    world
        .get_resource_or_insert_with(TestsPanel::default)
        .apply_preset(name)
}

fn level_name(world: &World) -> String {
    world
        .get_resource::<OpenLevel>()
        .and_then(|open| open.path.as_ref())
        .map_or_else(String::new, |path| path.display().to_string())
}

/// Reads the open level's tests into the panel.
pub fn refresh(world: &mut World) {
    let level = level_name(world);
    let rows: Vec<TestRow> = discover(world, &level)
        .into_iter()
        .map(|found| TestRow {
            name: found.name,
            tags: found.test.tags,
            owner: found.test.owner,
            description: found.test.description,
            enabled: found.test.enabled,
            entity: found.entity,
        })
        .collect();
    let mut panel = world.get_resource_or_insert_with(TestsPanel::default);
    panel
        .chosen
        .retain(|name| rows.iter().any(|row| row.name == *name));
    if panel.rows != rows || panel.level != level {
        panel.rows = rows;
        panel.level = level;
        panel.revision += 1;
    }
    let root = crate::mesh_source::project_root(world);
    if root.is_some() && world.resource::<TestsPanel>().presets_root != root {
        // The status line already names an unreadable file.
        let _ = load_presets(world);
    }
}

/// Queues a run of the chosen tests (all when none is), starting play when it is stopped.
/// Answers the tests the run takes; zero is an error, a run of nothing is not a pass.
pub fn request_run(world: &mut World) -> Result<usize, RpcError> {
    refresh(world);
    let targets: Vec<String> = world
        .get_resource::<crate::remote_sessions::RemoteSessions>()
        .map(|sessions| {
            sessions
                .effective_target_ids(crate::remote_sessions::ToolKind::Tests)
                .into_iter()
                .collect()
        })
        .unwrap_or_default();
    let playing = world
        .get_resource::<PieStatus>()
        .is_some_and(|status| status.mode.is_some());
    let root = crate::mesh_source::project_root(world);
    let mut panel = world.get_resource_or_insert_with(TestsPanel::default);
    panel.target_instances = targets;
    if panel.running {
        return Err(reason("already_running", "a run is in progress"));
    }
    let names: Vec<String> = panel.chosen.iter().cloned().collect();
    let count = panel
        .rows
        .iter()
        .filter(|row| row.enabled && (names.is_empty() || names.contains(&row.name)))
        .count();
    if count == 0 {
        return Err(reason("no_tests", "no enabled functional test is selected"));
    }
    let selection = Selection {
        name_globs: names,
        tags: Vec::new(),
    };
    panel.pending = Some(selection.clone());
    panel.last_selection = Some(selection);
    let launch_level = panel.level.clone();
    panel.launch_level = launch_level;
    panel.launch_root = root;
    panel.repeats_left = panel.run_settings.repeat.clamp(1, MAX_REPEAT) - 1;
    panel.stop_requested = false;
    panel.progress = RunProgress {
        total: count,
        repetition: 1,
        ..RunProgress::default()
    };
    panel.status = format!("{count} test(s) queued");
    if !playing {
        world
            .get_resource_or_insert_with::<PieRequests>(Default::default)
            .push(PieRequest::Play);
    }
    Ok(count)
}

fn error_code(err: &RpcError) -> &str {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn reason(code: &str, message: &str) -> RpcError {
    RpcError::new(
        regia_agent::protocol::INVALID_PARAMS,
        code,
        message,
        "editor.tests_panel_state lists the tests; book/agents/functional-tests.md lists the reasons",
    )
}

/// Each editor frame: starts a queued run in the play session and collects a finished report.
pub fn pump(world: &mut World, session: Option<&mut PieSession>) {
    let Some(session) = session else {
        // Play stopped under a running test: the run is gone with its world.
        if let Some(mut panel) = world.get_resource_mut::<TestsPanel>()
            && panel.running
        {
            panel.running = false;
            panel.status = "play stopped before the run ended".to_owned();
        }
        return;
    };
    // Idle play does not touch the panel: building the level path here allocated every editor frame.
    let active = world
        .get_resource::<TestsPanel>()
        .is_some_and(|panel| panel.running || panel.pending.is_some() || panel.stop_requested);
    if !active {
        return;
    }
    let play = session.app.world_mut();
    let Some(mut panel) = world.get_resource_mut::<TestsPanel>() else {
        return;
    };
    pump_world(&mut panel, play);
}

/// Asks the running test to finish; the tests after it stay not run and no repetition follows.
///
/// # Errors
///
/// `not_running` when nothing is queued or running.
pub fn request_stop(world: &mut World) -> Result<(), RpcError> {
    let mut panel = world.get_resource_or_insert_with(TestsPanel::default);
    if !panel.running && panel.pending.is_none() {
        return Err(reason("not_running", "no run is queued or in progress"));
    }
    if panel.pending.take().is_some() && !panel.running {
        panel.status = "run cancelled before it started".to_owned();
        return Ok(());
    }
    panel.stop_requested = true;
    panel.progress.stopping = true;
    panel.repeats_left = 0;
    panel.status = "stopping after the current test".to_owned();
    Ok(())
}

fn failed_any(report: &TestReport) -> bool {
    report
        .tests
        .iter()
        .any(|t| !t.skipped && matches!(t.verdict, Verdict::Failed | Verdict::Aborted | Verdict::Undecided))
}

fn launch_options(panel: &TestsPanel) -> RunOptions {
    RunOptions {
        level: panel.launch_level.clone(),
        project_root: panel.launch_root.clone(),
        reload_each_test: panel.run_settings.isolated_reload,
        ..RunOptions::default()
    }
}

fn pump_world(panel: &mut TestsPanel, play: &mut World) {
    let _span = tracing::debug_span!(target: "regia_editor", "tests_panel_pump").entered();
    let Some(mut runner) = play.get_resource_mut::<Runner>() else {
        if panel.pending.take().is_some() {
            panel.status = "no_runner: this play session has no functional-test runner".to_owned();
        }
        return;
    };
    if let Some(selection) = panel.pending.take() {
        runner.start(selection, launch_options(panel));
        panel.running = true;
        panel.started_at = Some(std::time::Instant::now());
        panel.status = "running".to_owned();
    }
    if !panel.running {
        return;
    }
    if std::mem::take(&mut panel.stop_requested) {
        runner.finish_after_current();
    }
    let failed = failed_any(runner.report());
    if panel.run_settings.stop_on_failure && failed && !panel.progress.stopping {
        runner.finish_after_current();
        panel.repeats_left = 0;
        panel.progress.stopping = true;
    }
    let (done, total) = runner.progress();
    let elapsed_ms = panel.started_at.map_or(0, |at| {
        u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX)
    });
    if total > 0 {
        panel.progress.total = total;
    }
    // Copy the name and the step only when they change. `Runner::status` builds a new `String`
    // every call, which this frame would otherwise do for the whole run.
    let test_name = runner.current_test_name().filter(|name| !name.is_empty());
    if panel.progress.test.as_deref() != test_name {
        panel.progress.test = test_name.map(str::to_owned);
    }
    let step = runner.current_step();
    if panel.progress.step.as_deref() != step {
        panel.progress.step = step.map(str::to_owned);
    }
    panel.progress.elapsed_ms = elapsed_ms;
    panel.progress.estimate_ms =
        (done > 0).then(|| elapsed_ms.saturating_mul(panel.progress.total as u64) / done as u64);
    // The report before discovery is the previous run (or empty). Publishing it here made a
    // cancel-before-open look like a finished run.
    let report_len = panel.report.as_ref().map_or(usize::MAX, |r| r.tests.len());
    if runner.has_opened_set() && (done != panel.progress.done || runner.report().tests.len() != report_len) {
        panel.progress.done = done;
        let partial = runner.report().clone();
        panel.set_report(Some(partial));
    }
    if !runner.is_done() {
        return;
    }
    if !runner.has_opened_set() {
        // The start never discovered tests. Keep the previous report (or none) so an export
        // still answers `no_run` instead of an empty run.
        panel.running = false;
        panel.progress.stopping = false;
        panel.progress.test = None;
        panel.progress.step = None;
        panel.status = "run cancelled before it started".to_owned();
        return;
    }
    let report = runner.report().clone();
    if panel.repeats_left > 0 && !panel.progress.stopping && !(panel.run_settings.stop_on_failure && failed) {
        panel.repeats_left -= 1;
        if let Some(selection) = panel.last_selection.clone() {
            runner.start(selection, launch_options(panel));
            panel.progress.repetition += 1;
            panel.progress.done = 0;
            panel.started_at = Some(std::time::Instant::now());
            panel.set_report(Some(report));
            return;
        }
    }
    panel.status = summary(&report);
    if panel.progress.repetition > 1 {
        panel.status = format!("{} (repetition {})", panel.status, panel.progress.repetition);
    }
    panel.set_report(Some(report));
    panel.running = false;
    panel.progress.test = None;
    panel.progress.step = None;
    panel.progress.stopping = false;
}

/// The counts of a report.
#[must_use]
pub fn summary(report: &TestReport) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for test in &report.tests {
        *counts
            .entry(format!("{:?}", test.verdict).to_lowercase())
            .or_default() += 1;
    }
    let parts: Vec<String> = counts
        .iter()
        .map(|(verdict, n)| format!("{n} {verdict}"))
        .collect();
    parts.join(", ")
}

/// Selects a test's placed entity.
pub fn open_test(world: &mut World, entity: Entity) {
    world
        .get_resource_or_insert_with(crate::selection::Selection::default)
        .select(entity, crate::selection::SelectMode::Replace);
}

/// The gizmo of placed tests: a box at each test, a line to its viewpoint (spec 41 § 6), with the
/// names and anchors the viewport labels.
#[must_use]
pub fn test_gizmos(world: &World) -> Vec<TestGizmo> {
    let color = egui::Color32::from_rgb(120, 220, 120);
    let mut out = Vec::new();
    for entity_ref in world.iter_entities() {
        let Some(test) = entity_ref.get::<FunctionalTest>() else {
            continue;
        };
        let entity = entity_ref.id();
        let Some(at) = crate::viewport::world_position(world, entity) else {
            continue;
        };
        let mut segments = box_segments(at, 0.5, color);
        if let Some(guid) = test.viewpoint.as_deref()
            && let Some(view) = world
                .iter_entities()
                .find(|e| e.get::<EntityGuid>().is_some_and(|g| g.to_string() == guid))
                .and_then(|e| crate::viewport::world_position(world, e.id()))
        {
            segments.push((at, view, color));
        }
        let name = entity_ref
            .get::<Name>()
            .map_or_else(|| "test".to_owned(), |n| n.as_str().to_owned());
        out.push(TestGizmo {
            name,
            anchor: at + Vec3::Y * 0.5,
            segments,
        });
    }
    out
}

/// What the viewport draws for one placed test.
#[derive(Clone, Debug, PartialEq)]
pub struct TestGizmo {
    /// The label.
    pub name: String,
    /// Where the label goes.
    pub anchor: Vec3,
    /// The lines.
    pub segments: Vec<(Vec3, Vec3, egui::Color32)>,
}

/// The twelve edges of a cube of half-size `half` around `at`.
fn box_segments(at: Vec3, half: f32, color: egui::Color32) -> Vec<(Vec3, Vec3, egui::Color32)> {
    let corner = |x: f32, y: f32, z: f32| at + Vec3::new(x, y, z) * half;
    let mut out = Vec::with_capacity(13);
    for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
        out.push((corner(x, y, -1.0), corner(x, y, 1.0), color));
    }
    for z in [-1.0, 1.0] {
        for (a, b) in [
            ((-1.0, -1.0), (1.0, -1.0)),
            ((1.0, -1.0), (1.0, 1.0)),
            ((1.0, 1.0), (-1.0, 1.0)),
            ((-1.0, 1.0), (-1.0, -1.0)),
        ] {
            out.push((corner(a.0, a.1, z), corner(b.0, b.1, z), color));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// egui
// ---------------------------------------------------------------------------

/// What the Tests panel shows when it has no tests listed (ADR-8586).
pub const TESTS_EMPTY: crate::l10n::EdStr = ed_str!(
    "ed-tests-panel-no-tests-listed",
    "No tests listed. Press Refresh to look for the project's tests."
);

fn status_label(status: RowStatus) -> String {
    match status {
        RowStatus::Passed => tr!("ed-tests-panel-status-passed", "Passed"),
        RowStatus::Failed => tr!("ed-tests-panel-status-failed", "Failed"),
        RowStatus::Errored => tr!("ed-tests-panel-status-errored", "Errored"),
        RowStatus::Skipped => tr!("ed-tests-panel-status-skipped", "Skipped"),
        RowStatus::NotRun => tr!("ed-tests-panel-status-not-run", "Not run"),
    }
}

fn group_label(group: GroupBy) -> String {
    match group {
        GroupBy::Path => tr!("ed-tests-panel-group-path", "Path"),
        GroupBy::Tag => tr!("ed-tests-panel-group-tag", "Tag"),
        GroupBy::Level => tr!("ed-tests-panel-group-level", "Level"),
        GroupBy::Result => tr!("ed-tests-panel-group-result", "Result"),
    }
}

fn status_color(ui: &egui::Ui, status: RowStatus) -> egui::Color32 {
    let accents = &crate::theme::ui_tokens(ui.ctx()).accents;
    match status {
        RowStatus::Passed => accents.ok,
        RowStatus::Failed | RowStatus::Errored => accents.error_text,
        RowStatus::Skipped | RowStatus::NotRun => ui.visuals().weak_text_color(),
    }
}

/// What a click in the panel asks for, applied after drawing.
#[derive(Default)]
struct PanelActions {
    refresh: bool,
    run: bool,
    stop: bool,
    open: Option<Entity>,
    save_csv: bool,
    accept: Option<(String, String)>,
    load_presets: bool,
    apply_preset: Option<String>,
    save_preset: Option<(String, bool)>,
    delete_preset: Option<String>,
}

fn toolbar(ui: &mut egui::Ui, panel: &mut TestsPanel, acts: &mut PanelActions) {
    ui.horizontal_wrapped(|ui| {
        acts.refresh = ui.button(tr!("ed-tests-panel-refresh", "Refresh")).clicked();
        let label = if panel.chosen.is_empty() {
            tr!("ed-tests-panel-run-all", "Run all")
        } else {
            tr!("ed-tests-panel-run-selected", "Run selected")
        };
        acts.run = ui.add_enabled(!panel.running, egui::Button::new(label)).clicked();
        acts.stop = ui
            .add_enabled(
                panel.running && !panel.progress.stopping,
                egui::Button::new(tr!("ed-tests-panel-stop", "Stop")),
            )
            .on_hover_text(tr!(
                "ed-tests-panel-stop-hint",
                "Finish the current test, then stop; the rest stay not run"
            ))
            .clicked();
        let repeat = tr!("ed-tests-panel-repeat", "Repeat");
        ui.label(&repeat);
        let mut count = panel.run_settings.repeat;
        let response = ui.add(egui::DragValue::new(&mut count).range(1..=MAX_REPEAT));
        crate::a11y_audit::named_drag_value(response, &repeat, f64::from(count));
        panel.run_settings.repeat = count;
        ui.checkbox(
            &mut panel.run_settings.stop_on_failure,
            tr!("ed-tests-panel-stop-on-failure", "Stop on first failure"),
        );
        ui.checkbox(
            &mut panel.run_settings.isolated_reload,
            tr!("ed-tests-panel-isolated", "Reload level per test"),
        );
    });
    ui.horizontal_wrapped(|ui| {
        let filter_name = tr!("ed-tests-panel-filter", "Filter tests");
        let response = ui.add(
            crate::controls::floor_singleline(ui, &mut panel.filter)
                .hint_text(tr!("ed-tests-panel-filter-hint", "name, tag:smoke, -excluded"))
                .desired_width(180.0),
        );
        crate::a11y_audit::spoken_only(response, egui::WidgetType::TextEdit, &filter_name);
        for status in RowStatus::ALL {
            let flag = panel.toggles.flag_mut(status);
            ui.toggle_value(flag, status_label(status));
        }
        ui.toggle_value(
            &mut panel.toggles.has_warnings,
            tr!("ed-tests-panel-has-warnings", "Has warnings"),
        );
        egui::ComboBox::from_id_salt("tests-panel-group")
            .selected_text(tr!(
                "ed-tests-panel-group-by",
                "Group: { $group }",
                group = group_label(panel.group)
            ))
            .show_ui(ui, |ui| {
                for group in GroupBy::ALL {
                    ui.selectable_value(&mut panel.group, group, group_label(group));
                }
            });
        if ui
            .button(tr!("ed-tests-panel-select-visible", "Select visible"))
            .clicked()
        {
            panel.select_visible();
        }
        if ui
            .button(tr!("ed-tests-panel-clear-selection", "Clear selection"))
            .clicked()
        {
            panel.chosen.clear();
        }
    });
    presets_row(ui, panel, acts);
    ui.horizontal_wrapped(|ui| {
        panel.update_view();
        let exportable = panel.report.is_some() && !panel.shown().is_empty();
        acts.save_csv = ui
            .add_enabled(
                exportable,
                egui::Button::new(tr!("ed-tests-panel-export-csv", "Export CSV")),
            )
            .on_disabled_hover_text(tr!(
                "ed-tests-panel-export-disabled",
                "Run the tests and show at least one to export"
            ))
            .clicked();
        if ui
            .add_enabled(
                !panel.chosen.is_empty(),
                egui::Button::new(tr!("ed-tests-panel-copy", "Copy selected")),
            )
            .clicked()
        {
            let text = panel.selected_tsv();
            ui.ctx().copy_text(text);
        }
        ui.label(&panel.status);
    });
}

fn presets_row(ui: &mut egui::Ui, panel: &mut TestsPanel, acts: &mut PanelActions) {
    ui.horizontal_wrapped(|ui| {
        let mut apply = None;
        let opened = egui::ComboBox::from_id_salt("tests-panel-presets")
            .selected_text(tr!("ed-tests-panel-presets", "Presets"))
            .show_ui(ui, |ui| {
                for name in panel.preset_names() {
                    if ui.selectable_label(false, &name).clicked() {
                        apply = Some(name);
                    }
                }
            });
        // Opening the list reads the project's file again, so presets saved elsewhere appear.
        acts.load_presets = opened.response.clicked();
        acts.apply_preset = apply;
        let name_label = tr!("ed-tests-panel-preset-name", "Preset name");
        let response = ui.add(
            crate::controls::floor_singleline(ui, &mut panel.preset_name)
                .hint_text(&name_label)
                .desired_width(120.0),
        );
        crate::a11y_audit::spoken_only(response, egui::WidgetType::TextEdit, &name_label);
        let name = panel.preset_name.trim().to_owned();
        if let Some(pending) = panel.confirm_overwrite.clone() {
            ui.label(tr!(
                "ed-tests-panel-overwrite-ask",
                "Replace preset { $name }?",
                name = pending.clone()
            ));
            if ui.button(tr!("ed-tests-panel-overwrite", "Replace")).clicked() {
                acts.save_preset = Some((pending, true));
                panel.confirm_overwrite = None;
            }
            if ui.button(tr!("ed-tests-panel-cancel", "Cancel")).clicked() {
                panel.confirm_overwrite = None;
            }
        } else if ui
            .add_enabled(
                !name.is_empty(),
                egui::Button::new(tr!("ed-tests-panel-save-preset", "Save preset")),
            )
            .clicked()
        {
            acts.save_preset = Some((name.clone(), false));
        }
        if panel.presets.contains_key(&name)
            && ui
                .button(tr!("ed-tests-panel-delete-preset", "Delete preset"))
                .clicked()
        {
            acts.delete_preset = Some(name.clone());
        }
        if !panel.missing.is_empty() {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).accents.unsaved,
                tr!(
                    "ed-tests-panel-missing",
                    "Missing tests: { $names }",
                    names = panel.missing.join(", ")
                ),
            );
        }
    });
}

fn progress_row(ui: &mut egui::Ui, panel: &TestsPanel) {
    if !panel.running {
        return;
    }
    let p = &panel.progress;
    let fraction = if p.total == 0 {
        0.0
    } else {
        p.done as f32 / p.total as f32
    };
    let text = tr!(
        "ed-tests-panel-progress",
        "{ $done } / { $total } · { $elapsed } s of ~{ $estimate } s · repetition { $repetition }",
        done = p.done,
        total = p.total,
        elapsed = p.elapsed_ms / 1000,
        estimate = p
            .estimate_ms
            .map_or_else(|| "?".to_owned(), |ms| (ms / 1000).to_string()),
        repetition = p.repetition
    );
    ui.add(egui::ProgressBar::new(fraction).text(text));
    if let Some(test) = &p.test {
        ui.label(tr!(
            "ed-tests-panel-current",
            "Running { $test }: { $step }",
            test = test.clone(),
            step = p.step.clone().unwrap_or_default()
        ));
    }
}

fn tree_rows(ui: &mut egui::Ui, panel: &mut TestsPanel, acts: &mut PanelActions) {
    panel.update_view();
    let row_height = ui.spacing().interact_size.y;
    // Point sizes: the editor's UI scale is egui's pixels-per-point, so they scale with it.
    let indent = 14.0;
    let mut fold: Option<String> = None;
    let mut check: Option<(Vec<usize>, bool)> = None;
    let count = panel.lines().len();
    egui::ScrollArea::vertical()
        .id_salt("tests-panel-tree")
        .max_height(ui.available_height() * 0.6)
        .show_rows(ui, row_height, count, |ui, range| {
            for line in &panel.lines()[range] {
                ui.horizontal(|ui| {
                    ui.add_space(line.depth as f32 * indent);
                    let state = check_state(&line.members, panel.view_rows(), &panel.chosen);
                    let mut on = state == TriState::All;
                    let spoken = tr!(
                        "ed-tests-panel-check",
                        "Select { $name }",
                        name = line.label.clone()
                    );
                    let response =
                        ui.add(egui::Checkbox::new(&mut on, "").indeterminate(state == TriState::Some));
                    let response =
                        crate::a11y_audit::spoken_only(response, egui::WidgetType::Checkbox, &spoken);
                    if response.changed() {
                        check = Some((line.members.clone(), on));
                    }
                    match line.test.and_then(|i| panel.view_rows().get(i)) {
                        None => {
                            let folded = panel.collapsed.contains(&line.key);
                            let glyph = if folded { "▶" } else { "▼" };
                            let spoken = if folded {
                                tr!(
                                    "ed-tests-panel-expand",
                                    "Expand { $name }",
                                    name = line.label.clone()
                                )
                            } else {
                                tr!(
                                    "ed-tests-panel-collapse",
                                    "Collapse { $name }",
                                    name = line.label.clone()
                                )
                            };
                            if crate::a11y_audit::glyph_button(ui, glyph, &spoken).clicked() {
                                fold = Some(line.key.clone());
                            }
                            ui.strong(format!("{} ({})", line.label, line.members.len()));
                        }
                        Some(row) => {
                            let response = ui.selectable_label(false, &row.name);
                            if let Some(test) = panel.rows.get(row.index) {
                                let response = if test.description.is_empty() {
                                    response
                                } else {
                                    response.on_hover_text(&test.description)
                                };
                                if response.clicked() {
                                    acts.open = Some(test.entity);
                                }
                            }
                            ui.colored_label(status_color(ui, row.status), status_label(row.status));
                            if row.warnings + row.errors > 0 {
                                ui.weak(tr!(
                                    "ed-tests-panel-counts",
                                    "{ $warnings } warnings, { $errors } errors",
                                    warnings = row.warnings,
                                    errors = row.errors
                                ));
                            }
                            if let Some(ms) = row.duration_ms {
                                ui.weak(tr!("ed-tests-panel-duration-ms", "{ $ms } ms", ms = ms));
                            }
                            if !row.tags.is_empty() {
                                ui.weak(row.tags.join(", "));
                            }
                        }
                    }
                });
            }
        });
    if let Some(key) = fold
        && !panel.collapsed.remove(&key)
    {
        panel.collapsed.insert(key);
    }
    if let Some((members, on)) = check {
        panel.set_checked(&members, on);
    }
}

fn reviews_section(ui: &mut egui::Ui, panel: &TestsPanel, acts: &mut PanelActions) {
    if panel.reviews.is_empty() {
        return;
    }
    ui.separator();
    ui.strong(tr!("ed-tests-panel-screenshots", "Screenshots"));
    for review in &panel.reviews {
        ui.horizontal(|ui| {
            ui.label(format!("{} [{}]", review.test, review.backend));
            let verdict = review.verdict.name();
            let color = match verdict {
                "passed" => crate::theme::ui_tokens(ui.ctx()).accents.ok,
                "failed" => crate::theme::ui_tokens(ui.ctx()).accents.error_text,
                _ => crate::theme::ui_tokens(ui.ctx()).accents.unsaved,
            };
            let text = match verdict {
                "passed" => tr!("ed-tests-panel-shot-passed", "Matches the reference"),
                "failed" => tr!("ed-tests-panel-shot-failed", "Differs from the reference"),
                _ => tr!("ed-tests-panel-shot-review", "Needs review: no reference yet"),
            };
            ui.colored_label(color, text);
            if let crate::screenshot_compare::Verdict::Failed(_, cmp) = &review.verdict {
                ui.weak(tr!(
                    "ed-tests-panel-shot-numbers",
                    "{ $global } % of pixels differ; worst block { $local } %",
                    global = format!("{:.3}", cmp.global_fraction * 100.0),
                    local = format!("{:.1}", cmp.worst_block_fraction * 100.0)
                ));
            }
            if verdict != "passed"
                && ui
                    .button(tr!("ed-tests-panel-accept", "Accept as reference"))
                    .clicked()
            {
                acts.accept = Some((review.test.clone(), review.backend.clone()));
            }
        });
    }
}

fn report_section(ui: &mut egui::Ui, panel: &TestsPanel) {
    let Some(report) = &panel.report else {
        return;
    };
    ui.separator();
    // One collapsing header a test; the body (steps, passes, notes) only lays out when opened.
    egui::ScrollArea::vertical()
        .id_salt("tests-panel-report")
        .show_rows(
            ui,
            ui.spacing().interact_size.y,
            report.tests.len(),
            |ui, range| {
                for test in &report.tests[range] {
                    ui.collapsing(format!("{} {:?}", test.name, test.verdict), |ui| {
                        if !test.message.is_empty() {
                            ui.label(&test.message);
                        }
                        for step in &test.steps {
                            ui.label(tr!(
                                "ed-tests-panel-frames",
                                "{ $name } { $verdict } ({ $frames } frames)",
                                name = step.name,
                                verdict = format!("{:?}", step.verdict),
                                frames = step.frames
                            ));
                        }
                        for pass in &test.passes {
                            if !pass.message.is_empty() {
                                ui.label(format!("{:?}: {}", pass.verdict, pass.message));
                            }
                        }
                        for note in &test.notes {
                            ui.colored_label(crate::theme::ui_tokens(ui.ctx()).accents.unsaved, note);
                        }
                    });
                }
            },
        );
}

/// The Tests panel.
pub fn tests_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::debug_span!(target: "regia_editor", "tests_panel_ui").entered();
    crate::sessions_panel::tests_pin(ui, world);
    // Taken out of the world for the frame instead of cloned: a level may list thousands of tests.
    let mut panel = world.remove_resource::<TestsPanel>().unwrap_or_default();
    let mut acts = PanelActions::default();
    toolbar(ui, &mut panel, &mut acts);
    progress_row(ui, &panel);
    // No tests: one sentence instead of a bare table header (ADR-8586).
    if panel.rows.is_empty() {
        ui.weak(TESTS_EMPTY.text());
    } else {
        tree_rows(ui, &mut panel, &mut acts);
    }
    reviews_section(ui, &panel, &mut acts);
    report_section(ui, &panel);
    world.insert_resource(panel);
    if acts.refresh {
        refresh(world);
    }
    if acts.run
        && let Err(err) = request_run(world)
    {
        world.resource_mut::<TestsPanel>().status = err.message;
    }
    if acts.stop
        && let Err(err) = request_stop(world)
    {
        world.resource_mut::<TestsPanel>().status = err.message;
    }
    if acts.save_csv {
        let message = match export_to_file(world, None) {
            Ok((path, rows)) => format!("{rows} row(s) written to {path}"),
            Err(err) => err.message,
        };
        world.resource_mut::<TestsPanel>().status = message;
    }
    if let Some((ref test, ref backend)) = acts.accept {
        let message = match accept_review(world, test, backend) {
            Ok(path) => format!("reference written: {}", path.display()),
            Err(err) => err.message,
        };
        world.resource_mut::<TestsPanel>().status = message;
    }
    if let Some(entity) = acts.open {
        open_test(world, entity);
    }
    preset_actions(world, &acts);
}

/// The preset actions the panel's controls asked for this frame, against the project's file.
fn preset_actions(world: &mut World, acts: &PanelActions) {
    if acts.load_presets {
        let _ = load_presets(world);
    }
    if let Some(name) = &acts.apply_preset
        && let Err(err) = apply_saved_preset(world, name)
    {
        world.resource_mut::<TestsPanel>().status = err.message;
    }
    if let Some((name, overwrite)) = &acts.save_preset {
        let outcome = save_preset_to_project(world, name, *overwrite);
        let mut panel = world.resource_mut::<TestsPanel>();
        match outcome {
            Ok(()) => {
                panel.status = tr!(
                    "ed-tests-panel-preset-saved",
                    "Preset { $name } saved",
                    name = name.as_str()
                );
            }
            Err(err) if error_code(&err) == "preset_exists" => {
                panel.confirm_overwrite = Some(name.clone());
            }
            Err(err) => panel.status = err.message,
        }
    }
    if let Some(name) = &acts.delete_preset
        && let Err(err) = delete_preset_from_project(world, name)
    {
        world.resource_mut::<TestsPanel>().status = err.message;
    }
}

// ---------------------------------------------------------------------------
// Agent surface
// ---------------------------------------------------------------------------

/// The project folder screenshot reviews write their artifacts to.
pub const SCREENSHOT_RUN_DIR: &str = "Saved/TestRuns/screenshots";

/// The default export file under the project.
pub const DEFAULT_CSV_PATH: &str = "Saved/TestRuns/tests.csv";

fn project_root_or_refuse(world: &World) -> Result<std::path::PathBuf, RpcError> {
    crate::mesh_source::project_root(world).ok_or_else(|| reason("no_project", "open a project first"))
}

/// Writes the CSV of the shown rows to `rel` (default [`DEFAULT_CSV_PATH`]) under the project.
/// Answers the path and the row count.
///
/// # Errors
///
/// `no_run`, `nothing_visible`, `bad_path`, `no_project`, `export_failed`.
pub fn export_to_file(world: &mut World, rel: Option<&str>) -> Result<(String, usize), RpcError> {
    let (text, rows) = world
        .get_resource_or_insert_with(TestsPanel::default)
        .export_csv()?;
    let rel = rel.unwrap_or(DEFAULT_CSV_PATH);
    let relative = regia_core::project_path::check_relative(rel)
        .ok()
        .filter(|_| rel.to_ascii_lowercase().ends_with(".csv"))
        .ok_or_else(|| {
            reason(
                "bad_path",
                "`path` must be project-relative, without `..`, and end in .csv",
            )
        })?;
    let file = project_root_or_refuse(world)?.join(relative);
    regia::telemetry::csv_table::write_csv_file(&file, &text)
        .map_err(|e| reason("export_failed", &e.to_string()))?;
    Ok((rel.to_owned(), rows))
}

fn read_picture(path: &std::path::Path) -> Result<Picture, RpcError> {
    let bytes =
        std::fs::read(path).map_err(|e| reason("image_unreadable", &format!("{}: {e}", path.display())))?;
    Picture::from_png(&bytes).map_err(|e| reason("image_unreadable", &format!("{}: {e}", path.display())))
}

fn compare_options(params: &Value) -> Result<CompareOptions, RpcError> {
    let preset = match params.get("preset").and_then(Value::as_str) {
        None => TolerancePreset::default(),
        Some(text) => TolerancePreset::parse(text)
            .ok_or_else(|| reason("bad_params", "`preset` is exact, low, medium, high or custom"))?,
    };
    let mut opts = CompareOptions::preset(preset);
    if preset == TolerancePreset::Custom {
        let number = |key: &str| params.get(key).and_then(Value::as_f64);
        let (Some(channel), Some(local), Some(global)) =
            (number("channel"), number("local"), number("global"))
        else {
            return Err(reason(
                "bad_params",
                "a custom preset needs `channel` (0-255), `local` and `global` (0-1)",
            ));
        };
        if !(0.0..=255.0).contains(&channel)
            || !(0.0..=1.0).contains(&local)
            || !(0.0..=1.0).contains(&global)
        {
            return Err(reason(
                "bad_params",
                "`channel` is 0-255, `local` and `global` are fractions 0-1",
            ));
        }
        opts.tolerance = Tolerance {
            channel: channel.round() as u8,
            local: local as f32,
            global: global as f32,
        };
    }
    opts.luminance_only = params
        .get("luminance_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    opts.allow_shift = params
        .get("allow_shift")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(opts)
}

fn backend_param(params: &Value) -> String {
    params
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or(crate::screenshot_compare::FALLBACK_BACKEND)
        .to_owned()
}

/// Reviews a captured screenshot of `test` against its references and keeps the review in the
/// panel (replacing an older one of the same test and backend).
///
/// # Errors
///
/// `bad_params`, `no_project`, `bad_path`, `image_unreadable`, `review_failed`.
pub fn review_screenshot(world: &mut World, params: &Value) -> Result<Review, RpcError> {
    let test = params
        .get("test")
        .and_then(Value::as_str)
        .ok_or_else(|| reason("bad_params", "`test` is required"))?;
    let image = params
        .get("image")
        .and_then(Value::as_str)
        .ok_or_else(|| reason("bad_params", "`image` is required"))?;
    let backend = backend_param(params);
    let opts = compare_options(params)?;
    let root = project_root_or_refuse(world)?;
    let relative = regia_core::project_path::check_relative(image)
        .map_err(|_| reason("bad_path", "`image` must be project-relative, without `..`"))?;
    let candidate = read_picture(&root.join(relative))?;
    let run_dir = root.join(SCREENSHOT_RUN_DIR);
    let review = crate::screenshot_compare::review(&root, &run_dir, test, &backend, &candidate, &opts)
        .map_err(|e| reason("review_failed", &e))?;
    let mut panel = world.get_resource_or_insert_with(TestsPanel::default);
    panel
        .reviews
        .retain(|r| !(r.test == review.test && r.backend == review.backend));
    panel.reviews.push(review.clone());
    Ok(review)
}

/// Stores the reviewed candidate of `test` on `backend` as its reference. The review then reads
/// as passed.
///
/// # Errors
///
/// `no_review`, `no_project`, `image_unreadable`, `accept_failed`.
pub fn accept_review(world: &mut World, test: &str, backend: &str) -> Result<std::path::PathBuf, RpcError> {
    let candidate = world
        .get_resource::<TestsPanel>()
        .and_then(|panel| {
            panel
                .reviews
                .iter()
                .find(|r| r.test == test && r.backend == backend)
        })
        .map(|r| r.candidate.clone())
        .ok_or_else(|| {
            reason(
                "no_review",
                &format!("no screenshot of `{test}` on `{backend}` waits for review"),
            )
        })?;
    let root = project_root_or_refuse(world)?;
    let picture = read_picture(&candidate)?;
    let path = crate::screenshot_compare::accept(&root, test, backend, &picture)
        .map_err(|e| reason("accept_failed", &e))?;
    if let Some(mut panel) = world.get_resource_mut::<TestsPanel>()
        && let Some(review) = panel
            .reviews
            .iter_mut()
            .find(|r| r.test == test && r.backend == backend)
    {
        review.verdict = crate::screenshot_compare::Verdict::Passed(path.clone());
        review.diff = None;
    }
    Ok(path)
}

fn view_json(panel: &mut TestsPanel) -> Value {
    panel.update_view();
    let rows = panel.view_rows();
    let visible: Vec<Value> = panel
        .shown()
        .iter()
        .filter_map(|&i| rows.get(i))
        .map(|row| {
            json!({
                "name": row.name,
                "path": row.path,
                "status": row.status.name(),
                "warnings": row.warnings,
                "errors": row.errors,
                "duration_ms": row.duration_ms,
                "chosen": panel.chosen.contains(&row.name),
            })
        })
        .collect();
    let groups: Vec<Value> = panel
        .lines()
        .iter()
        .filter(|line| line.test.is_none())
        .map(|line| {
            json!({
                "key": line.key,
                "label": line.label,
                "depth": line.depth,
                "tests": line.members.len(),
                "check": check_state(&line.members, rows, &panel.chosen).name(),
                "collapsed": panel.collapsed.contains(&line.key),
            })
        })
        .collect();
    json!({
        "filter": panel.filter,
        "status": panel.toggles.to_json(),
        "group": panel.group.name(),
        "visible": visible,
        "groups": groups,
        "selected": panel.chosen.iter().collect::<Vec<_>>(),
    })
}

fn panel_view(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    refresh(world);
    let mut panel = world.resource_mut::<TestsPanel>();
    if let Some(filter) = params.get("filter").filter(|v| !v.is_null()) {
        panel.filter = filter
            .as_str()
            .ok_or_else(|| reason("bad_params", "`filter` must be a string"))?
            .to_owned();
    }
    if let Some(group) = params.get("group").filter(|v| !v.is_null()) {
        panel.group = group
            .as_str()
            .and_then(GroupBy::parse)
            .ok_or_else(|| reason("bad_params", "`group` is path, tag, level or result"))?;
    }
    if let Some(flags) = params.get("status").filter(|v| !v.is_null()) {
        let flags = flags
            .as_object()
            .ok_or_else(|| reason("bad_params", "`status` maps status names to booleans"))?;
        for (key, value) in flags {
            let on = value
                .as_bool()
                .ok_or_else(|| reason("bad_params", "`status` values are booleans"))?;
            if key == "has_warnings" {
                panel.toggles.has_warnings = on;
            } else {
                let status = RowStatus::parse(key)
                    .ok_or_else(|| reason("bad_params", &format!("`{key}` is not a status name")))?;
                *panel.toggles.flag_mut(status) = on;
            }
        }
    }
    for (key, fold) in [("collapse", true), ("expand", false)] {
        if let Some(group) = params.get(key).and_then(Value::as_str) {
            if fold {
                panel.collapsed.insert(group.to_owned());
            } else {
                panel.collapsed.remove(group);
            }
        }
    }
    if params.get("clear_selection").and_then(Value::as_bool) == Some(true) {
        panel.chosen.clear();
    }
    if let Some(names) = params.get("select").filter(|v| !v.is_null()) {
        let names: Option<Vec<String>> = names
            .as_array()
            .and_then(|items| items.iter().map(|v| v.as_str().map(str::to_owned)).collect());
        let names = names.ok_or_else(|| reason("bad_params", "`select` must be an array of names"))?;
        if let Some(unknown) = names
            .iter()
            .find(|name| !panel.rows.iter().any(|row| row.name == **name))
        {
            return Err(reason("test_not_found", &format!("no test is named `{unknown}`")));
        }
        panel.chosen.extend(names);
    }
    if params.get("select_visible").and_then(Value::as_bool) == Some(true) {
        panel.select_visible();
    }
    Ok(view_json(&mut panel))
}

fn panel_preset(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    refresh(world);
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| reason("bad_params", "`action` is list, save, apply or delete"))?;
    let name = params.get("name").and_then(Value::as_str);
    let need_name = || name.ok_or_else(|| reason("bad_params", "`name` is required"));
    let mut missing = Vec::new();
    match action {
        "list" => load_presets(world)?,
        "save" => {
            let overwrite = params.get("overwrite").and_then(Value::as_bool).unwrap_or(false);
            save_preset_to_project(world, need_name()?, overwrite)?;
        }
        "apply" => missing = apply_saved_preset(world, need_name()?)?,
        "delete" => delete_preset_from_project(world, need_name()?)?,
        _ => return Err(reason("bad_params", "`action` is list, save, apply or delete")),
    }
    let file = crate::mesh_source::project_root(world).map(|_| TEST_PRESETS_PATH);
    let mut panel = world.resource_mut::<TestsPanel>();
    let saved: serde_json::Map<String, Value> = panel
        .presets
        .iter()
        .map(|(name, preset)| (name.clone(), serde_json::to_value(preset).unwrap_or(Value::Null)))
        .collect();
    Ok(json!({
        "presets": panel.preset_names(),
        "builtin": BUILTIN_PRESETS,
        "saved": saved,
        "missing": missing,
        "file": file,
        "run_settings": serde_json::to_value(panel.run_settings).unwrap_or(Value::Null),
        "view": view_json(&mut panel),
    }))
}

fn panel_stop(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    request_stop(world)?;
    Ok(state_json(world))
}

fn panel_export(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    refresh(world);
    match params.get("format").and_then(Value::as_str).unwrap_or("csv") {
        "csv" => {}
        "tsv" => {
            let text = world.resource_mut::<TestsPanel>().selected_tsv();
            let rows = text.lines().count().saturating_sub(1);
            return Ok(json!({ "text": text, "rows": rows, "path": Value::Null }));
        }
        _ => return Err(reason("bad_params", "`format` is csv or tsv")),
    }
    if let Some(path) = params.get("path").and_then(Value::as_str) {
        let (path, rows) = export_to_file(world, Some(path))?;
        return Ok(json!({ "text": Value::Null, "rows": rows, "path": path }));
    }
    let (text, rows) = world.resource_mut::<TestsPanel>().export_csv()?;
    Ok(json!({ "text": text, "rows": rows, "path": Value::Null }))
}

fn panel_screenshot_review(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    Ok(review_screenshot(world, params)?.to_json())
}

fn panel_screenshot_accept(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let test = params
        .get("test")
        .and_then(Value::as_str)
        .ok_or_else(|| reason("bad_params", "`test` is required"))?;
    let backend = backend_param(params);
    let path = accept_review(world, test, &backend)?;
    Ok(json!({ "reference": path.display().to_string() }))
}

fn state_json(world: &mut World) -> Value {
    let mut panel = world.get_resource_or_insert_with(TestsPanel::default);
    panel.update_view();
    let rows: Vec<Value> = panel
        .rows
        .iter()
        .zip(panel.view_rows())
        .map(|(row, view)| {
            json!({
                "path": view.path,
                "status": view.status.name(),
                "name": row.name,
                "tags": row.tags,
                "owner": row.owner,
                "description": row.description,
                "enabled": row.enabled,
                "entity": row.entity.to_bits(),
                "verdict": panel.verdict_of(&row.name).map(|v| format!("{v:?}")),
                "chosen": panel.chosen.contains(&row.name),
            })
        })
        .collect();
    json!({
        "tests": rows,
        "running": panel.running,
        "queued": panel.pending.is_some(),
        "status": panel.status,
        "report": panel.report,
        "progress": panel.progress.to_json(),
        "missing": panel.missing,
        "reviews": panel.reviews.iter().map(Review::to_json).collect::<Vec<_>>(),
    })
}

fn panel_state(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    refresh(world);
    Ok(state_json(world))
}

fn panel_run(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    refresh(world);
    if let Some(names) = params.get("tests").filter(|v| !v.is_null()) {
        let names: Option<Vec<String>> = names
            .as_array()
            .and_then(|items| items.iter().map(|v| v.as_str().map(str::to_owned)).collect());
        let names = names.ok_or_else(|| reason("bad_params", "`tests` must be an array of names"))?;
        let mut panel = world.resource_mut::<TestsPanel>();
        if let Some(unknown) = names
            .iter()
            .find(|name| !panel.rows.iter().any(|row| row.name == **name))
        {
            return Err(reason("test_not_found", &format!("no test is named `{unknown}`")));
        }
        panel.chosen = names.into_iter().collect();
    }
    let started = request_run(world)?;
    let mut answer = state_json(world);
    if let Some(object) = answer.as_object_mut() {
        object.insert("started".into(), json!(started));
    }
    Ok(answer)
}

fn panel_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    refresh(world);
    let name = params
        .get("test")
        .and_then(Value::as_str)
        .ok_or_else(|| reason("bad_params", "`test` is required"))?;
    let row = world
        .resource::<TestsPanel>()
        .rows
        .iter()
        .find(|row| row.name == name)
        .cloned()
        .ok_or_else(|| reason("test_not_found", &format!("no test is named `{name}`")))?;
    open_test(world, row.entity);
    Ok(json!({ "entity": row.entity.to_bits() }))
}

/// The methods of this module.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.tests_panel_state",
                tool: "tests_panel_state",
                description: "The Tests panel: the open level's functional tests with tags, owner, last verdict and what is ticked, whether a run is queued or going on, and the last report.",
                params: &[],
                result: "{ tests: [{ path, status, name, tags, owner, description, enabled, entity, verdict, chosen }], running, queued, status, report, progress: { done, total, test, step, elapsed_ms, estimate_ms, repetition, stopping }, missing, reviews: [{ test, backend, verdict, reference, comparison, candidate, diff }] }",
                mutating: false,
                permission: Permission::Read,
            },
            panel_state as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tests_panel_run",
                tool: "tests_panel_run",
                description: "Run the panel's selection in play-in-editor, starting play when stopped; poll editor.tests_panel_state for the report. no_tests when nothing enabled is selected, already_running during a run.",
                params: &[ParamSchema {
                    name: "tests",
                    kind: "array",
                    required: false,
                    description: "Tick these tests first (default: what is ticked, else all).",
                }],
                result: "{ tests, running, queued, status, report, progress, missing, reviews, started }",
                mutating: true,
                permission: Permission::Play,
            },
            panel_run as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tests_panel_open",
                tool: "tests_panel_open",
                description: "Select a test's placed entity, as a click on its row does.",
                params: &[ParamSchema {
                    name: "test",
                    kind: "string",
                    required: true,
                    description: "The test's name.",
                }],
                result: "{ entity }",
                mutating: true,
                permission: Permission::EditScene,
            },
            panel_open as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tests_panel_view",
                tool: "tests_panel_view",
                description: "Read or change the Tests panel's view: filter text (case-insensitive words, tag:name, a leading - excludes), status toggles, grouping and folded groups. The view never changes the selection; select_visible selects exactly the shown tests. bad_params, test_not_found.",
                params: &[
                    ParamSchema {
                        name: "filter",
                        kind: "string",
                        required: false,
                        description: "Filter text.",
                    },
                    ParamSchema {
                        name: "status",
                        kind: "object",
                        required: false,
                        description: "Status toggles: passed, failed, errored, skipped, not_run, has_warnings → bool.",
                    },
                    ParamSchema {
                        name: "group",
                        kind: "string",
                        required: false,
                        description: "path, tag, level or result.",
                    },
                    ParamSchema {
                        name: "collapse",
                        kind: "string",
                        required: false,
                        description: "Fold the group with this key.",
                    },
                    ParamSchema {
                        name: "expand",
                        kind: "string",
                        required: false,
                        description: "Unfold the group with this key.",
                    },
                    ParamSchema {
                        name: "clear_selection",
                        kind: "boolean",
                        required: false,
                        description: "Untick every test first.",
                    },
                    ParamSchema {
                        name: "select",
                        kind: "array",
                        required: false,
                        description: "Tick these tests.",
                    },
                    ParamSchema {
                        name: "select_visible",
                        kind: "boolean",
                        required: false,
                        description: "Select exactly the shown tests (last).",
                    },
                ],
                result: "{ filter, status, group, visible: [{ name, path, status, warnings, errors, duration_ms, chosen }], groups: [{ key, label, depth, tests, check, collapsed }], selected }",
                mutating: false,
                permission: Permission::Read,
            },
            panel_view as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tests_panel_preset",
                tool: "tests_panel_preset",
                description: "List, save, apply or delete Tests panel presets (selection, filter, toggles, grouping, run settings). Built-ins: All, Failed last run, Smoke. Saving over a preset needs overwrite; applying one that names absent tests selects the rest and answers the missing names. With a project open the saved presets live in config/test_presets.ron (read again before every action), which regia test --preset also runs. bad_params, unknown_preset, preset_exists, builtin_preset, test_presets_unreadable, test_presets_io.",
                params: &[
                    ParamSchema {
                        name: "action",
                        kind: "string",
                        required: true,
                        description: "list, save, apply or delete.",
                    },
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: false,
                        description: "The preset (save, apply, delete).",
                    },
                    ParamSchema {
                        name: "overwrite",
                        kind: "boolean",
                        required: false,
                        description: "Replace an existing preset of that name.",
                    },
                ],
                result: "{ presets, builtin, saved, missing, file, run_settings, view }",
                mutating: false,
                permission: Permission::Read,
            },
            panel_preset as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tests_panel_stop",
                tool: "tests_panel_stop",
                description: "Stop the run after the current test's teardown; the tests after it stay not run and no repetition follows. not_running.",
                params: &[],
                result: "{ tests, running, queued, status, report, progress, missing, reviews }",
                mutating: true,
                permission: Permission::Play,
            },
            panel_stop as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tests_panel_export_csv",
                tool: "tests_panel_export_csv",
                description: "The shown rows as CSV (path, verdict, duration_ms, warnings, errors, message), written under the project with path or answered as text; format tsv answers the selected shown rows tab-separated. no_run, nothing_visible, bad_path, no_project, export_failed, bad_params.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "Project-relative .csv file to write.",
                    },
                    ParamSchema {
                        name: "format",
                        kind: "string",
                        required: false,
                        description: "csv (default) or tsv.",
                    },
                ],
                result: "{ text, rows, path }",
                mutating: false,
                permission: Permission::Read,
            },
            panel_export as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tests_panel_screenshot_review",
                tool: "tests_panel_screenshot_review",
                description: "Compare a captured PNG of a test with its references under tests/screenshots/<test>/ (the backend's file and its variants, else lavapipe's). No reference: needs_review. Copies of the candidate and a difference picture go to Saved/TestRuns/screenshots. bad_params, no_project, bad_path, image_unreadable, review_failed.",
                params: &[
                    ParamSchema {
                        name: "test",
                        kind: "string",
                        required: true,
                        description: "The test.",
                    },
                    ParamSchema {
                        name: "image",
                        kind: "string",
                        required: true,
                        description: "Project-relative PNG of the capture.",
                    },
                    ParamSchema {
                        name: "backend",
                        kind: "string",
                        required: false,
                        description: "Backend key (default lavapipe).",
                    },
                    ParamSchema {
                        name: "preset",
                        kind: "string",
                        required: false,
                        description: "exact, low (default), medium, high or custom.",
                    },
                    ParamSchema {
                        name: "channel",
                        kind: "number",
                        required: false,
                        description: "custom: per-channel tolerance 0-255.",
                    },
                    ParamSchema {
                        name: "local",
                        kind: "number",
                        required: false,
                        description: "custom: largest share of differing pixels in any 16x16 block.",
                    },
                    ParamSchema {
                        name: "global",
                        kind: "number",
                        required: false,
                        description: "custom: largest share of differing pixels in the picture.",
                    },
                    ParamSchema {
                        name: "luminance_only",
                        kind: "boolean",
                        required: false,
                        description: "Compare brightness and ignore hue.",
                    },
                    ParamSchema {
                        name: "allow_shift",
                        kind: "boolean",
                        required: false,
                        description: "A pixel also matches its eight neighbors.",
                    },
                ],
                result: "{ test, backend, verdict, reference, comparison, candidate, diff }",
                mutating: true,
                permission: Permission::Play,
            },
            panel_screenshot_review as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tests_panel_screenshot_accept",
                tool: "tests_panel_screenshot_accept",
                description: "Store a reviewed screenshot as the test's reference for the backend; the next review passes. Needs the review grant, which the owner gives. no_review, no_project, image_unreadable, accept_failed, bad_params.",
                params: &[
                    ParamSchema {
                        name: "test",
                        kind: "string",
                        required: true,
                        description: "The test.",
                    },
                    ParamSchema {
                        name: "backend",
                        kind: "string",
                        required: false,
                        description: "Backend key (default lavapipe).",
                    },
                ],
                result: "{ reference }",
                mutating: true,
                permission: Permission::Review,
            },
            panel_screenshot_accept as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::MinimalPlugins;
    use regia_app::prelude::App;
    use regia_framework::functional::{
        FunctionalAppExt, FunctionalTestPlugin, TestBody, TestBodyRef, TestContext, TestHooks,
    };
    use regia_scene::Transform;

    #[derive(Default)]
    struct Passes;
    impl TestBody for Passes {
        fn begin(&mut self, cx: &mut TestContext) {
            cx.begin_step("the only step");
            cx.end_step();
            cx.conclude(Verdict::Passed, "fine");
        }
    }

    #[derive(Default)]
    struct Fails;
    impl TestBody for Fails {
        fn begin(&mut self, cx: &mut TestContext) {
            cx.conclude(Verdict::Failed, "on purpose");
        }
    }

    fn place<T>(app: &mut App, name: &str, tweak: impl FnOnce(&mut FunctionalTest)) -> Entity {
        let mut test = FunctionalTest {
            body: TestBodyRef::Rust(std::any::type_name::<T>().to_owned()),
            ..FunctionalTest::default()
        };
        tweak(&mut test);
        app.world_mut()
            .spawn((Name::new(name), test, Transform::default()))
            .id()
    }

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, FunctionalTestPlugin));
        app.register_functional_test::<Passes>()
            .register_functional_test::<Fails>();
        place::<Passes>(&mut app, "good", |t| t.tags = vec!["smoke".into()]);
        place::<Fails>(&mut app, "bad", |t| t.owner = "gameplay".into());
        place::<Passes>(&mut app, "off", |t| t.enabled = false);
        app
    }

    fn call(world: &mut World, method: &str, params: &Value) -> Result<Value, RpcError> {
        let (_, handler) = methods()
            .into_iter()
            .find(|(m, _)| m.name == method)
            .expect("registered");
        handler(world, params)
    }

    /// Runs what the panel queued in `play`, as the editor loop does.
    fn run_in(edit: &mut App, play: &mut App) {
        for _ in 0..50 {
            let mut panel = edit.world_mut().resource_mut::<TestsPanel>();
            pump_world(&mut panel, play.world_mut());
            if !panel.running && panel.pending.is_none() {
                return;
            }
            play.update();
        }
        panic!("the run did not finish");
    }

    #[test]
    fn the_rows_list_the_tests_with_their_data() {
        let mut app = app();
        let out = call(app.world_mut(), "editor.tests_panel_state", &json!({})).expect("state");
        let tests = out["tests"].as_array().expect("tests");
        assert_eq!(tests.len(), 3);
        let bad = tests.iter().find(|t| t["name"] == "bad").expect("bad");
        assert_eq!(bad["owner"], "gameplay");
        assert_eq!(tests.iter().filter(|t| t["enabled"] == false).count(), 1);
    }

    #[test]
    fn a_run_starts_play_and_reports_verdicts_and_steps() {
        let mut edit = app();
        let mut play = app();
        edit.world_mut().init_resource::<PieRequests>();
        let out = call(edit.world_mut(), "editor.tests_panel_run", &json!({})).expect("run");
        assert_eq!(out["started"], 2);
        assert_eq!(out["queued"], true);
        assert_eq!(
            edit.world().resource::<PieRequests>().queue,
            [PieRequest::Play],
            "stopped: play starts"
        );
        run_in(&mut edit, &mut play);
        let panel = edit.world().resource::<TestsPanel>();
        assert_eq!(panel.verdict_of("good"), Some(Verdict::Passed));
        assert_eq!(panel.verdict_of("bad"), Some(Verdict::Failed));
        let report = panel.report.as_ref().expect("report");
        let good = report.tests.iter().find(|t| t.name == "good").expect("good");
        assert_eq!(good.steps[0].name, "the only step");
        assert!(panel.status.contains("1 failed"), "{}", panel.status);
    }

    #[test]
    fn a_selection_runs_only_what_is_ticked() {
        let mut edit = app();
        let mut play = app();
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_run",
            &json!({ "tests": ["good"] }),
        )
        .expect("run");
        assert_eq!(out["started"], 1);
        run_in(&mut edit, &mut play);
        let panel = edit.world().resource::<TestsPanel>();
        assert_eq!(panel.verdict_of("good"), Some(Verdict::Passed));
        assert_eq!(panel.verdict_of("bad"), None);
    }

    #[test]
    fn the_reasons_of_a_run() {
        let mut edit = app();
        let code = |err: RpcError| err.data.expect("data")["code"].as_str().expect("code").to_owned();
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_run",
            &json!({ "tests": ["ghost"] }),
        )
        .expect_err("unknown");
        assert_eq!(code(err), "test_not_found");
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_run",
            &json!({ "tests": ["off"] }),
        )
        .expect_err("disabled");
        assert_eq!(code(err), "no_tests");
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_open",
            &json!({ "test": "ghost" }),
        )
        .expect_err("unknown");
        assert_eq!(code(err), "test_not_found");

        call(
            edit.world_mut(),
            "editor.tests_panel_run",
            &json!({ "tests": ["good"] }),
        )
        .expect("run");
        edit.world_mut().resource_mut::<TestsPanel>().running = true;
        let err = call(edit.world_mut(), "editor.tests_panel_run", &json!({})).expect_err("busy");
        assert_eq!(code(err), "already_running");
    }

    #[test]
    fn a_play_world_without_a_runner_says_so() {
        let mut edit = app();
        let mut play = App::new();
        call(edit.world_mut(), "editor.tests_panel_run", &json!({})).expect("run");
        let mut panel = edit.world_mut().resource_mut::<TestsPanel>();
        pump_world(&mut panel, play.world_mut());
        assert!(panel.status.starts_with("no_runner"), "{}", panel.status);
    }

    #[test]
    fn a_stopped_play_session_ends_the_run_in_the_panel() {
        let mut edit = app();
        edit.world_mut().insert_resource(TestsPanel {
            running: true,
            ..TestsPanel::default()
        });
        pump(edit.world_mut(), None);
        assert!(!edit.world().resource::<TestsPanel>().running);
    }

    #[test]
    fn a_click_selects_the_placed_entity() {
        let mut edit = app();
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_open",
            &json!({ "test": "bad" }),
        )
        .expect("open");
        let selected = edit.world().resource::<crate::selection::Selection>();
        assert_eq!(selected.primary().map(Entity::to_bits), out["entity"].as_u64());
    }

    #[test]
    fn the_gizmo_is_a_box_and_a_line_to_the_viewpoint() {
        let mut edit = app();
        let guid = regia_core::id::Guid::from_u128(0x77);
        edit.world_mut().spawn((
            EntityGuid(guid),
            Transform {
                translation: Vec3::new(4.0, 0.0, 0.0),
                ..Transform::default()
            },
        ));
        place::<Passes>(&mut edit, "view", |t| t.viewpoint = Some(guid.to_string()));
        let gizmos = test_gizmos(edit.world());
        assert_eq!(gizmos.len(), 4);
        let with_view = gizmos.iter().find(|g| g.name == "view").expect("gizmo");
        assert_eq!(with_view.segments.len(), 13);
        let plain = gizmos.iter().find(|g| g.name == "good").expect("gizmo");
        assert_eq!(plain.segments.len(), 12);
    }

    #[test]
    fn the_panel_draws() {
        let mut edit = app();
        refresh(edit.world_mut());
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            tests_panel(ui, edit.world_mut());
        });
        output.textures_delta.clear();
        assert_eq!(edit.world().resource::<TestsPanel>().rows.len(), 3);
    }

    fn names(list: &Value, key: &str) -> Vec<String> {
        list[key]
            .as_array()
            .expect("list")
            .iter()
            .map(|v| {
                v["name"]
                    .as_str()
                    .map_or_else(|| v.as_str().unwrap_or("").to_owned(), str::to_owned)
            })
            .collect()
    }

    #[test]
    fn prf_16_panel_view_selects_visible_and_presets_report_missing_tests() {
        let mut edit = app();
        edit.world_mut().insert_resource(crate::command::UndoStack::new());
        let code = |err: RpcError| err.data.expect("data")["code"].as_str().expect("code").to_owned();
        let out = call(edit.world_mut(), "editor.tests_panel_view", &json!({})).expect("view");
        let mut shown = names(&out, "visible");
        shown.sort();
        assert_eq!(shown, ["bad", "good", "off"]);
        let good = out["visible"]
            .as_array()
            .expect("rows")
            .iter()
            .find(|r| r["name"] == "good")
            .expect("good");
        assert_eq!(good["path"], "placed.unsaved.good");
        // The filter changes the view, never the selection.
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_view",
            &json!({ "filter": "tag:smoke" }),
        )
        .expect("view");
        assert_eq!(names(&out, "visible"), ["good"]);
        assert!(out["selected"].as_array().expect("selected").is_empty());
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_view",
            &json!({ "filter": "-good", "select_visible": true }),
        )
        .expect("view");
        assert_eq!(names(&out, "selected"), ["bad", "off"]);
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_view",
            &json!({ "filter": "", "group": "tag" }),
        )
        .expect("view");
        let groups: Vec<(String, String)> = out["groups"]
            .as_array()
            .expect("groups")
            .iter()
            .map(|g| {
                (
                    g["label"].as_str().expect("label").to_owned(),
                    g["check"].as_str().expect("check").to_owned(),
                )
            })
            .collect();
        assert_eq!(
            groups,
            [
                ("smoke".to_owned(), "none".to_owned()),
                ("untagged".to_owned(), "all".to_owned())
            ]
        );
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_view",
            &json!({ "group": "owner" }),
        )
        .expect_err("bad group");
        assert_eq!(code(err), "bad_params");

        // Presets: save, refuse a silent overwrite, refuse built-in names, apply with a missing test.
        let preset = |action: &str, name: &str, overwrite: bool| json!({ "action": action, "name": name, "overwrite": overwrite });
        call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &preset("save", "mine", false),
        )
        .expect("save");
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &preset("save", "mine", false),
        )
        .expect_err("exists");
        assert_eq!(code(err), "preset_exists");
        call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &preset("save", "mine", true),
        )
        .expect("overwrite");
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &preset("save", "Smoke", true),
        )
        .expect_err("builtin");
        assert_eq!(code(err), "builtin_preset");
        let old = TestPreset {
            selection: vec!["good".to_owned(), "ghost".to_owned()],
            ..edit.world().resource::<TestsPanel>().current_preset("old")
        };
        edit.world_mut()
            .resource_mut::<TestsPanel>()
            .presets
            .insert("old".to_owned(), old);
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &preset("apply", "old", false),
        )
        .expect("apply");
        assert_eq!(out["missing"], json!(["ghost"]));
        assert_eq!(
            edit.world().resource::<TestsPanel>().chosen,
            ["good".to_owned()].into()
        );
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &preset("apply", "Smoke", false),
        )
        .expect("smoke");
        assert_eq!(out["view"]["filter"], "tag:smoke");
        assert_eq!(names(&out["view"], "selected"), ["good"]);
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &preset("apply", "nope", false),
        )
        .expect_err("unknown");
        assert_eq!(code(err), "unknown_preset");
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &json!({ "action": "list" }),
        )
        .expect("list");
        assert_eq!(
            out["presets"],
            json!(["All", "Failed last run", "Smoke", "mine", "old"])
        );
        assert_eq!(out["saved"]["mine"]["name"], "mine");
        assert_eq!(
            out["file"],
            Value::Null,
            "no project: the presets are this session's"
        );
        assert_eq!(
            edit.world().resource::<crate::command::UndoStack>().undo_depth(),
            0,
            "view state and presets stay off the undo stack"
        );
    }

    #[test]
    fn prf_16_stop_repeat_progress_and_csv_of_the_visible_rows() {
        let code = |err: RpcError| err.data.expect("data")["code"].as_str().expect("code").to_owned();
        let mut edit = app();
        let mut play = app();
        let err = call(edit.world_mut(), "editor.tests_panel_export_csv", &json!({})).expect_err("no run");
        assert_eq!(code(err), "no_run");
        let err = call(edit.world_mut(), "editor.tests_panel_stop", &json!({})).expect_err("idle");
        assert_eq!(code(err), "not_running");

        // Stop after the run started: nothing after the current test runs, the rest stay not run.
        call(edit.world_mut(), "editor.tests_panel_run", &json!({})).expect("run");
        {
            let mut panel = edit.world_mut().resource_mut::<TestsPanel>();
            pump_world(&mut panel, play.world_mut());
        }
        let out = call(edit.world_mut(), "editor.tests_panel_stop", &json!({})).expect("stop");
        assert_eq!(out["progress"]["stopping"], true);
        run_in(&mut edit, &mut play);
        let out = call(edit.world_mut(), "editor.tests_panel_view", &json!({})).expect("view");
        let statuses: BTreeMap<&str, &str> = out["visible"]
            .as_array()
            .expect("rows")
            .iter()
            .map(|r| {
                (
                    r["name"].as_str().expect("name"),
                    r["status"].as_str().expect("status"),
                )
            })
            .collect();
        assert_eq!(
            statuses.into_iter().collect::<Vec<_>>(),
            [("bad", "not_run"), ("good", "not_run"), ("off", "skipped")]
        );
        // Stop landed before the runner opened a test, so this is not an empty report.
        assert_eq!(
            edit.world().resource::<TestsPanel>().status,
            "run cancelled before it started"
        );
        let err = call(edit.world_mut(), "editor.tests_panel_export_csv", &json!({})).expect_err("no run");
        assert_eq!(code(err), "no_run");

        // Two repetitions; the progress counts them.
        edit.world_mut().resource_mut::<TestsPanel>().run_settings.repeat = 2;
        call(
            edit.world_mut(),
            "editor.tests_panel_run",
            &json!({ "tests": ["good"] }),
        )
        .expect("run");
        run_in(&mut edit, &mut play);
        let panel = edit.world().resource::<TestsPanel>();
        assert_eq!(
            (
                panel.progress.repetition,
                panel.progress.done,
                panel.progress.total
            ),
            (2, 1, 1)
        );

        // Stop on the first failure ends the repetitions.
        {
            let mut panel = edit.world_mut().resource_mut::<TestsPanel>();
            panel.run_settings = RunSettings {
                repeat: 3,
                stop_on_failure: true,
                isolated_reload: false,
            };
            panel.chosen.clear();
        }
        call(edit.world_mut(), "editor.tests_panel_run", &json!({})).expect("run");
        run_in(&mut edit, &mut play);
        assert_eq!(edit.world().resource::<TestsPanel>().progress.repetition, 1);

        // CSV: exactly the shown rows; nothing shown is refused.
        call(
            edit.world_mut(),
            "editor.tests_panel_view",
            &json!({ "status": { "passed": false, "skipped": false, "not_run": false } }),
        )
        .expect("view");
        let out = call(edit.world_mut(), "editor.tests_panel_export_csv", &json!({})).expect("csv");
        assert_eq!(out["rows"], 1);
        let (headers, rows) =
            regia::telemetry::csv_table::parse_csv_table(out["text"].as_str().expect("text"))
                .expect("parses");
        assert_eq!(headers, tests_view::CSV_HEADERS);
        assert_eq!(rows[0][0], "placed.unsaved.bad");
        assert_eq!(
            (rows[0][1].as_str(), rows[0][5].as_str()),
            ("failed", "on purpose")
        );
        call(
            edit.world_mut(),
            "editor.tests_panel_view",
            &json!({ "select": ["bad"] }),
        )
        .expect("select");
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_export_csv",
            &json!({ "format": "tsv" }),
        )
        .expect("tsv");
        assert_eq!(out["rows"], 1);
        call(
            edit.world_mut(),
            "editor.tests_panel_view",
            &json!({ "filter": "zzz" }),
        )
        .expect("view");
        let err = call(edit.world_mut(), "editor.tests_panel_export_csv", &json!({})).expect_err("empty");
        assert_eq!(code(err), "nothing_visible");
    }

    #[test]
    fn prf_16_screenshot_needs_review_then_accept_then_passes() {
        let code = |err: RpcError| err.data.expect("data")["code"].as_str().expect("code").to_owned();
        let root = regia_test_utils::unique_temp_dir("tests-panel-shots");
        let mut edit = app();
        edit.world_mut().insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let shots = root.join("Saved/Screenshots");
        std::fs::create_dir_all(&shots).expect("dir");
        let picture = Picture::filled(32, 32, [40, 80, 120, 255]);
        std::fs::write(shots.join("door.png"), picture.to_png().expect("png")).expect("write");
        let params = json!({ "test": "good", "image": "Saved/Screenshots/door.png" });
        let out = call(edit.world_mut(), "editor.tests_panel_screenshot_review", &params).expect("review");
        assert_eq!(out["verdict"], "needs_review");
        assert!(
            root.join(SCREENSHOT_RUN_DIR)
                .join("good/lavapipe.candidate.png")
                .is_file()
        );
        let accept = methods()
            .into_iter()
            .find(|(m, _)| m.name == "editor.tests_panel_screenshot_accept")
            .expect("accept");
        assert_eq!(
            accept.0.permission,
            Permission::Review,
            "accepting needs the owner's grant"
        );
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_screenshot_accept",
            &json!({ "test": "good" }),
        )
        .expect("accept");
        assert!(out["reference"].as_str().expect("path").ends_with("lavapipe.png"));
        let out = call(edit.world_mut(), "editor.tests_panel_screenshot_review", &params).expect("review");
        assert_eq!(out["verdict"], "passed");
        let state = call(edit.world_mut(), "editor.tests_panel_state", &json!({})).expect("state");
        assert_eq!(state["reviews"].as_array().expect("reviews").len(), 1);
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_screenshot_accept",
            &json!({ "test": "bad" }),
        )
        .expect_err("nothing to accept");
        assert_eq!(code(err), "no_review");
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_screenshot_review",
            &json!({ "test": "good", "image": "../outside.png" }),
        )
        .expect_err("escape");
        assert_eq!(code(err), "bad_path");
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_screenshot_review",
            &json!({ "test": "good", "image": "Saved/Screenshots/door.png", "preset": "custom" }),
        )
        .expect_err("custom needs numbers");
        assert_eq!(code(err), "bad_params");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Presets live in the project's `config/test_presets.ron`: a save writes the file, a fresh
    /// editor on the same project (a restart) lists and applies them, a preset another editor
    /// stored meanwhile is kept, delete removes it from the file, and an unreadable file is
    /// reported and never overwritten.
    #[test]
    fn prf_16_presets_are_stored_in_the_project_file_and_reload_after_a_restart() {
        let code = |err: RpcError| err.data.expect("data")["code"].as_str().expect("code").to_owned();
        let root = regia_test_utils::unique_temp_dir("tests_panel_presets_file");
        let project = || crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        };
        let preset = |action: &str, name: &str, overwrite: bool| json!({ "action": action, "name": name, "overwrite": overwrite });
        let mut edit = app();
        edit.world_mut().insert_resource(project());
        call(
            edit.world_mut(),
            "editor.tests_panel_view",
            &json!({ "select": ["bad"], "filter": "ba" }),
        )
        .expect("view");
        edit.world_mut()
            .resource_mut::<TestsPanel>()
            .run_settings
            .isolated_reload = true;
        let out = call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &preset("save", "nightly", false),
        )
        .expect("save");
        assert_eq!(out["file"], TEST_PRESETS_PATH);
        let stored = preset_file::load(&root).expect("the file parses");
        let nightly = stored.find("nightly").expect("stored");
        assert_eq!(nightly.selection, ["bad"]);
        assert_eq!(nightly.filter, "ba");
        assert!(nightly.run.isolated_reload);

        // Another editor stores a preset; this one keeps it when it saves.
        let mut other = stored.clone();
        other.upsert(TestPreset::named("theirs")).expect("valid");
        preset_file::save(&root, &other).expect("write");
        let err = call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &preset("save", "nightly", false),
        )
        .expect_err("exists");
        assert_eq!(
            code(err),
            "preset_exists",
            "overwriting still needs the confirmation"
        );
        call(
            edit.world_mut(),
            "editor.tests_panel_preset",
            &preset("save", "nightly", true),
        )
        .expect("overwrite");
        let names: Vec<String> = preset_file::load(&root)
            .expect("parses")
            .presets
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["nightly", "theirs"]);

        // A restart: a fresh editor on the same project lists and applies the stored preset.
        let mut again = app();
        again.world_mut().insert_resource(project());
        let out = call(
            again.world_mut(),
            "editor.tests_panel_preset",
            &json!({ "action": "list" }),
        )
        .expect("list");
        assert_eq!(
            out["presets"],
            json!(["All", "Failed last run", "Smoke", "nightly", "theirs"])
        );
        call(
            again.world_mut(),
            "editor.tests_panel_preset",
            &preset("apply", "nightly", false),
        )
        .expect("apply");
        let panel = again.world().resource::<TestsPanel>();
        assert_eq!(panel.chosen, ["bad".to_owned()].into());
        assert_eq!(panel.filter, "ba");
        assert!(panel.run_settings.isolated_reload);

        call(
            again.world_mut(),
            "editor.tests_panel_preset",
            &preset("delete", "theirs", false),
        )
        .expect("delete");
        assert!(preset_file::load(&root).expect("parses").find("theirs").is_none());

        // An unreadable file is reported and left as it is.
        let path = preset_file::presets_path(&root);
        std::fs::write(&path, "(format_version: 7)").expect("write");
        let err = call(
            again.world_mut(),
            "editor.tests_panel_preset",
            &preset("save", "later", false),
        )
        .expect_err("unreadable");
        assert_eq!(code(err), "test_presets_unreadable");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "(format_version: 7)"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[derive(Default)]
    struct MovesRock;
    impl TestBody for MovesRock {
        fn begin(&mut self, cx: &mut TestContext) {
            let world = cx.world();
            let mut rocks = world.query::<(&Name, &mut Transform)>();
            for (name, mut transform) in rocks.iter_mut(world) {
                if name.as_str() == "Rock" {
                    transform.translation.x += 5.0;
                }
            }
            cx.conclude(Verdict::Passed, "moved");
        }
    }

    #[derive(Default)]
    struct SeesRockHome;
    impl TestBody for SeesRockHome {
        fn begin(&mut self, cx: &mut TestContext) {
            let world = cx.world();
            let mut rocks = world.query::<(&Name, &Transform)>();
            let xs: Vec<f32> = rocks
                .iter(world)
                .filter(|(name, _)| name.as_str() == "Rock")
                .map(|(_, transform)| transform.translation.x)
                .collect();
            let verdict = if xs == [0.0] {
                Verdict::Passed
            } else {
                Verdict::Failed
            };
            cx.conclude(verdict, &format!("rock at {xs:?}"));
        }
    }

    /// How many times the runner's reload hook ran.
    #[derive(Resource, Default)]
    struct Reloads(u32);

    /// The hook the panel's reload setting reaches: put the rock back and count the call. The
    /// tests stay spawned, so the next test still has an entity to run.
    fn reset_rock(world: &mut World) -> Result<(), String> {
        world.resource_mut::<Reloads>().0 += 1;
        let mut rocks = world.query::<(&Name, &mut Transform)>();
        for (name, mut transform) in rocks.iter_mut(world) {
            if name.as_str() == "Rock" {
                transform.translation.x = 0.0;
            }
        }
        Ok(())
    }

    /// A world with a rock and the two tests. The runner's reload hook resets the rock.
    fn world_with_rock() -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, FunctionalTestPlugin));
        app.init_resource::<Reloads>();
        app.register_functional_test::<MovesRock>()
            .register_functional_test::<SeesRockHome>();
        app.world_mut().resource_mut::<Runner>().set_hooks(TestHooks {
            reload_level: Some(reset_rock),
            ..TestHooks::default()
        });
        app.world_mut().spawn((Name::new("Rock"), Transform::default()));
        place::<MovesRock>(&mut app, "a_moves", |_| {});
        place::<SeesRockHome>(&mut app, "b_sees", |_| {});
        app
    }

    /// The stored "reload level per test" run setting reaches the runner: every test starts with
    /// the rock back where it began, so what one test moved is in place for the next. Without the
    /// setting the hook is not called and the next test sees the moved rock.
    #[test]
    fn prf_16_isolated_reload_runs_every_test_from_a_freshly_reloaded_level() {
        let outcome = |isolated: bool| {
            let mut edit = world_with_rock();
            let mut play = world_with_rock();
            refresh(edit.world_mut());
            edit.world_mut()
                .resource_mut::<TestsPanel>()
                .run_settings
                .isolated_reload = isolated;
            request_run(edit.world_mut()).expect("run");
            run_in(&mut edit, &mut play);
            let panel = edit.world().resource::<TestsPanel>();
            let reloads = play.world().resource::<Reloads>().0;
            (panel.verdict_of("a_moves"), panel.verdict_of("b_sees"), reloads)
        };
        assert_eq!(
            outcome(true),
            (Some(Verdict::Passed), Some(Verdict::Passed), 2),
            "one reload before each test, and the rock is home for the second"
        );
        assert_eq!(
            outcome(false),
            (Some(Verdict::Passed), Some(Verdict::Failed), 0),
            "without the setting the hook is not called and the second test sees the moved rock"
        );
    }

    #[test]
    fn tests_panel_records_effective_targets() {
        let mut world = World::new();
        let mut sessions = crate::remote_sessions::RemoteSessions::default();
        let added = sessions.add_manual_address("127.0.0.1:9", None, Some("Local".into()), 0);
        let id = added.report.instance_id;
        sessions
            .select_instances(std::slice::from_ref(&id))
            .expect("select");
        world.insert_resource(sessions);
        let _ = request_run(&mut world);
        assert_eq!(world.resource::<TestsPanel>().target_instances, vec![id]);
    }
}
