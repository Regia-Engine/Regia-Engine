// SPDX-License-Identifier: MPL-2.0
//! Editor integration for post-write checks and the Play hold (`docs/specs/32-asset-validation-and-audit.md`
//! § 14, ADR-16385, ADR-16449).
//!
//! Installs [`regia_agent::write_check::WriteCheckHook`] so agent writes and `scene.check` read
//! `config/validation.ron`'s `write_check` policy, run asset validators (`regia_asset_pipeline`,
//! offloading large sets onto a background validation worker with `check.pending: true`), publish
//! every finding to the Problems panel, and hold Play under `write_check.mode == Block` (refusing
//! `editor.play` with `play_check_failed` unless `ignore_check: true` with `edit_scene` permission,
//! and showing [`PlayCheckDialog`] with "Play anyway" when a human presses Play).

use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::Permission;
use regia_agent::write_check::{
    AssetCheckScope, CheckFinding, CheckReport, CheckSeverity, MAX_PLAY_ERROR_FINDINGS,
    MISSING_REFERENCE_CODE, PLAY_CHECK_FAILED, PlayBlockThreshold, WriteCheckHook, WritePolicy,
    WritePolicyMode,
};
use regia_asset_pipeline::asset_graph::{AssetEntry, AssetKind, AssetSet};
use regia_asset_pipeline::validation_rules::{BlockPlayOn, ValidationFile, WriteCheckMode};
use regia_asset_pipeline::validators::{
    RunSettings, Scope, Severity, Trigger, ValidationReport, ValidatorRegistry,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::asset_panels::{AssetPanels, ProblemRow, project_rules, registry_set};
use crate::pie::{PieRequest, PieRequests, PlayOptions};

/// Asset count above which write-triggered asset validation runs on the background worker thread
/// instead of inline on the editor thread (keeps agent writes well within the frame budget while
/// returning inline findings directly for small projects and tests).
pub const DEFAULT_WORKER_THRESHOLD: usize = 512;

/// Source prefix used in [`ProblemRow::validator`] for rows published by the write check.
const WRITE_CHECK_VALIDATOR_PREFIX: &str = "write_check:";

/// Background asset-validation worker state for post-write checks (`check.pending: true`).
#[derive(Resource, Debug)]
pub struct WriteCheckWorker {
    /// Asset-set size threshold above which write validation runs asynchronously.
    pub async_threshold: usize,
    inflight: Option<Mutex<Receiver<Vec<CheckFinding>>>>,
    completed: Vec<CheckFinding>,
}

impl Default for WriteCheckWorker {
    fn default() -> Self {
        Self {
            async_threshold: DEFAULT_WORKER_THRESHOLD,
            inflight: None,
            completed: Vec::new(),
        }
    }
}

impl WriteCheckWorker {
    /// Whether a background asset-validation run is currently in flight.
    #[must_use]
    pub fn running(&self) -> bool {
        self.inflight.is_some()
    }
}

/// One-shot bypass consumed by [`hold_for_play_check`] when `editor.play { ignore_check: true }`,
/// a pre-checked `editor.play`, or the human "Play anyway" button authorizes play.
#[derive(Resource, Debug, Default, Clone, Copy)]
pub struct PlayCheckBypass(pub bool);

/// Modal dialog opened when a human presses Play under `write_check.mode == Block` and the open
/// level has open findings at or above `block_play_on` (spec 32 § 14).
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct PlayCheckDialog {
    /// Whether the dialog is open.
    pub open: bool,
    /// Blocking findings shown to the user.
    pub findings: Vec<CheckFinding>,
    /// The waiting play request to queue if the user clicks "Play anyway".
    pub play_after: Option<PlayOptions>,
}

/// Installs the editor's [`WriteCheckHook`] on `world`.
pub fn install(world: &mut World) {
    world.insert_resource(WriteCheckHook {
        policy: read_policy,
        validate_assets,
        validate_logic: crate::logic_graph_editor::validate_doc,
        publish: publish_to_problems,
        drain_pending,
    });
    if world.get_resource::<WriteCheckWorker>().is_none() {
        world.insert_resource(WriteCheckWorker::default());
    }
}

/// Converts `config/validation.ron`'s `write_check` config into [`WritePolicy`].
#[must_use]
pub fn read_policy(world: &World) -> WritePolicy {
    let file = project_rules(world).unwrap_or_default();
    let mode = match file.write_check.mode {
        WriteCheckMode::Off => WritePolicyMode::Off,
        WriteCheckMode::Report => WritePolicyMode::Report,
        WriteCheckMode::Block => WritePolicyMode::Block,
    };
    let block_play_on = match file.write_check.block_play_on {
        BlockPlayOn::Warning => PlayBlockThreshold::Warning,
        BlockPlayOn::Error => PlayBlockThreshold::Error,
    };
    WritePolicy { mode, block_play_on }
}

/// `Last` system: polls the background asset-validation worker and publishes finished findings
/// to the Problems panel.
pub fn tick_write_check_worker_system(world: &mut World) {
    tick_worker(world, false);
}

/// Polls the background worker; when `block` is true, waits for an in-flight run to finish
/// (used by tests to avoid wall-clock sleeps).
pub fn tick_worker(world: &mut World, block: bool) -> bool {
    let has_inflight = world
        .get_resource::<WriteCheckWorker>()
        .is_some_and(WriteCheckWorker::running);
    if !has_inflight {
        return false;
    }
    let Some(mut worker) = world.remove_resource::<WriteCheckWorker>() else {
        return false;
    };
    let finished = poll_worker(&mut worker, block);
    if let Some(findings) = finished {
        worker.completed.extend(findings.clone());
        let report = CheckReport::from_findings(findings, 0, false);
        append_to_problems(world, &report);
        world.insert_resource(worker);
        return true;
    }
    world.insert_resource(worker);
    false
}

fn poll_worker(worker: &mut WriteCheckWorker, block: bool) -> Option<Vec<CheckFinding>> {
    let rx = worker.inflight.as_ref()?;
    let result = {
        let guard = rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if block {
            guard.recv().ok()
        } else {
            match guard.try_recv() {
                Ok(v) => Some(v),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => Some(Vec::new()),
            }
        }
    };
    worker.inflight = None;
    result
}

fn drain_pending(world: &mut World) -> Vec<CheckFinding> {
    tick_worker(world, false);
    let Some(mut worker) = world.get_resource_mut::<WriteCheckWorker>() else {
        return Vec::new();
    };
    std::mem::take(&mut worker.completed)
}

/// Runs asset validators (and project-wide file checks for [`AssetCheckScope::Project`]).
fn validate_assets(world: &mut World, scope: AssetCheckScope) -> (Vec<CheckFinding>, bool) {
    let file = project_rules(world).unwrap_or_default();
    let root = crate::mesh_source::project_root(world);
    let extensions = crate::extension::validators::enabled(world);

    match scope {
        AssetCheckScope::ChangedWrite(paths) => {
            if paths.is_empty() {
                return (Vec::new(), false);
            }
            let set = build_asset_set_for_paths(world, root.as_deref(), &paths);
            let threshold = world
                .get_resource::<WriteCheckWorker>()
                .map_or(DEFAULT_WORKER_THRESHOLD, |w| w.async_threshold);
            if set.assets.len() > threshold {
                let (tx, rx) = channel();
                let spawned = std::thread::Builder::new()
                    .name("write-check-assets".into())
                    .spawn(move || {
                        let out = run_asset_validators(set, file, Scope::Changed(paths), extensions);
                        let _ = tx.send(out);
                    });
                if spawned.is_ok() {
                    let mut worker = world.remove_resource::<WriteCheckWorker>().unwrap_or_default();
                    worker.inflight = Some(Mutex::new(rx));
                    // Collect immediately if the worker finished already; otherwise report pending.
                    if let Some(done) = poll_worker(&mut worker, false) {
                        world.insert_resource(worker);
                        return (done, false);
                    }
                    world.insert_resource(worker);
                    return (Vec::new(), true);
                }
                return (Vec::new(), false);
            }
            (
                run_asset_validators(set, file, Scope::Changed(paths), extensions),
                false,
            )
        }
        AssetCheckScope::ChangedSync(paths) => {
            if paths.is_empty() {
                return (Vec::new(), false);
            }
            let set = build_asset_set_for_paths(world, root.as_deref(), &paths);
            (
                run_asset_validators(set, file, Scope::Changed(paths), extensions),
                false,
            )
        }
        AssetCheckScope::Level(mut paths) => {
            if let Some(open) = world
                .get_resource::<crate::level_io::OpenLevel>()
                .and_then(|o| o.path.as_ref())
                && let Some(r) = root.as_deref()
                && let Ok(rel) = open.strip_prefix(r)
            {
                let rel = rel.to_string_lossy().replace('\\', "/");
                if !paths.contains(&rel) {
                    paths.push(rel);
                }
            }
            if paths.is_empty() {
                return (Vec::new(), false);
            }
            let Some(set) = registry_set(world) else {
                return (Vec::new(), false);
            };
            (
                run_asset_validators(set, file, Scope::Changed(paths), extensions),
                false,
            )
        }
        AssetCheckScope::Project => {
            let mut findings = Vec::new();
            if let Some(set) = registry_set(world) {
                findings.extend(run_asset_validators(set, file, Scope::Project, extensions));
            }
            if let Some(root) = root.as_deref() {
                findings.extend(scan_project_levels_and_logic(world, root));
            }
            (findings, false)
        }
    }
}

fn build_asset_set_for_paths(world: &World, root: Option<&Path>, paths: &[String]) -> AssetSet {
    let mut set = registry_set(world).unwrap_or_default();
    for raw in paths {
        let path = raw.trim().replace('\\', "/");
        if set.assets.iter().any(|a| a.path == path) {
            continue;
        }
        let cooked_bytes = root
            .and_then(|r| std::fs::metadata(r.join(&path)).ok())
            .map_or(0, |m| m.len());
        let kind = guess_asset_kind(&path);
        set.push(AssetEntry::new(path, kind).with_cooked_bytes(cooked_bytes));
    }
    set
}

fn guess_asset_kind(path: &str) -> AssetKind {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".material.ron") || lower.ends_with(".matgraph.ron") {
        AssetKind::Material
    } else if lower.ends_with(".level.ron") || lower.ends_with(".prefab.ron") {
        AssetKind::Scene
    } else if lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".ktx2")
    {
        AssetKind::Texture
    } else if lower.ends_with(".glb") || lower.ends_with(".gltf") || lower.ends_with(".mesh") {
        AssetKind::Mesh
    } else if lower.ends_with(".wav") || lower.ends_with(".ogg") || lower.ends_with(".flac") {
        AssetKind::Audio
    } else {
        AssetKind::Other
    }
}

fn run_asset_validators(
    set: AssetSet,
    file: ValidationFile,
    scope: Scope,
    extensions: Vec<std::sync::Arc<dyn regia_asset_pipeline::validators::Validator>>,
) -> Vec<CheckFinding> {
    let _span = tracing::info_span!("validate_run", trigger = "agent").entered();
    let mut registry = ValidatorRegistry::with_rules(&file);
    crate::extension::validators::add_to(&mut registry, &extensions);
    let settings = RunSettings {
        scope,
        trigger: Trigger::Agent,
        exclude: file.exclude.clone(),
        ..RunSettings::default()
    };
    let report = registry.run_with(&set, &settings);
    validation_report_to_findings(&report)
}

fn validation_report_to_findings(report: &ValidationReport) -> Vec<CheckFinding> {
    let mut out = Vec::new();
    for row in &report.results {
        for finding in &row.findings {
            out.push(CheckFinding {
                code: finding.code.clone(),
                severity: match finding.severity {
                    Severity::Info => CheckSeverity::Info,
                    Severity::Warning => CheckSeverity::Warning,
                    Severity::Error => CheckSeverity::Error,
                },
                entity: None,
                path: Some(row.asset.clone()),
                text: finding.text.clone(),
                hint: finding.hint.clone(),
                source: row.validator.clone(),
            });
        }
    }
    out
}

/// Project-wide level/prefab kinds lint, missing references, and `.logic.ron` checks for
/// `scene.check { scope: "project" }`.
fn scan_project_levels_and_logic(world: &World, root: &Path) -> Vec<CheckFinding> {
    let mut out = Vec::new();
    let assets_dir = root.join("assets");
    if !assets_dir.is_dir() {
        return out;
    }

    // 1. Kinds lint across all project levels and prefabs.
    let manifest = root.join(regia_core::brand::MANIFEST_FILE);
    let strictness = std::fs::read_to_string(manifest)
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| {
            t.get("kinds")
                .and_then(|k| k.get("strictness"))
                .and_then(|s| s.as_str())
                .and_then(|s| s.parse::<regia_scene::kind::lint::Strictness>().ok())
        })
        .unwrap_or_default();
    if strictness != regia_scene::kind::lint::Strictness::Off {
        let files = regia_scene::kind::scan::scan_project(root);
        let catalog = regia_scene::kind::scan::KindCatalog::new(
            world.get_resource::<regia_scene::kind::KindRegistry>(),
            &files,
        );
        for f in regia_scene::kind::lint::lint_project(&files, &catalog, strictness) {
            let severity = match f.severity {
                regia_scene::kind::lint::Severity::Note => CheckSeverity::Info,
                regia_scene::kind::lint::Severity::Warning => CheckSeverity::Warning,
                regia_scene::kind::lint::Severity::Error => CheckSeverity::Error,
            };
            out.push(CheckFinding {
                code: f.code,
                severity,
                entity: None,
                path: Some(f.file),
                text: format!(
                    "{} ({}): {}",
                    f.name.as_deref().unwrap_or("(unnamed)"),
                    f.entity,
                    f.message
                ),
                hint: None,
                source: "kinds_lint".to_owned(),
            });
        }
    }

    // 2. Missing references on every level/prefab and logic validation on every `.logic.ron`.
    let mut stack = vec![assets_dir];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if name.ends_with(regia_scene::level_dir::LEVEL_DIR_SUFFIX) {
                    scan_missing_refs_file(root, &path, &mut out);
                } else {
                    stack.push(path);
                }
            } else if ft.is_file() {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".level.ron")
                    || lower.ends_with(".prefab.ron")
                    || lower.ends_with(".variant.ron")
                {
                    scan_missing_refs_file(root, &path, &mut out);
                } else if lower.ends_with(".logic.ron") {
                    scan_logic_file(world, root, &path, &mut out);
                }
            }
        }
    }

    out
}

fn scan_missing_refs_file(root: &Path, full: &Path, out: &mut Vec<CheckFinding>) {
    let rel = full
        .strip_prefix(root)
        .unwrap_or(full)
        .to_string_lossy()
        .replace('\\', "/");
    let Ok(missing) = crate::missing_refs::scan_file(root, full) else {
        return;
    };
    for row in missing {
        let owners = row.owners.join(", ");
        out.push(CheckFinding {
            code: MISSING_REFERENCE_CODE.to_owned(),
            severity: CheckSeverity::Error,
            entity: None,
            path: Some(rel.clone()),
            text: format!(
                "`{rel}` references missing {} `{}` (held by {owners})",
                row.kind, row.reference
            ),
            hint: Some(format!("fix missing reference `{}` in `{rel}`", row.reference)),
            source: "missing_references".to_owned(),
        });
    }
}

fn scan_logic_file(world: &World, root: &Path, full: &Path, out: &mut Vec<CheckFinding>) {
    let rel = full
        .strip_prefix(root)
        .unwrap_or(full)
        .to_string_lossy()
        .replace('\\', "/");
    let Ok(text) = std::fs::read_to_string(full) else {
        return;
    };
    match regia_ai::logic_edit::LogicGraphDoc::from_ron(&text, &Default::default()) {
        Ok(doc) => {
            for issue in crate::logic_graph_editor::validate_doc(world, &doc) {
                out.push(CheckFinding {
                    code: issue.code.to_owned(),
                    severity: match issue.severity {
                        regia_ai::logic_edit::LogicSeverity::Error => CheckSeverity::Error,
                        regia_ai::logic_edit::LogicSeverity::Warning => CheckSeverity::Warning,
                    },
                    entity: None,
                    path: Some(rel.clone()),
                    text: issue.message,
                    hint: issue.node.map(|n| format!("inspect node {n} in `{rel}`")),
                    source: "logic_validate".to_owned(),
                });
            }
        }
        Err(err) => out.push(CheckFinding {
            code: err.reason().to_owned(),
            severity: CheckSeverity::Error,
            entity: None,
            path: Some(rel.clone()),
            text: format!("`{rel}` is not a valid logic graph: {err}"),
            hint: Some(format!("fix syntax or version in `{rel}`")),
            source: "logic_validate".to_owned(),
        }),
    }
}

/// Publishes every finding (not truncated) to the Problems panel, replacing prior write-check rows.
pub fn publish_to_problems(world: &mut World, report: &CheckReport) {
    let mut panels = world.get_resource_or_insert_with::<AssetPanels>(Default::default);
    panels
        .problems
        .rows
        .retain(|row| !row.validator.starts_with(WRITE_CHECK_VALIDATOR_PREFIX));
    push_report_rows(&mut panels.problems.rows, report);
    sort_problem_rows(&mut panels.problems.rows);
}

fn append_to_problems(world: &mut World, report: &CheckReport) {
    let mut panels = world.get_resource_or_insert_with::<AssetPanels>(Default::default);
    push_report_rows(&mut panels.problems.rows, report);
    sort_problem_rows(&mut panels.problems.rows);
}

fn push_report_rows(rows: &mut Vec<ProblemRow>, report: &CheckReport) {
    for finding in &report.findings {
        let severity = match finding.severity {
            CheckSeverity::Error => Severity::Error,
            CheckSeverity::Warning => Severity::Warning,
            CheckSeverity::Info => Severity::Info,
        };
        let asset = finding.path.clone().unwrap_or_else(|| {
            finding
                .entity
                .map_or_else(|| "(scene)".to_owned(), |e| format!("entity:{e}"))
        });
        let source = if finding.source.is_empty() {
            "scene".to_owned()
        } else {
            finding.source.clone()
        };
        rows.push(ProblemRow {
            severity,
            code: finding.code.clone(),
            validator: format!("{WRITE_CHECK_VALIDATOR_PREFIX}{source}"),
            asset,
            text: finding.text.clone(),
            hint: finding.hint.clone(),
        });
    }
}

fn sort_problem_rows(rows: &mut [ProblemRow]) {
    rows.sort_by_key(|row| match row.severity {
        Severity::Error => 0u8,
        Severity::Warning => 1,
        Severity::Info => 2,
    });
}

// ---------------------------------------------------------------------------
// Play hold: `editor.play` (agent) and `PlayCheckDialog` (human UI)
// ---------------------------------------------------------------------------

/// Enforces `config/validation.ron`'s `write_check.mode == Block` before `editor.play` queues play.
///
/// - `ignore_check: true` bypasses the hold, requires `Permission::EditScene`, and is logged in the
///   audit entry by `regia_agent::safety::AuditLog`.
/// - Under `Off` or `Report`, Play is never held.
/// - Under `Block`, returns `play_check_failed` carrying the first 10 blocking findings while any
///   finding at or above `block_play_on` is open for the open level.
///
/// # Errors
///
/// `F0002` for a non-boolean `ignore_check`, `F0005` (`PERMISSION_DENIED`) when `ignore_check: true`
/// lacks `edit_scene`, or `play_check_failed` when open findings block Play.
pub fn check_before_agent_play(world: &mut World, params: &Value) -> Result<(), RpcError> {
    let ignore_check = match params.get("ignore_check").filter(|v| !v.is_null()) {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`ignore_check` must be a boolean"))?,
    };
    if ignore_check {
        let permissions = world
            .get_resource_or_insert_with::<regia_agent::AgentPermissions>(Default::default)
            .clone();
        if !permissions.allows(Permission::EditScene) {
            return Err(permissions.denied_error(Permission::EditScene));
        }
        world.insert_resource(PlayCheckBypass(true));
        return Ok(());
    }

    let policy = read_policy(world);
    if policy.mode != WritePolicyMode::Block {
        return Ok(());
    }

    let report = regia_agent::write_check::check_open_level(world);
    publish_to_problems(world, &report);
    let blocking = report.blocking_findings(policy.block_play_on);
    if !blocking.is_empty() {
        let shown: Vec<&CheckFinding> = blocking.iter().take(MAX_PLAY_ERROR_FINDINGS).collect();
        let threshold = match policy.block_play_on {
            PlayBlockThreshold::Error => "error",
            PlayBlockThreshold::Warning => "warning",
        };
        let mut error = RpcError::new(
            INVALID_PARAMS,
            PLAY_CHECK_FAILED,
            format!(
                "play blocked: {} open finding(s) at or above {threshold}",
                blocking.len()
            ),
            "fix the open findings, call scene.check, or pass {\"ignore_check\": true} to editor.play",
        );
        if let Some(Value::Object(data)) = error.data.as_mut() {
            data.insert("findings".to_owned(), json!(shown));
            data.insert("total".to_owned(), json!(blocking.len()));
            data.insert("errors".to_owned(), json!(report.errors));
            data.insert("warnings".to_owned(), json!(report.warnings));
        }
        return Err(error);
    }

    world.insert_resource(PlayCheckBypass(true));
    Ok(())
}

/// Intercepts a human Play request inside `pie::apply_request` under `write_check.mode == Block`.
///
/// Returns `Some(toast)` and opens [`PlayCheckDialog`] when blocked; returns `None` to start play.
pub fn hold_for_play_check(world: &mut World, options: PlayOptions) -> Option<String> {
    if let Some(mut bypass) = world.get_resource_mut::<PlayCheckBypass>()
        && bypass.0
    {
        bypass.0 = false;
        return None;
    }
    let policy = read_policy(world);
    if policy.mode != WritePolicyMode::Block {
        return None;
    }
    let report = regia_agent::write_check::check_open_level(world);
    publish_to_problems(world, &report);
    let blocking = report.blocking_findings(policy.block_play_on);
    if blocking.is_empty() {
        return None;
    }
    let count = blocking.len();
    world.insert_resource(PlayCheckDialog {
        open: true,
        findings: blocking,
        play_after: Some(options),
    });
    Some(format!("play held: {count} open finding(s)"))
}

/// Human clicks "Play anyway": closes [`PlayCheckDialog`], authorizes one play start, and re-queues
/// the waiting play request.
pub fn confirm_play_anyway(world: &mut World) {
    let play_after = world.get_resource::<PlayCheckDialog>().and_then(|d| d.play_after);
    world.insert_resource(PlayCheckDialog::default());
    if let Some(options) = play_after {
        world.insert_resource(PlayCheckBypass(true));
        let request = if options == PlayOptions::default() {
            PieRequest::Play
        } else {
            PieRequest::PlayWith(options)
        };
        world
            .get_resource_or_insert_with::<PieRequests>(Default::default)
            .push(request);
    }
}

/// Closes [`PlayCheckDialog`] without starting play.
pub fn cancel_play_check_dialog(world: &mut World) {
    world.insert_resource(PlayCheckDialog::default());
}

/// Draws [`PlayCheckDialog`] when open: lists open findings and offers "Play anyway" and "Cancel".
pub fn play_check_dialog(ctx: &egui::Context, world: &mut World) {
    use crate::agent_parity::{PLAY_CHECK_DIALOG_ANYWAY, PLAY_CHECK_DIALOG_CANCEL, action_button_text};
    let Some(dialog) = world
        .get_resource::<PlayCheckDialog>()
        .cloned()
        .filter(|d| d.open)
    else {
        return;
    };
    let _span = tracing::trace_span!("play_check_dialog").entered();
    let mut play_anyway = false;
    let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    let tokens = crate::theme::ui_tokens(ctx);
    egui::Window::new(tr!(
        "ed-write-check-dialog-title",
        "Play held by validation checks"
    ))
    .id(egui::Id::new("play-check-hold-dialog"))
    .collapsible(false)
    .resizable(true)
    .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
    .show(ctx, |ui| {
        ui.label(tr!(
            "ed-write-check-dialog-body",
            "Open findings block Play under config/validation.ron (write_check.mode: Block)."
        ));
        ui.add_space(ui.spacing().item_spacing.y);
        egui::ScrollArea::vertical()
            .id_salt("play-check-findings")
            .max_height(ui.spacing().interact_size.y * 12.0)
            .show(ui, |ui| {
                for finding in dialog.findings.iter().take(MAX_PLAY_ERROR_FINDINGS) {
                    let color = match finding.severity {
                        CheckSeverity::Error => tokens.error,
                        CheckSeverity::Warning => tokens.warn,
                        CheckSeverity::Info => tokens.muted,
                    };
                    ui.colored_label(
                        color,
                        format!(
                            "[{}] {}: {}",
                            finding.severity.as_str(),
                            finding.code,
                            finding.text
                        ),
                    );
                    if let Some(hint) = &finding.hint {
                        ui.colored_label(
                            tokens.muted,
                            format!("  {}", tr!("ed-write-check-hint", "hint: { $hint }", hint = hint)),
                        );
                    }
                }
                if dialog.findings.len() > MAX_PLAY_ERROR_FINDINGS {
                    let extra = dialog.findings.len() - MAX_PLAY_ERROR_FINDINGS;
                    ui.colored_label(
                        tokens.muted,
                        tr!(
                            "ed-write-check-more-findings",
                            "... and { $count ->\n    [one] { $count } more finding\n   *[other] { $count } more findings\n} in the Problems panel",
                            count = extra
                        ),
                    );
                }
            });
        ui.add_space(ui.spacing().item_spacing.y);
        ui.horizontal(|ui| {
            if action_button_text(
                ui,
                &PLAY_CHECK_DIALOG_ANYWAY,
                tr!("ed-write-check-dialog-play-anyway", "Play anyway"),
            )
            .clicked()
            {
                play_anyway = true;
            }
            if action_button_text(
                ui,
                &PLAY_CHECK_DIALOG_CANCEL,
                tr!("ed-write-check-dialog-cancel", "Cancel"),
            )
            .clicked()
            {
                cancel = true;
            }
        });
    });
    if play_anyway {
        confirm_play_anyway(world);
    } else if cancel {
        cancel_play_check_dialog(world);
    }
}

/// Resolves a project-relative path under `root`, for tests.
#[cfg(test)]
fn write_validation_ron(root: &Path, text: &str) {
    let dir = root.join("config");
    std::fs::create_dir_all(&dir).expect("mkdir config");
    std::fs::write(dir.join("validation.ron"), text).expect("write validation.ron");
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_asset_pipeline::asset_graph::{AssetEntry, AssetKind, AssetSet};

    #[derive(Component, Reflect, Clone, Debug, PartialEq)]
    #[reflect(Component)]
    struct Door {
        key_item: Entity,
    }

    fn editor_world(root: std::path::PathBuf) -> World {
        let mut world = World::new();
        let registry = AppTypeRegistry::default();
        {
            let mut r = registry.write();
            r.register::<Name>();
            r.register::<Door>();
        }
        world.insert_resource(registry);
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root),
        });
        install(&mut world);
        world
    }

    #[test]
    fn play_hold_blocks_only_under_block_mode_and_respects_threshold() {
        let dir = regia_test_utils::unique_temp_dir("ed-write-check-play-hold");
        let mut world = editor_world(dir.clone());
        let key = world.spawn(Name::new("Key")).id();
        let door = world.spawn((Name::new("Door"), Door { key_item: key })).id();
        world.despawn(key);

        // Default (Report): play is NOT held.
        assert!(check_before_agent_play(&mut world, &json!({})).is_ok());

        // Off: play is NOT held.
        write_validation_ron(&dir, "(format_version: 2, write_check: (mode: Off))\n");
        assert!(check_before_agent_play(&mut world, &json!({})).is_ok());

        // Block: play IS held with `play_check_failed` and up to 10 findings.
        write_validation_ron(
            &dir,
            "(format_version: 2, write_check: (mode: Block, block_play_on: Error))\n",
        );
        let err = check_before_agent_play(&mut world, &json!({})).expect_err("blocked");
        let data = err.data.expect("data");
        assert_eq!(data["code"], PLAY_CHECK_FAILED);
        assert_eq!(data["total"], 1);
        assert_eq!(data["findings"][0]["code"], MISSING_REFERENCE_CODE);
        assert_eq!(data["findings"][0]["entity"], door.to_bits());

        // `ignore_check: true` without edit_scene permission is denied.
        let mut read_play_only = regia_agent::AgentPermissions::default();
        read_play_only.config.permissions = ["read".into(), "play".into()].into_iter().collect();
        world.insert_resource(read_play_only);
        let denied = check_before_agent_play(&mut world, &json!({ "ignore_check": true }))
            .expect_err("needs edit_scene");
        assert_eq!(denied.code, regia_agent::protocol::PERMISSION_DENIED);

        // With edit_scene permission, `ignore_check: true` passes.
        world.insert_resource(regia_agent::AgentPermissions::default());
        assert!(check_before_agent_play(&mut world, &json!({ "ignore_check": true })).is_ok());

        // Fix the broken reference -> play starts without `ignore_check`.
        let new_key = world.spawn(Name::new("NewKey")).id();
        world.entity_mut(door).insert(Door { key_item: new_key });
        assert!(check_before_agent_play(&mut world, &json!({})).is_ok());
    }

    #[test]
    fn human_play_hold_opens_dialog_and_play_anyway_queues_play() {
        let dir = regia_test_utils::unique_temp_dir("ed-write-check-human-hold");
        write_validation_ron(
            &dir,
            "(format_version: 2, write_check: (mode: Block, block_play_on: Error))\n",
        );
        let mut world = editor_world(dir);
        let key = world.spawn(Name::new("Key")).id();
        world.spawn((Name::new("Door"), Door { key_item: key }));
        world.despawn(key);

        let held = hold_for_play_check(&mut world, PlayOptions::default());
        assert!(held.is_some(), "human Play should be held");
        let dialog = world.resource::<PlayCheckDialog>();
        assert!(dialog.open);
        assert_eq!(dialog.findings.len(), 1);

        confirm_play_anyway(&mut world);
        assert!(!world.resource::<PlayCheckDialog>().open);
        let queued = world.resource::<PieRequests>().queue.clone();
        assert_eq!(queued, vec![PieRequest::Play]);
        // Bypass consumes once and lets Play proceed.
        assert!(hold_for_play_check(&mut world, PlayOptions::default()).is_none());
    }

    #[test]
    fn asset_validator_unit_check_catches_planted_bad_name_and_passes_clean() {
        let file = ValidationFile::from_ron(
            r#"(format_version: 2, rules: [PathStyle(id: "lower", glob: "assets/**", style: LowerAscii)])"#,
        )
        .expect("parse");
        let mut clean_set = AssetSet::new();
        clean_set.push(AssetEntry::new(
            "assets/materials/hull_paint.material.ron",
            AssetKind::Material,
        ));
        let clean = run_asset_validators(
            clean_set,
            file.clone(),
            Scope::Changed(vec!["assets/materials/hull_paint.material.ron".into()]),
            Vec::new(),
        );
        assert!(clean.is_empty(), "{clean:#?}");

        let mut bad_set = AssetSet::new();
        bad_set.push(AssetEntry::new(
            "assets/materials/BadName.material.ron",
            AssetKind::Material,
        ));
        let bad = run_asset_validators(
            bad_set,
            file,
            Scope::Changed(vec!["assets/materials/BadName.material.ron".into()]),
            Vec::new(),
        );
        assert_eq!(bad.len(), 1, "{bad:#?}");
        assert_eq!(bad[0].code, "validate_name_style");
    }

    #[test]
    fn background_worker_reports_pending_then_delivers_to_next_write_and_problems() {
        let dir = regia_test_utils::unique_temp_dir("ed-write-check-worker");
        std::fs::create_dir_all(dir.join("assets/materials")).expect("mkdir");
        std::fs::write(dir.join("assets/materials/BadName.material.ron"), "()").expect("write");
        write_validation_ron(
            &dir,
            r#"(format_version: 2, rules: [PathStyle(id: "snake", glob: "assets/**", style: SnakeCase)])"#,
        );
        let mut world = editor_world(dir);
        // Force the worker path deterministically.
        world.resource_mut::<WriteCheckWorker>().async_threshold = 0;

        let (initial, pending) = validate_assets(
            &mut world,
            AssetCheckScope::ChangedWrite(vec!["assets/materials/BadName.material.ron".into()]),
        );
        if pending {
            assert!(initial.is_empty());
            assert!(tick_worker(&mut world, true));
            let drained = drain_pending(&mut world);
            assert!(
                drained.iter().any(|f| f.code == "validate_name_style"),
                "{drained:#?}"
            );
            let panels = world.resource::<AssetPanels>();
            assert!(
                panels
                    .problems
                    .rows
                    .iter()
                    .any(|r| r.code == "validate_name_style"),
                "{:?}",
                panels.problems.rows
            );
        } else {
            // Worker completed before try_recv returned Empty; finding arrived inline directly.
            assert!(
                initial.iter().any(|f| f.code == "validate_name_style"),
                "{initial:#?}"
            );
        }
    }
}
