// SPDX-License-Identifier: MPL-2.0
//! Post-write checks after agent writes and `scene.check` (`docs/specs/32-asset-validation-and-audit.md`
//! § 14, ADR-16385, ADR-16449).
//!
//! Runs live-world checks (kinds lint, entity and asset reference checks, and attached logic graph
//! validation) on the entities touched by a mutating agent write — or against a read-only
//! `StagedOverlay` for `dry_run` previews — and delegates desktop-only policy loading, asset
//! validation, and Problems-panel publishing to an optional [`WriteCheckHook`] installed by the
//! editor.

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use regia_ai::logic::LogicGraphRef;
use regia_ai::logic_edit::{self, LogicGraphDoc, LogicIssue, LogicSeverity};
use regia_ai::tree::BtTaskRegistry;
use regia_app::prelude::*;
use regia_asset::{AssetId, AssetServer, MetaSidecar};
use regia_core::id::Guid;
use regia_ecs::attrs::AssetFilter;
use regia_ecs::reflect::serde::TypedReflectDeserializer;
use regia_ecs::reflect::{
    PartialReflect, ReflectComponent, ReflectFromReflect, ReflectPath, ReflectRef, TypeInfo, TypeRegistry,
};
use regia_scene::kind::lint::{Strictness, TWO_ROLES_SUGGESTION};
use regia_scene::kind::roles::{ComponentProbe, classify, has_game_component};
use regia_scene::kind::{KindRegistry, KindTag, resolve_kind};
use serde::de::DeserializeSeed;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// Maximum findings returned inline in a `check` object (spec 32 § 14).
pub const MAX_INLINE_FINDINGS: usize = 50;

/// Maximum findings included in `play_check_failed` error data (spec 32 § 14).
pub const MAX_PLAY_ERROR_FINDINGS: usize = 10;

/// Error code returned by `editor.play` when `Block` mode holds play (spec 32 § 14).
pub const PLAY_CHECK_FAILED: &str = "play_check_failed";

/// Finding code for broken entity or asset references on the live world (spec 32 § 14).
pub const MISSING_REFERENCE_CODE: &str = "missing_reference";

/// Severity of a write-check finding (`info` | `warning` | `error`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckSeverity {
    /// Informational suggestion.
    Info,
    /// Warning finding.
    Warning,
    /// Error finding.
    Error,
}

impl CheckSeverity {
    /// Sort rank: worst first (`Error` < `Warning` < `Info`).
    #[must_use]
    pub const fn sort_rank(self) -> u8 {
        match self {
            Self::Error => 0,
            Self::Warning => 1,
            Self::Info => 2,
        }
    }

    /// Lowercase label (`info`, `warning`, `error`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// Runtime mirror of `config/validation.ron`'s `WriteCheckMode` (keeps `regia_agent` runtime-safe).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WritePolicyMode {
    /// No automatic check on agent writes; `scene.check` still works.
    Off,
    /// Attach findings in `check` and publish to the Problems panel.
    #[default]
    Report,
    /// As `Report`, and hold Play when open findings meet or exceed `block_play_on`.
    Block,
}

/// Runtime mirror of `config/validation.ron`'s `BlockPlayOn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayBlockThreshold {
    /// Hold Play on `Error` or `Warning`.
    Warning,
    /// Hold Play on `Error` only (default).
    #[default]
    Error,
}

impl PlayBlockThreshold {
    /// Whether `severity` meets or exceeds this threshold.
    #[must_use]
    pub const fn blocks(self, severity: CheckSeverity) -> bool {
        match self {
            Self::Error => matches!(severity, CheckSeverity::Error),
            Self::Warning => matches!(severity, CheckSeverity::Error | CheckSeverity::Warning),
        }
    }
}

/// Active write-check policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WritePolicy {
    /// Mode (`Off`, `Report`, `Block`).
    pub mode: WritePolicyMode,
    /// Minimum severity that holds Play in `Block` mode.
    pub block_play_on: PlayBlockThreshold,
}

/// Optional test/runtime override of [`WritePolicy`] when no [`WriteCheckHook`] is installed.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct WritePolicyOverride(pub WritePolicy);

/// One finding produced by a write check or `scene.check` (spec 32 § 14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckFinding {
    /// Stable lowercase finding code (reuses existing kinds, reference, logic and validator codes).
    pub code: String,
    /// Finding severity (`info`, `warning`, `error`).
    pub severity: CheckSeverity,
    /// Entity bits this finding refers to, when applicable.
    pub entity: Option<u64>,
    /// Project-relative asset path this finding refers to, when applicable.
    pub path: Option<String>,
    /// Human-readable problem description.
    pub text: String,
    /// Actionable fix hint, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Originating check or validator name (used by the Problems panel; omitted from wire JSON).
    #[serde(skip)]
    pub source: String,
}

/// Complete report from a write check or `scene.check`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckReport {
    /// Whether the check ran.
    pub ran: bool,
    /// All findings (sorted worst-first, deduplicated). Serialized JSON caps at [`MAX_INLINE_FINDINGS`].
    pub findings: Vec<CheckFinding>,
    /// Total count of `Error` findings (before truncation).
    pub errors: usize,
    /// Total count of `Warning` findings (before truncation).
    pub warnings: usize,
    /// Elapsed wall time in microseconds.
    pub duration_us: u64,
    /// True when more than [`MAX_INLINE_FINDINGS`] findings were produced.
    pub truncated: bool,
    /// True when background asset validation is still running on the validation worker.
    pub pending: bool,
}

impl CheckReport {
    /// Finalizes a list of findings into a sorted, deduplicated report.
    #[must_use]
    pub fn from_findings(mut findings: Vec<CheckFinding>, duration_us: u64, pending: bool) -> Self {
        findings.sort_by(|a, b| {
            a.severity
                .sort_rank()
                .cmp(&b.severity.sort_rank())
                .then_with(|| a.entity.cmp(&b.entity))
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.code.cmp(&b.code))
                .then_with(|| a.text.cmp(&b.text))
        });
        findings.dedup_by(|a, b| {
            a.code == b.code
                && a.severity == b.severity
                && a.entity == b.entity
                && a.path == b.path
                && a.text == b.text
        });
        let errors = findings
            .iter()
            .filter(|f| f.severity == CheckSeverity::Error)
            .count();
        let warnings = findings
            .iter()
            .filter(|f| f.severity == CheckSeverity::Warning)
            .count();
        let truncated = findings.len() > MAX_INLINE_FINDINGS;
        Self {
            ran: true,
            findings,
            errors,
            warnings,
            duration_us,
            truncated,
            pending,
        }
    }

    /// Serializes to the protocol's `check` JSON object (at most [`MAX_INLINE_FINDINGS`] findings).
    #[must_use]
    pub fn to_json(&self) -> Value {
        let shown: Vec<&CheckFinding> = self.findings.iter().take(MAX_INLINE_FINDINGS).collect();
        let mut out = json!({
            "ran": self.ran,
            "findings": shown,
            "errors": self.errors,
            "warnings": self.warnings,
            "duration_us": self.duration_us,
            "truncated": self.truncated,
        });
        if self.pending {
            out["pending"] = json!(true);
        }
        out
    }

    /// Blocking findings at or above `threshold`.
    #[must_use]
    pub fn blocking_findings(&self, threshold: PlayBlockThreshold) -> Vec<CheckFinding> {
        self.findings
            .iter()
            .filter(|f| threshold.blocks(f.severity))
            .cloned()
            .collect()
    }
}

/// Asset-validator request passed to the desktop editor's [`WriteCheckHook`].
#[derive(Debug, Clone)]
pub enum AssetCheckScope {
    /// Touched paths from an agent write (may run on the validation worker).
    ChangedWrite(Vec<String>),
    /// Explicit `scene.check { scope: "changed" }` paths (runs synchronously).
    ChangedSync(Vec<String>),
    /// Open level asset paths (runs synchronously).
    Level(Vec<String>),
    /// Whole project: asset validators + every project level's kinds and references (runs synchronously).
    Project,
}

/// Optional host hook installed by `regia_editor` so desktop policy, asset validators, and the
/// Problems panel participate in post-write checks and `scene.check` without linking the pipeline
/// into `regia_agent`.
#[derive(Resource, Clone, Copy)]
pub struct WriteCheckHook {
    /// Reads the active `write_check` policy from `config/validation.ron`.
    pub policy: fn(&World) -> WritePolicy,
    /// Runs asset validators (and project-wide file checks for [`AssetCheckScope::Project`]).
    /// Returns `(findings, pending)`.
    pub validate_assets: fn(&mut World, AssetCheckScope) -> (Vec<CheckFinding>, bool),
    /// Validates a parsed logic graph document using the editor's binding catalog when available.
    pub validate_logic: fn(&World, &LogicGraphDoc) -> Vec<LogicIssue>,
    /// Publishes the full report (before inline truncation) to the Problems panel.
    pub publish: fn(&mut World, &CheckReport),
    /// Drains any findings completed by the background validation worker since the last call.
    pub drain_pending: fn(&mut World) -> Vec<CheckFinding>,
}

/// Remembers the last committed write's touched entities and paths for `scene.check { scope: "changed" }`.
#[derive(Resource, Debug, Clone, Default)]
pub struct LastTouched {
    /// Entity bits touched by the most recent checked write.
    pub entities: Vec<u64>,
    /// Project-relative asset paths touched by the most recent checked write.
    pub paths: Vec<String>,
}

/// Whether `method` runs the automatic post-write check (spec 32 § 14).
#[must_use]
pub fn is_checked_write(method: &str) -> bool {
    matches!(
        method,
        "scene.apply_edits"
            | "scene.spawn"
            | "scene.set_property"
            | "scene.add_component"
            | "editor.spawn"
            | "editor.set_property"
            | "editor.add_component"
            | "editor.spawn_prefab"
            | "editor.edit_asset"
            | "editor.edit_material"
    )
}

/// Active [`WritePolicy`] for `world`.
#[must_use]
pub fn active_policy(world: &World) -> WritePolicy {
    if let Some(hook) = world.get_resource::<WriteCheckHook>() {
        return (hook.policy)(world);
    }
    if let Some(override_policy) = world.get_resource::<WritePolicyOverride>() {
        return override_policy.0;
    }
    WritePolicy::default()
}

/// Post-dispatch hook called right after a handler returns `Ok(value)`.
///
/// Attaches `value["check"]` for checked write methods unless the active policy is
/// [`WritePolicyMode::Off`]. Never mutates the scene and never fails the write.
#[doc(hidden)]
pub fn after_call(world: &mut World, method: &str, params: &Value, value: &mut Value, dry_run: bool) {
    if !is_checked_write(method) {
        return;
    }
    let policy = active_policy(world);
    if policy.mode == WritePolicyMode::Off {
        return;
    }
    if !dry_run && value.get("applied").and_then(Value::as_bool) == Some(false) {
        return;
    }
    let report = if dry_run {
        run_dry_run_check(world, method, params)
    } else {
        run_committed_write_check(world, method, params, value)
    };
    if let Some(obj) = value.as_object_mut() {
        obj.insert("check".to_owned(), report.to_json());
    }
}

/// `scene.check { scope?: "changed" | "level" | "project", entities?: [id], paths?: [string] }`.
#[doc(hidden)]
pub fn scene_check(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let scope_param = crate::params::opt_str(params, "scope")?;
    let explicit_entities = parse_entity_list(params.get("entities"))?;
    let root = crate::req_path::project_root(world);
    let explicit_paths = parse_path_list(&root, params.get("paths"))?;

    let scope = match scope_param {
        Some(s) => s,
        None if explicit_entities.is_some() || explicit_paths.is_some() => "changed",
        None => "level",
    };
    if !matches!(scope, "changed" | "level" | "project") {
        return Err(RpcError::invalid_params(format!(
            "`scope` must be \"changed\", \"level\", or \"project\" (got {scope:?})"
        )));
    }

    let report = match scope {
        "changed" => {
            let last = world.get_resource::<LastTouched>().cloned().unwrap_or_default();
            let entities = explicit_entities.unwrap_or(last.entities);
            let paths = explicit_paths.unwrap_or(last.paths);
            check_changed_sync(world, &entities, &paths)
        }
        "level" => {
            let mut report = check_open_level(world);
            if let Some(filter) = explicit_entities {
                let set: BTreeSet<u64> = filter.into_iter().collect();
                let filtered: Vec<CheckFinding> = report
                    .findings
                    .into_iter()
                    .filter(|f| f.entity.is_none_or(|e| set.contains(&e)))
                    .collect();
                report = CheckReport::from_findings(filtered, report.duration_us, report.pending);
            }
            report
        }
        "project" => check_project(world),
        _ => return Err(RpcError::invalid_params(format!("invalid `scope` {scope:?}"))),
    };

    if let Some(hook) = world.get_resource::<WriteCheckHook>().copied() {
        (hook.publish)(world, &report);
    }
    Ok(report.to_json())
}

/// Runs all live-world checks (and level asset checks via hook) over the open level.
///
/// Called by `scene.check { scope: "level" }` and by the editor's Play hold check.
#[must_use]
pub fn check_open_level(world: &mut World) -> CheckReport {
    let _span = tracing::info_span!("write_check_level").entered();
    let started = Instant::now();
    let entities = all_scene_entities(world);
    let mut findings = run_live_scene_checks(world, &entities, false, &StagedOverlay::default());

    if let Some(hook) = world.get_resource::<WriteCheckHook>().copied() {
        let mut level_paths = collect_world_asset_paths(world, &entities);
        level_paths.sort();
        level_paths.dedup();
        let (asset_findings, _pending) = (hook.validate_assets)(world, AssetCheckScope::Level(level_paths));
        findings.extend(asset_findings);
    }

    let duration_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    CheckReport::from_findings(findings, duration_us, false)
}

/// Runs live-world checks over the given entity bits and synchronous asset validation over `paths`.
#[must_use]
pub fn check_changed_sync(world: &mut World, entity_bits: &[u64], paths: &[String]) -> CheckReport {
    let _span = tracing::info_span!(
        "write_check_changed",
        entities = entity_bits.len(),
        paths = paths.len()
    )
    .entered();
    let started = Instant::now();
    let entities: Vec<Entity> = entity_bits
        .iter()
        .filter_map(|&bits| Entity::try_from_bits(bits))
        .filter(|&e| world.get_entity(e).is_ok())
        .collect();
    let mut findings = run_live_scene_checks(world, &entities, false, &StagedOverlay::default());

    // Validate any directly named `.logic.ron` files too.
    findings.extend(check_logic_paths(world, paths));

    if let Some(hook) = world.get_resource::<WriteCheckHook>().copied()
        && !paths.is_empty()
    {
        let (asset_findings, _pending) =
            (hook.validate_assets)(world, AssetCheckScope::ChangedSync(paths.to_vec()));
        findings.extend(asset_findings);
    }
    let duration_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    CheckReport::from_findings(findings, duration_us, false)
}

/// Runs project-wide checks: live open level + every project level's kinds/references + § 4 asset validators.
#[must_use]
pub fn check_project(world: &mut World) -> CheckReport {
    let _span = tracing::info_span!("write_check_project").entered();
    let started = Instant::now();
    let entities = all_scene_entities(world);
    let mut findings = run_live_scene_checks(world, &entities, false, &StagedOverlay::default());

    if let Some(hook) = world.get_resource::<WriteCheckHook>().copied() {
        let (project_findings, _pending) = (hook.validate_assets)(world, AssetCheckScope::Project);
        findings.extend(project_findings);
    } else {
        // Without the editor hook, still run project-wide kinds lint if a project root exists.
        let root = crate::req_path::project_root(world);
        if root.join("assets").is_dir() {
            let strictness = project_strictness(&root).unwrap_or(Strictness::Off);
            if strictness != Strictness::Off {
                let files = regia_scene::kind::scan::scan_project(&root);
                let catalog =
                    regia_scene::kind::scan::KindCatalog::new(world.get_resource::<KindRegistry>(), &files);
                for f in regia_scene::kind::lint::lint_project(&files, &catalog, strictness) {
                    findings.push(CheckFinding {
                        code: f.code,
                        severity: map_kind_severity(f.severity),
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
        }
    }

    let duration_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    CheckReport::from_findings(findings, duration_us, false)
}

/// Runs checks after a committed write call, updates [`LastTouched`], and publishes to Problems.
fn run_committed_write_check(world: &mut World, method: &str, params: &Value, value: &Value) -> CheckReport {
    let _span = tracing::info_span!("write_check_after_write", method).entered();
    let started = Instant::now();
    let (touched_entities, had_despawn, touched_paths) =
        extract_committed_targets(world, method, params, value);

    world.insert_resource(LastTouched {
        entities: touched_entities.iter().map(|e| e.to_bits()).collect(),
        paths: touched_paths.clone(),
    });

    let mut findings =
        run_live_scene_checks(world, &touched_entities, had_despawn, &StagedOverlay::default());

    findings.extend(check_logic_paths(world, &touched_paths));

    let mut pending = false;
    if let Some(hook) = world.get_resource::<WriteCheckHook>().copied() {
        // Any findings from a previous background worker run arrive in the next write's result.
        findings.extend((hook.drain_pending)(world));
        if !touched_paths.is_empty() {
            let (asset_findings, is_pending) =
                (hook.validate_assets)(world, AssetCheckScope::ChangedWrite(touched_paths));
            findings.extend(asset_findings);
            pending = is_pending;
        }
    }

    let duration_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let report = CheckReport::from_findings(findings, duration_us, pending);
    if let Some(hook) = world.get_resource::<WriteCheckHook>().copied() {
        (hook.publish)(world, &report);
    }
    report
}

/// Runs checks against a read-only [`StagedOverlay`] for a `dry_run: true` call.
fn run_dry_run_check(world: &mut World, method: &str, params: &Value) -> CheckReport {
    let _span = tracing::info_span!("write_check_dry_run", method).entered();
    let started = Instant::now();
    let overlay = build_staged_overlay(world, method, params);
    let touched: Vec<Entity> = overlay
        .touched_entities
        .iter()
        .copied()
        .filter(|e| !overlay.despawned.contains(e) && world.get_entity(*e).is_ok())
        .collect();
    let had_despawn = !overlay.despawned.is_empty();
    let findings = run_live_scene_checks(world, &touched, had_despawn, &overlay);
    let duration_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    CheckReport::from_findings(findings, duration_us, false)
}

/// Read-only staged mutation view layered over `&World` for `dry_run` checks.
#[derive(Default)]
struct StagedOverlay {
    /// Live entities (and their descendants) that a `despawn` op would remove.
    despawned: BTreeSet<Entity>,
    /// Live entities touched by `set_property`, `add_component`, `remove_component`, `reparent`.
    touched_entities: BTreeSet<Entity>,
    /// Staged component replacements/additions on live entities, keyed by `(entity, TypeId)`.
    overridden: BTreeMap<(Entity, TypeId), StagedComponent>,
    /// Components removed from live entities by `remove_component`.
    removed: BTreeSet<(Entity, TypeId)>,
    /// Entities that would be spawned by `spawn` ops.
    spawned: Vec<StagedSpawn>,
    /// Virtual parent overrides for `reparent`.
    reparented: BTreeMap<Entity, Option<Entity>>,
}

struct StagedComponent {
    short_name: String,
    type_path: String,
    value: Box<dyn PartialReflect>,
}

struct StagedSpawn {
    name: Option<String>,
    parent: Option<Entity>,
    components: Vec<(TypeId, StagedComponent)>,
}

/// Builds a read-only [`StagedOverlay`] describing what a `dry_run` write would change.
fn build_staged_overlay(world: &World, method: &str, params: &Value) -> StagedOverlay {
    let mut overlay = StagedOverlay::default();
    let Some(app_registry) = world.get_resource::<AppTypeRegistry>() else {
        return overlay;
    };
    let registry = app_registry.read();

    match method {
        "scene.apply_edits" => {
            let Some(edits) = params.get("edits").and_then(Value::as_array) else {
                return overlay;
            };
            for edit in edits {
                let op = edit.get("op").and_then(Value::as_str).unwrap_or("");
                match op {
                    "despawn" => {
                        if let Some(bits) = edit.get("entity").and_then(Value::as_u64)
                            && let Some(entity) = Entity::try_from_bits(bits)
                        {
                            collect_subtree_into(world, entity, &mut overlay.despawned);
                        }
                    }
                    "set_property" => {
                        stage_set_property(world, &registry, edit, &mut overlay);
                    }
                    "add_component" => {
                        stage_add_component(&registry, edit, &mut overlay);
                    }
                    "remove_component" => {
                        if let Some(bits) = edit.get("entity").and_then(Value::as_u64)
                            && let Some(entity) = Entity::try_from_bits(bits)
                            && let Some(comp) = edit.get("component").and_then(Value::as_str)
                            && let Ok(resolved) = crate::scene::resolve_component(&registry, comp)
                        {
                            let tid = resolved.registration.type_info().type_id();
                            overlay.touched_entities.insert(entity);
                            overlay.overridden.remove(&(entity, tid));
                            overlay.removed.insert((entity, tid));
                        }
                    }
                    "reparent" => {
                        if let Some(bits) = edit.get("entity").and_then(Value::as_u64)
                            && let Some(entity) = Entity::try_from_bits(bits)
                        {
                            let parent = edit
                                .get("parent")
                                .and_then(Value::as_u64)
                                .and_then(Entity::try_from_bits);
                            overlay.touched_entities.insert(entity);
                            overlay.reparented.insert(entity, parent);
                        }
                    }
                    "spawn" => {
                        stage_spawn(&registry, edit, &mut overlay);
                    }
                    _ => {}
                }
            }
        }
        "scene.set_property" | "editor.set_property" => {
            if let Some(list) = params.get("entities").and_then(Value::as_array) {
                for item in list {
                    if let Some(bits) = item.as_u64() {
                        let mut one = params.clone();
                        if let Some(obj) = one.as_object_mut() {
                            obj.insert("entity".to_owned(), json!(bits));
                        }
                        stage_set_property(world, &registry, &one, &mut overlay);
                    }
                }
            } else {
                stage_set_property(world, &registry, params, &mut overlay);
            }
        }
        _ => {}
    }

    overlay
}

fn stage_set_property(world: &World, registry: &TypeRegistry, edit: &Value, overlay: &mut StagedOverlay) {
    let Some(bits) = edit.get("entity").and_then(Value::as_u64) else {
        return;
    };
    let Some(entity) = Entity::try_from_bits(bits) else {
        return;
    };
    let Some(component) = edit.get("component").and_then(Value::as_str) else {
        return;
    };
    let Some(value) = edit.get("value") else {
        return;
    };
    let path = edit.get("path").and_then(Value::as_str).unwrap_or("");
    let Ok(resolved) = crate::scene::resolve_component(registry, component) else {
        return;
    };
    let tid = resolved.registration.type_info().type_id();
    let short_name = resolved
        .registration
        .type_info()
        .type_path_table()
        .short_path()
        .to_owned();
    let type_path = resolved.registration.type_info().type_path().to_owned();

    // Start from an existing staged override if present, otherwise clone the live component.
    let mut base: Option<Box<dyn PartialReflect>> = overlay
        .overridden
        .get(&(entity, tid))
        .and_then(|c| c.value.reflect_clone().ok().map(|b| b.into_partial_reflect()));
    if base.is_none() && world.get_entity(entity).is_ok() && !overlay.removed.contains(&(entity, tid)) {
        base = resolved
            .data
            .reflect(world.entity(entity))
            .and_then(|r| r.reflect_clone().ok().map(|b| b.into_partial_reflect()));
    }
    let Some(mut instance) = base else {
        return;
    };
    let field_res: Result<&mut dyn PartialReflect, _> = if path.is_empty() {
        Ok(instance.as_partial_reflect_mut())
    } else {
        path.reflect_element_mut(instance.as_mut())
    };
    let Ok(field) = field_res else {
        return;
    };
    let Some(field_reg) = field
        .get_represented_type_info()
        .map(TypeInfo::type_id)
        .and_then(|t| registry.get(t))
    else {
        return;
    };
    let Ok(new_val) = TypedReflectDeserializer::new(field_reg, registry).deserialize(value) else {
        return;
    };
    if field.try_apply(new_val.as_ref()).is_ok() {
        overlay.touched_entities.insert(entity);
        overlay.removed.remove(&(entity, tid));
        overlay.overridden.insert(
            (entity, tid),
            StagedComponent {
                short_name,
                type_path,
                value: instance,
            },
        );
    }
}

fn stage_add_component(registry: &TypeRegistry, edit: &Value, overlay: &mut StagedOverlay) {
    let Some(bits) = edit.get("entity").and_then(Value::as_u64) else {
        return;
    };
    let Some(entity) = Entity::try_from_bits(bits) else {
        return;
    };
    let Some(component) = edit.get("component").and_then(Value::as_str) else {
        return;
    };
    let Ok(resolved) = crate::scene::resolve_component(registry, component) else {
        return;
    };
    let tid = resolved.registration.type_info().type_id();
    let short_name = resolved
        .registration
        .type_info()
        .type_path_table()
        .short_path()
        .to_owned();
    let type_path = resolved.registration.type_info().type_path().to_owned();
    let partial: Option<Box<dyn PartialReflect>> = if let Some(val) = edit.get("value") {
        TypedReflectDeserializer::new(resolved.registration, registry)
            .deserialize(val)
            .ok()
    } else {
        use regia_ecs::reflect::std_traits::ReflectDefault;
        resolved
            .registration
            .data::<ReflectDefault>()
            .map(|d| d.default().into_partial_reflect())
    };
    if let Some(partial) = partial {
        let concrete = materialize_concrete(resolved.registration, partial);
        overlay.touched_entities.insert(entity);
        overlay.removed.remove(&(entity, tid));
        overlay.overridden.insert(
            (entity, tid),
            StagedComponent {
                short_name,
                type_path,
                value: concrete,
            },
        );
    }
}

fn stage_spawn(registry: &TypeRegistry, edit: &Value, overlay: &mut StagedOverlay) {
    let name = edit
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let parent = edit
        .get("parent")
        .and_then(Value::as_u64)
        .and_then(Entity::try_from_bits);
    let mut components = Vec::new();
    if let Some(map) = edit.get("components").and_then(Value::as_object) {
        for (comp_name, val) in map {
            if let Ok(resolved) = crate::scene::resolve_component(registry, comp_name)
                && let Ok(partial) =
                    TypedReflectDeserializer::new(resolved.registration, registry).deserialize(val)
            {
                let tid = resolved.registration.type_info().type_id();
                let short_name = resolved
                    .registration
                    .type_info()
                    .type_path_table()
                    .short_path()
                    .to_owned();
                let type_path = resolved.registration.type_info().type_path().to_owned();
                let concrete = materialize_concrete(resolved.registration, partial);
                components.push((
                    tid,
                    StagedComponent {
                        short_name,
                        type_path,
                        value: concrete,
                    },
                ));
            }
        }
    }
    overlay.spawned.push(StagedSpawn {
        name,
        parent,
        components,
    });
}

fn materialize_concrete(
    reg: &regia_ecs::reflect::TypeRegistration,
    partial: Box<dyn PartialReflect>,
) -> Box<dyn PartialReflect> {
    if let Some(from_reflect) = reg.data::<ReflectFromReflect>()
        && let Some(concrete) = from_reflect.from_reflect(partial.as_ref())
    {
        return concrete.into_partial_reflect();
    }
    partial
}

/// Extracts `(touched_entities, had_despawn, touched_paths)` from a committed write call.
fn extract_committed_targets(
    world: &World,
    method: &str,
    params: &Value,
    value: &Value,
) -> (Vec<Entity>, bool, Vec<String>) {
    let mut entities: BTreeSet<Entity> = BTreeSet::new();
    let mut had_despawn = false;
    let mut paths: BTreeSet<String> = BTreeSet::new();

    match method {
        "scene.apply_edits" => {
            let edits = params.get("edits").and_then(Value::as_array);
            let results = value.get("results").and_then(Value::as_array);
            if let Some(edits) = edits {
                for (index, edit) in edits.iter().enumerate() {
                    let row = results.and_then(|r| r.get(index));
                    if row.is_some_and(|r| r.get("ok").and_then(Value::as_bool) != Some(true)) {
                        continue;
                    }
                    let op = edit.get("op").and_then(Value::as_str).unwrap_or("");
                    match op {
                        "despawn" => had_despawn = true,
                        "spawn" => {
                            if let Some(bits) = row
                                .and_then(|r| r.get("result"))
                                .and_then(|r| r.get("entity"))
                                .and_then(Value::as_u64)
                                && let Some(e) = Entity::try_from_bits(bits)
                                && world.get_entity(e).is_ok()
                            {
                                entities.insert(e);
                            }
                        }
                        "set_property" | "add_component" | "remove_component" | "reparent" => {
                            if let Some(bits) = edit.get("entity").and_then(Value::as_u64)
                                && let Some(e) = Entity::try_from_bits(bits)
                                && world.get_entity(e).is_ok()
                            {
                                entities.insert(e);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        "scene.spawn" | "editor.spawn" => {
            if let Some(bits) = value.get("entity").and_then(Value::as_u64)
                && let Some(e) = Entity::try_from_bits(bits)
                && world.get_entity(e).is_ok()
            {
                entities.insert(e);
            }
        }
        "scene.set_property" | "editor.set_property" | "scene.add_component" | "editor.add_component" => {
            if let Some(bits) = params.get("entity").and_then(Value::as_u64)
                && let Some(e) = Entity::try_from_bits(bits)
                && world.get_entity(e).is_ok()
            {
                entities.insert(e);
            }
            if let Some(list) = params.get("entities").and_then(Value::as_array) {
                for bits in list.iter().filter_map(Value::as_u64) {
                    if let Some(e) = Entity::try_from_bits(bits)
                        && world.get_entity(e).is_ok()
                    {
                        entities.insert(e);
                    }
                }
            }
        }
        "editor.spawn_prefab" => {
            if let Some(bits) = value.get("entity").and_then(Value::as_u64)
                && let Some(e) = Entity::try_from_bits(bits)
                && world.get_entity(e).is_ok()
            {
                collect_subtree_into(world, e, &mut entities);
            }
            if let Some(p) = value
                .get("path")
                .or_else(|| params.get("path"))
                .and_then(Value::as_str)
            {
                paths.insert(normalize_asset_path(p));
            }
        }
        "editor.edit_asset" | "editor.edit_material" => {
            if let Some(p) = value
                .get("path")
                .or_else(|| params.get("path"))
                .and_then(Value::as_str)
            {
                paths.insert(normalize_asset_path(p));
            }
        }
        _ => {}
    }

    (
        entities.into_iter().collect(),
        had_despawn,
        paths.into_iter().collect(),
    )
}

fn collect_subtree_into(world: &World, root: Entity, out: &mut BTreeSet<Entity>) {
    let mut stack = vec![root];
    while let Some(entity) = stack.pop() {
        if !out.insert(entity) {
            continue;
        }
        if let Some(children) = world.get::<Children>(entity) {
            for child in children.iter() {
                stack.push(child);
            }
        }
    }
}

/// Every non-resource live entity in `world`, sorted by bits.
fn all_scene_entities(world: &mut World) -> Vec<Entity> {
    let mut query = world.query::<Entity>();
    let mut entities: Vec<Entity> = query
        .iter(world)
        .filter(|&e| world.get::<regia_ecs::ecs::resource::IsResource>(e).is_none())
        .collect();
    entities.sort_by_key(|e| e.to_bits());
    entities
}

/// Runs checks 1 (kinds lint), 2 (entity & asset references), and 3 (attached logic graphs)
/// over `touched` entities (plus despawn-referrer scanning when `had_despawn` is true, and
/// staged spawns in `overlay`).
fn run_live_scene_checks(
    world: &mut World,
    touched: &[Entity],
    had_despawn: bool,
    overlay: &StagedOverlay,
) -> Vec<CheckFinding> {
    let mut findings = Vec::new();
    let Some(app_registry) = world.get_resource::<AppTypeRegistry>().cloned() else {
        return findings;
    };
    let root = crate::req_path::project_root(world);
    let has_assets_dir = root.join("assets").is_dir();
    let kind_registry = crate::kinds::live_registry(world);
    let strictness_opt = project_strictness(&root);

    // Pre-collect all live scene entities once if a despawn occurred (so we find any entity
    // holding a reference to a despawned entity).
    let despawn_scan_entities: Vec<Entity> = if had_despawn {
        all_scene_entities(world)
            .into_iter()
            .filter(|e| !overlay.despawned.contains(e))
            .collect()
    } else {
        Vec::new()
    };

    let registry = app_registry.read();
    let mut meta_ids_cache: Option<BTreeSet<Guid>> = None;
    let mut logic_cache: BTreeMap<String, Vec<LogicFindingTemplate>> = BTreeMap::new();

    let scan_env = RefScanEnv {
        root: &root,
        has_assets_dir,
        overlay,
    };

    // 1 + 2 + 3 on touched live entities.
    let mut checked_refs: BTreeSet<Entity> = BTreeSet::new();
    for &entity in touched {
        if overlay.despawned.contains(&entity) || world.get_entity(entity).is_err() {
            continue;
        }
        checked_refs.insert(entity);
        check_kinds_on_live_entity(
            world,
            &registry,
            &kind_registry,
            strictness_opt,
            entity,
            overlay,
            &mut findings,
        );
        check_refs_on_live_entity(
            world,
            &registry,
            &scan_env,
            entity,
            &mut meta_ids_cache,
            &mut findings,
        );
        check_logic_on_live_entity(world, &root, entity, overlay, &mut logic_cache, &mut findings);
    }

    // 2 on all other live entities when a despawn occurred (catches dangling entity refs).
    if had_despawn {
        for entity in despawn_scan_entities {
            if checked_refs.contains(&entity) {
                continue;
            }
            check_entity_refs_only_on_live_entity(world, &registry, entity, overlay, &mut findings);
        }
    }

    // 1 + 2 + 3 on staged spawns (dry_run).
    for staged in &overlay.spawned {
        check_kinds_on_staged_spawn(
            &kind_registry,
            strictness_opt,
            world,
            overlay,
            staged,
            &mut findings,
        );
        check_refs_on_staged_spawn(
            world,
            &root,
            has_assets_dir,
            overlay,
            staged,
            &mut meta_ids_cache,
            &mut findings,
        );
        check_logic_on_staged_spawn(world, &root, staged, &mut logic_cache, &mut findings);
    }

    findings
}

// ---------------------------------------------------------------------------
// Check 1: Kinds lint on live world (no file round trip)
// ---------------------------------------------------------------------------

/// Reads `[kinds] strictness` from `Regia.toml`. Returns `None` when absent or unreadable.
fn project_strictness(dir: &Path) -> Option<Strictness> {
    let manifest = dir.join(regia_core::brand::MANIFEST_FILE);
    crate::confined_fs::read_to_string(manifest)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|t| {
            t.get("kinds")
                .and_then(|k| k.get("strictness"))
                .and_then(|s| s.as_str())
                .and_then(|s| s.parse().ok())
        })
}

fn map_kind_severity(severity: regia_scene::kind::lint::Severity) -> CheckSeverity {
    match severity {
        regia_scene::kind::lint::Severity::Note => CheckSeverity::Info,
        regia_scene::kind::lint::Severity::Warning => CheckSeverity::Warning,
        regia_scene::kind::lint::Severity::Error => CheckSeverity::Error,
    }
}

fn check_kinds_on_live_entity(
    world: &World,
    registry: &TypeRegistry,
    kind_registry: &KindRegistry,
    strictness_opt: Option<Strictness>,
    entity: Entity,
    overlay: &StagedOverlay,
    out: &mut Vec<CheckFinding>,
) {
    if strictness_opt == Some(Strictness::Off) {
        return;
    }
    let severity = match strictness_opt {
        Some(Strictness::Deny) => CheckSeverity::Error,
        _ => CheckSeverity::Warning,
    };

    // Collect effective component type paths for this entity.
    let mut available: Vec<String> = Vec::new();
    let entity_ref = world.entity(entity);
    for comp_id in entity_ref.archetype().components() {
        let Some(info) = world.components().get_info(*comp_id) else {
            continue;
        };
        if let Some(tid) = info.type_id()
            && overlay.removed.contains(&(entity, tid))
        {
            continue;
        }
        let type_path = info
            .type_id()
            .and_then(|tid| registry.get(tid))
            .map(|r| r.type_info().type_path().to_owned())
            .unwrap_or_else(|| info.name().to_string());
        available.push(type_path);
    }
    for ((e, _tid), comp) in &overlay.overridden {
        if *e == entity {
            available.push(comp.type_path.clone());
        }
    }
    available.sort();
    available.dedup();

    // Resolve kind: check staged KindTag override first, else live resolve_kind + staged code markers.
    let kind_tag_tid = TypeId::of::<KindTag>();
    let staged_tag = overlay
        .overridden
        .get(&(entity, kind_tag_tid))
        .and_then(|c| c.value.try_downcast_ref::<KindTag>())
        .map(|t| t.0.clone());
    let removed_tag = overlay.removed.contains(&(entity, kind_tag_tid));

    let (kind_name, conflicts) = if let Some(tag_name) = staged_tag {
        let mut marker_names = code_marker_names(kind_registry, &available);
        marker_names.retain(|n| n != &tag_name);
        (Some(tag_name), marker_names)
    } else if removed_tag {
        let mut marker_names = code_marker_names(kind_registry, &available);
        if marker_names.is_empty() {
            (None, Vec::new())
        } else {
            let primary = marker_names.remove(0);
            (Some(primary), marker_names)
        }
    } else if let Some(resolved) = resolve_kind(kind_registry, world, entity) {
        let mut extra = code_marker_names(kind_registry, &available);
        extra.retain(|n| n != &resolved.name && !resolved.conflicts.contains(n));
        let mut conflicts = resolved.conflicts;
        conflicts.extend(extra);
        (Some(resolved.name), conflicts)
    } else {
        let mut marker_names = code_marker_names(kind_registry, &available);
        if marker_names.is_empty() {
            (None, Vec::new())
        } else {
            let primary = marker_names.remove(0);
            (Some(primary), marker_names)
        }
    };

    let classification = classify(available.iter().map(|path| ComponentProbe {
        type_path: path.as_str(),
        sensor: false,
    }));
    let multi_family: Option<Vec<&'static str>> = classification
        .is_multi_family()
        .then(|| classification.families.iter().map(|f| f.name()).collect());

    let bits = Some(entity.to_bits());
    let has_ancestor = has_kinded_ancestor(world, kind_registry, entity, overlay);
    emit_kind_findings(
        &KindCheckInput {
            kind_registry,
            strictness_opt,
            severity,
            entity_bits: bits,
            kind_name: kind_name.as_deref(),
            conflicts: &conflicts,
            available: &available,
            multi_family: multi_family.as_deref(),
            has_kinded_ancestor: has_ancestor,
        },
        out,
    );
}

fn check_kinds_on_staged_spawn(
    kind_registry: &KindRegistry,
    strictness_opt: Option<Strictness>,
    world: &World,
    overlay: &StagedOverlay,
    staged: &StagedSpawn,
    out: &mut Vec<CheckFinding>,
) {
    if strictness_opt == Some(Strictness::Off) {
        return;
    }
    let severity = match strictness_opt {
        Some(Strictness::Deny) => CheckSeverity::Error,
        _ => CheckSeverity::Warning,
    };
    let mut available: Vec<String> = staged
        .components
        .iter()
        .map(|(_, c)| c.type_path.clone())
        .collect();
    available.sort();
    available.dedup();

    let tag_name = staged
        .components
        .iter()
        .find(|(tid, _)| *tid == TypeId::of::<KindTag>())
        .and_then(|(_, c)| c.value.try_downcast_ref::<KindTag>())
        .map(|t| t.0.clone());
    let mut markers = code_marker_names(kind_registry, &available);
    let (kind_name, conflicts) = if let Some(name) = tag_name {
        markers.retain(|m| m != &name);
        (Some(name), markers)
    } else if !markers.is_empty() {
        let primary = markers.remove(0);
        (Some(primary), markers)
    } else {
        (None, Vec::new())
    };
    let classification = classify(available.iter().map(|path| ComponentProbe {
        type_path: path.as_str(),
        sensor: false,
    }));
    let multi_family: Option<Vec<&'static str>> = classification
        .is_multi_family()
        .then(|| classification.families.iter().map(|f| f.name()).collect());
    let has_ancestor = staged
        .parent
        .is_some_and(|p| has_kinded_self_or_ancestor(world, kind_registry, p, overlay));

    emit_kind_findings(
        &KindCheckInput {
            kind_registry,
            strictness_opt,
            severity,
            entity_bits: None,
            kind_name: kind_name.as_deref(),
            conflicts: &conflicts,
            available: &available,
            multi_family: multi_family.as_deref(),
            has_kinded_ancestor: has_ancestor,
        },
        out,
    );
}

struct KindCheckInput<'a> {
    kind_registry: &'a KindRegistry,
    strictness_opt: Option<Strictness>,
    severity: CheckSeverity,
    entity_bits: Option<u64>,
    kind_name: Option<&'a str>,
    conflicts: &'a [String],
    available: &'a [String],
    multi_family: Option<&'a [&'static str]>,
    has_kinded_ancestor: bool,
}

fn emit_kind_findings(input: &KindCheckInput<'_>, out: &mut Vec<CheckFinding>) {
    let KindCheckInput {
        kind_registry,
        strictness_opt,
        severity,
        entity_bits,
        kind_name,
        conflicts,
        available,
        multi_family,
        has_kinded_ancestor,
    } = *input;
    if strictness_opt.is_some()
        && let Some(families) = multi_family
    {
        out.push(CheckFinding {
            code: "kind_two_roles".to_owned(),
            severity: CheckSeverity::Info,
            entity: entity_bits,
            path: None,
            text: format!("{TWO_ROLES_SUGGESTION} ({})", families.join(" + ")),
            hint: Some("split roles into child entities".to_owned()),
            source: "kinds_lint".to_owned(),
        });
    }

    match kind_name {
        Some(name) => {
            if !conflicts.is_empty() {
                out.push(CheckFinding {
                    code: "kind_conflict".to_owned(),
                    severity,
                    entity: entity_bits,
                    path: None,
                    text: format!(
                        "carries the markers of `{name}` and {}; an entity has one kind (`{name}` is used)",
                        conflicts.join(", ")
                    ),
                    hint: Some("keep one kind marker or KindTag on the entity".to_owned()),
                    source: "kinds_lint".to_owned(),
                });
            }
            match kind_registry.get(name) {
                None => out.push(CheckFinding {
                    code: "kind_unknown".to_owned(),
                    severity,
                    entity: entity_bits,
                    path: None,
                    text: format!("names kind `{name}`, which no .kind.ron or code kind declares"),
                    hint: Some("declare the kind or change KindTag to a registered kind".to_owned()),
                    source: "kinds_lint".to_owned(),
                }),
                Some(info) => {
                    let missing: Vec<&str> = info
                        .required
                        .iter()
                        .filter(|req| !component_present(available, req))
                        .map(String::as_str)
                        .collect();
                    if !missing.is_empty() {
                        out.push(CheckFinding {
                            code: "kind_required_missing".to_owned(),
                            severity,
                            entity: entity_bits,
                            path: None,
                            text: format!("kind `{name}` requires {}", missing.join(", ")),
                            hint: Some(format!("add {} with scene.add_component", missing.join(", "))),
                            source: "kinds_lint".to_owned(),
                        });
                    }
                }
            }
        }
        None if strictness_opt.is_some() && !has_kinded_ancestor => {
            let game_comp = has_game_component(
                available
                    .iter()
                    .map(String::as_str)
                    .filter(|p| !is_kind_tag_path(p) && !is_kind_marker_path(kind_registry, p)),
            );
            if game_comp || multi_family.is_some() {
                let why = if game_comp {
                    "carries game components"
                } else {
                    "has two roles"
                };
                out.push(CheckFinding {
                    code: "kind_missing".to_owned(),
                    severity,
                    entity: entity_bits,
                    path: None,
                    text: format!(
                        "{why} but has no kind; add a kind marker or a KindTag (or make it a kinded prefab)"
                    ),
                    hint: Some("add a KindTag or a registered kind marker".to_owned()),
                    source: "kinds_lint".to_owned(),
                });
            }
        }
        None => {}
    }
}

fn component_present(available: &[String], required: &str) -> bool {
    available.iter().any(|a| {
        a == required
            || a.rsplit("::").next().is_some_and(|short| short == required)
            || required.rsplit("::").next().is_some_and(|short| a == short)
    })
}

fn is_kind_tag_path(path: &str) -> bool {
    path == "KindTag" || path.ends_with("::KindTag")
}

fn is_kind_marker_path(kind_registry: &KindRegistry, path: &str) -> bool {
    kind_registry
        .kinds()
        .iter()
        .any(|k| k.source.marker() == Some(path))
}

fn code_marker_names(kind_registry: &KindRegistry, available: &[String]) -> Vec<String> {
    kind_registry
        .kinds()
        .iter()
        .filter_map(|k| {
            let marker = k.source.marker()?;
            available.iter().any(|a| a == marker).then(|| k.name.clone())
        })
        .collect()
}

fn has_kinded_ancestor(
    world: &World,
    kind_registry: &KindRegistry,
    entity: Entity,
    overlay: &StagedOverlay,
) -> bool {
    let mut parent = parent_of(world, entity, overlay);
    let mut seen = BTreeSet::new();
    while let Some(p) = parent {
        if !seen.insert(p) || overlay.despawned.contains(&p) || world.get_entity(p).is_err() {
            return false;
        }
        if resolve_kind(kind_registry, world, p).is_some() {
            return true;
        }
        parent = parent_of(world, p, overlay);
    }
    false
}

fn has_kinded_self_or_ancestor(
    world: &World,
    kind_registry: &KindRegistry,
    entity: Entity,
    overlay: &StagedOverlay,
) -> bool {
    if overlay.despawned.contains(&entity) || world.get_entity(entity).is_err() {
        return false;
    }
    if resolve_kind(kind_registry, world, entity).is_some() {
        return true;
    }
    has_kinded_ancestor(world, kind_registry, entity, overlay)
}

fn parent_of(world: &World, entity: Entity, overlay: &StagedOverlay) -> Option<Entity> {
    if let Some(overridden) = overlay.reparented.get(&entity) {
        return *overridden;
    }
    world.get::<ChildOf>(entity).map(ChildOf::parent)
}

// ---------------------------------------------------------------------------
// Check 2: Entity & asset references on the live world
// ---------------------------------------------------------------------------

/// Components whose fields are pure ECS hierarchy/transform/label data with no entity/asset refs.
fn skip_ref_component(short_name: &str) -> bool {
    matches!(
        short_name,
        "ChildOf"
            | "Children"
            | "Name"
            | "Transform"
            | "GlobalTransform"
            | "Visibility"
            | "InheritedVisibility"
            | "ViewVisibility"
            | "EntityGuid"
            | "KindTag"
    )
}

struct RefScanEnv<'a> {
    root: &'a Path,
    has_assets_dir: bool,
    overlay: &'a StagedOverlay,
}

struct RefWalkCtx<'a> {
    world: &'a World,
    root: &'a Path,
    has_assets_dir: bool,
    overlay: &'a StagedOverlay,
    holder_bits: Option<u64>,
    holder_label: &'a str,
    component: &'a str,
    entity_refs_only: bool,
}

fn check_refs_on_live_entity(
    world: &World,
    registry: &TypeRegistry,
    env: &RefScanEnv<'_>,
    entity: Entity,
    meta_ids_cache: &mut Option<BTreeSet<Guid>>,
    out: &mut Vec<CheckFinding>,
) {
    let RefScanEnv {
        root,
        has_assets_dir,
        overlay,
    } = *env;
    let holder_label = entity_label(world, entity);
    let entity_ref = world.entity(entity);
    let mut visited_tids = BTreeSet::new();

    for comp_id in entity_ref.archetype().components() {
        let Some(info) = world.components().get_info(*comp_id) else {
            continue;
        };
        let Some(tid) = info.type_id() else {
            continue;
        };
        if overlay.removed.contains(&(entity, tid)) {
            continue;
        }
        visited_tids.insert(tid);
        if let Some(staged) = overlay.overridden.get(&(entity, tid)) {
            if !skip_ref_component(&staged.short_name) {
                let ctx = RefWalkCtx {
                    world,
                    root,
                    has_assets_dir,
                    overlay,
                    holder_bits: Some(entity.to_bits()),
                    holder_label: &holder_label,
                    component: &staged.short_name,
                    entity_refs_only: false,
                };
                walk_component_refs(&ctx, staged.value.as_ref(), meta_ids_cache, out);
            }
            continue;
        }
        let Some(reg) = registry.get(tid) else {
            continue;
        };
        let short_name = reg.type_info().type_path_table().short_path();
        if skip_ref_component(short_name) {
            continue;
        }
        let Some(rc) = reg.data::<ReflectComponent>() else {
            continue;
        };
        let Some(val) = rc.reflect(entity_ref) else {
            continue;
        };
        let ctx = RefWalkCtx {
            world,
            root,
            has_assets_dir,
            overlay,
            holder_bits: Some(entity.to_bits()),
            holder_label: &holder_label,
            component: short_name,
            entity_refs_only: false,
        };
        walk_component_refs(&ctx, val.as_partial_reflect(), meta_ids_cache, out);
    }

    // Staged added components (not yet in the live archetype).
    for ((e, tid), staged) in &overlay.overridden {
        if *e == entity && !visited_tids.contains(tid) && !skip_ref_component(&staged.short_name) {
            let ctx = RefWalkCtx {
                world,
                root,
                has_assets_dir,
                overlay,
                holder_bits: Some(entity.to_bits()),
                holder_label: &holder_label,
                component: &staged.short_name,
                entity_refs_only: false,
            };
            walk_component_refs(&ctx, staged.value.as_ref(), meta_ids_cache, out);
        }
    }
}

/// Fast entity-reference-only scan used across non-touched live entities after a despawn.
fn check_entity_refs_only_on_live_entity(
    world: &World,
    registry: &TypeRegistry,
    entity: Entity,
    overlay: &StagedOverlay,
    out: &mut Vec<CheckFinding>,
) {
    let holder_label = entity_label(world, entity);
    let entity_ref = world.entity(entity);
    let mut dummy_cache = None;
    for comp_id in entity_ref.archetype().components() {
        let Some(info) = world.components().get_info(*comp_id) else {
            continue;
        };
        let Some(tid) = info.type_id() else {
            continue;
        };
        if overlay.removed.contains(&(entity, tid)) {
            continue;
        }
        if let Some(staged) = overlay.overridden.get(&(entity, tid)) {
            if !skip_ref_component(&staged.short_name) {
                let ctx = RefWalkCtx {
                    world,
                    root: Path::new(""),
                    has_assets_dir: false,
                    overlay,
                    holder_bits: Some(entity.to_bits()),
                    holder_label: &holder_label,
                    component: &staged.short_name,
                    entity_refs_only: true,
                };
                walk_component_refs(&ctx, staged.value.as_ref(), &mut dummy_cache, out);
            }
            continue;
        }
        let Some(reg) = registry.get(tid) else {
            continue;
        };
        let short_name = reg.type_info().type_path_table().short_path();
        if skip_ref_component(short_name) {
            continue;
        }
        let Some(rc) = reg.data::<ReflectComponent>() else {
            continue;
        };
        let Some(val) = rc.reflect(entity_ref) else {
            continue;
        };
        let ctx = RefWalkCtx {
            world,
            root: Path::new(""),
            has_assets_dir: false,
            overlay,
            holder_bits: Some(entity.to_bits()),
            holder_label: &holder_label,
            component: short_name,
            entity_refs_only: true,
        };
        walk_component_refs(&ctx, val.as_partial_reflect(), &mut dummy_cache, out);
    }
}

fn check_refs_on_staged_spawn(
    world: &World,
    root: &Path,
    has_assets_dir: bool,
    overlay: &StagedOverlay,
    staged: &StagedSpawn,
    meta_ids_cache: &mut Option<BTreeSet<Guid>>,
    out: &mut Vec<CheckFinding>,
) {
    let holder_label = staged
        .name
        .as_deref()
        .map_or_else(|| "the spawned entity".to_owned(), |n| format!("`{n}`"));
    for (_, comp) in &staged.components {
        if skip_ref_component(&comp.short_name) {
            continue;
        }
        let ctx = RefWalkCtx {
            world,
            root,
            has_assets_dir,
            overlay,
            holder_bits: None,
            holder_label: &holder_label,
            component: &comp.short_name,
            entity_refs_only: false,
        };
        walk_component_refs(&ctx, comp.value.as_ref(), meta_ids_cache, out);
    }
}

fn walk_component_refs(
    ctx: &RefWalkCtx<'_>,
    value: &dyn PartialReflect,
    meta_ids_cache: &mut Option<BTreeSet<Guid>>,
    out: &mut Vec<CheckFinding>,
) {
    let mut path_buf = String::new();
    walk_reflect_value(ctx, &mut path_buf, value, false, meta_ids_cache, out);
}

fn walk_reflect_value(
    ctx: &RefWalkCtx<'_>,
    field_path: &mut String,
    value: &dyn PartialReflect,
    has_asset_filter: bool,
    meta_ids_cache: &mut Option<BTreeSet<Guid>>,
    out: &mut Vec<CheckFinding>,
) {
    // 1. Live Entity reference check.
    if let Some(&target) = value.try_downcast_ref::<Entity>() {
        if target != Entity::PLACEHOLDER && !is_entity_alive(ctx.world, target, ctx.overlay) {
            let qualified = qualified_field(ctx.component, field_path);
            out.push(CheckFinding {
                code: MISSING_REFERENCE_CODE.to_owned(),
                severity: CheckSeverity::Error,
                entity: ctx.holder_bits,
                path: None,
                text: format!(
                    "{qualified} names entity {}, which no longer exists",
                    target.to_bits()
                ),
                hint: Some(format!("set {qualified} or despawn {}", ctx.holder_label)),
                source: "missing_references".to_owned(),
            });
        }
        return;
    }

    if !ctx.entity_refs_only {
        // 2. AssetId reference check (covers AssetId and AssetRef<T>'s inner AssetId).
        if let Some(&id) = value.try_downcast_ref::<AssetId>() {
            if !id.0.is_nil()
                && !asset_id_resolves(ctx.world, ctx.root, ctx.has_assets_dir, id, meta_ids_cache)
            {
                let qualified = qualified_field(ctx.component, field_path);
                let ref_str = format!("asset:{}", id.0);
                out.push(CheckFinding {
                    code: MISSING_REFERENCE_CODE.to_owned(),
                    severity: CheckSeverity::Error,
                    entity: ctx.holder_bits,
                    path: Some(ref_str),
                    text: format!("{qualified} names asset {}, which does not resolve", id.0),
                    hint: Some(format!("retarget {qualified} to a valid project asset")),
                    source: "missing_references".to_owned(),
                });
            }
            return;
        }

        // 3. String asset path reference check.
        if let Some(text) = value.try_downcast_ref::<String>() {
            check_string_asset_ref(ctx, field_path, text, has_asset_filter, meta_ids_cache, out);
            return;
        }
    }

    // Recurse into compound reflected values.
    match value.reflect_ref() {
        ReflectRef::Struct(s) => {
            let struct_info = value.get_represented_type_info().and_then(|ti| match ti {
                TypeInfo::Struct(si) => Some(si),
                _ => None,
            });
            for i in 0..s.field_len() {
                let Some(field) = s.field_at(i) else {
                    continue;
                };
                let name = s.name_at(i).unwrap_or("");
                if matches!(name, "guid" | "parent" | "name") {
                    continue;
                }
                let field_has_filter = struct_info
                    .and_then(|si| si.field(name))
                    .is_some_and(|fi| fi.custom_attributes().contains::<AssetFilter>());
                let prev_len = field_path.len();
                if !field_path.is_empty() {
                    field_path.push('.');
                }
                field_path.push_str(name);
                walk_reflect_value(ctx, field_path, field, field_has_filter, meta_ids_cache, out);
                field_path.truncate(prev_len);
            }
        }
        ReflectRef::TupleStruct(ts) => {
            for i in 0..ts.field_len() {
                let Some(field) = ts.field(i) else {
                    continue;
                };
                let prev_len = field_path.len();
                if ts.field_len() > 1 {
                    if !field_path.is_empty() {
                        field_path.push('.');
                    }
                    field_path.push_str(&i.to_string());
                }
                walk_reflect_value(ctx, field_path, field, has_asset_filter, meta_ids_cache, out);
                field_path.truncate(prev_len);
            }
        }
        ReflectRef::Tuple(t) => {
            for i in 0..t.field_len() {
                let Some(field) = t.field(i) else {
                    continue;
                };
                let prev_len = field_path.len();
                if !field_path.is_empty() {
                    field_path.push('.');
                }
                field_path.push_str(&i.to_string());
                walk_reflect_value(ctx, field_path, field, has_asset_filter, meta_ids_cache, out);
                field_path.truncate(prev_len);
            }
        }
        ReflectRef::List(list) => {
            for i in 0..list.len() {
                let Some(item) = list.get(i) else {
                    continue;
                };
                let prev_len = field_path.len();
                field_path.push('[');
                field_path.push_str(&i.to_string());
                field_path.push(']');
                walk_reflect_value(ctx, field_path, item, has_asset_filter, meta_ids_cache, out);
                field_path.truncate(prev_len);
            }
        }
        ReflectRef::Array(arr) => {
            for i in 0..arr.len() {
                let Some(item) = arr.get(i) else {
                    continue;
                };
                let prev_len = field_path.len();
                field_path.push('[');
                field_path.push_str(&i.to_string());
                field_path.push(']');
                walk_reflect_value(ctx, field_path, item, has_asset_filter, meta_ids_cache, out);
                field_path.truncate(prev_len);
            }
        }
        ReflectRef::Enum(e) => {
            let is_option = e.variant_name() == "Some" && e.field_len() == 1;
            for i in 0..e.field_len() {
                let Some(field) = e.field_at(i) else {
                    continue;
                };
                let prev_len = field_path.len();
                if !is_option {
                    if let Some(name) = e.name_at(i) {
                        if !field_path.is_empty() {
                            field_path.push('.');
                        }
                        field_path.push_str(name);
                    } else if e.field_len() > 1 {
                        if !field_path.is_empty() {
                            field_path.push('.');
                        }
                        field_path.push_str(&i.to_string());
                    }
                }
                walk_reflect_value(ctx, field_path, field, has_asset_filter, meta_ids_cache, out);
                field_path.truncate(prev_len);
            }
        }
        ReflectRef::Map(map) => {
            for (_k, v) in map.iter() {
                walk_reflect_value(ctx, field_path, v, has_asset_filter, meta_ids_cache, out);
            }
        }
        ReflectRef::Set(set) => {
            for item in set.iter() {
                walk_reflect_value(ctx, field_path, item, has_asset_filter, meta_ids_cache, out);
            }
        }
        ReflectRef::Opaque(_) => {}
    }
}

fn check_string_asset_ref(
    ctx: &RefWalkCtx<'_>,
    field_path: &str,
    text: &str,
    has_asset_filter: bool,
    meta_ids_cache: &mut Option<BTreeSet<Guid>>,
    out: &mut Vec<CheckFinding>,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return;
    }
    if let Some(id_str) = trimmed.strip_prefix("asset:") {
        if let Ok(guid) = id_str.trim().parse::<Guid>()
            && !guid.is_nil()
            && !asset_id_resolves(
                ctx.world,
                ctx.root,
                ctx.has_assets_dir,
                AssetId(guid),
                meta_ids_cache,
            )
        {
            let qualified = qualified_field(ctx.component, field_path);
            out.push(CheckFinding {
                code: MISSING_REFERENCE_CODE.to_owned(),
                severity: CheckSeverity::Error,
                entity: ctx.holder_bits,
                path: Some(format!("asset:{guid}")),
                text: format!("{qualified} names asset {guid}, which does not resolve"),
                hint: Some(format!("retarget {qualified} to a valid project asset")),
                source: "missing_references".to_owned(),
            });
        }
        return;
    }

    if !ctx.has_assets_dir {
        return;
    }
    let looks_like_asset = has_asset_filter || is_asset_path_candidate(trimmed);
    if !looks_like_asset {
        return;
    }
    if trimmed.starts_with('/') || trimmed.contains(['\\', '*', '?', '\n', '\r', '\t']) {
        return;
    }
    let normalized = normalize_asset_path(trimmed);
    let stripped = normalized.strip_prefix("assets/").unwrap_or(&normalized);
    if regia_core::project_path::check_relative(stripped).is_err() {
        return;
    }
    let exists_on_disk = ctx.root.join(&normalized).exists()
        || ctx.root.join(trimmed).exists()
        || ctx.root.join("assets").join(trimmed).exists();
    let exists_in_server = ctx.world.get_resource::<AssetServer>().is_some_and(|server| {
        server.id_for_path(&normalized).is_some()
            || server.id_for_path(stripped).is_some()
            || server.id_for_path(trimmed).is_some()
    });
    if !exists_on_disk && !exists_in_server {
        let qualified = qualified_field(ctx.component, field_path);
        out.push(CheckFinding {
            code: MISSING_REFERENCE_CODE.to_owned(),
            severity: CheckSeverity::Error,
            entity: ctx.holder_bits,
            path: Some(normalized.clone()),
            text: format!("{qualified} references `{normalized}`, which does not exist"),
            hint: Some(format!("create `{normalized}` or update {qualified}")),
            source: "missing_references".to_owned(),
        });
    }
}

fn is_entity_alive(world: &World, entity: Entity, overlay: &StagedOverlay) -> bool {
    !overlay.despawned.contains(&entity) && world.get_entity(entity).is_ok()
}

fn asset_id_resolves(
    world: &World,
    root: &Path,
    has_assets_dir: bool,
    id: AssetId,
    meta_ids_cache: &mut Option<BTreeSet<Guid>>,
) -> bool {
    let mut checked_any_source = false;
    if let Some(server) = world.get_resource::<AssetServer>() {
        checked_any_source = true;
        if server.path_for_id(id).is_some() || server.state(id) != regia_asset::LoadState::NotLoaded {
            return true;
        }
    }
    if has_assets_dir {
        checked_any_source = true;
        let ids = meta_ids_cache.get_or_insert_with(|| scan_project_asset_ids(root));
        if ids.contains(&id.0) {
            return true;
        }
    }
    // If neither an AssetServer nor a project assets/ folder exists (e.g. minimal ECS test),
    // treat unresolved ids as unresolved only when an AssetServer or project folder is present.
    !checked_any_source
}

fn scan_project_asset_ids(root: &Path) -> BTreeSet<Guid> {
    let mut ids = BTreeSet::new();
    let mut stack = vec![root.join("assets")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file()
                && name.ends_with(".meta")
                && let Ok(bytes) = crate::confined_fs::read(entry.path())
                && let Ok(meta) = MetaSidecar::from_ron(&bytes)
            {
                ids.insert(meta.id.0);
            }
        }
    }
    ids
}

fn is_asset_path_candidate(text: &str) -> bool {
    if text.contains(':') {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.ends_with(".ron")
        || lower.ends_with(".glb")
        || lower.ends_with(".gltf")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".ktx2")
        || lower.ends_with(".wav")
        || lower.ends_with(".ogg")
        || lower.ends_with(".flac")
        || lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".wgsl")
}

fn normalize_asset_path(raw: &str) -> String {
    let clean = raw.trim().replace('\\', "/");
    if clean.starts_with("assets/") {
        clean
    } else {
        format!("assets/{clean}")
    }
}

fn qualified_field(component: &str, field_path: &str) -> String {
    if field_path.is_empty() {
        component.to_owned()
    } else {
        format!("{component}.{field_path}")
    }
}

fn entity_label(world: &World, entity: Entity) -> String {
    crate::scene::entity_name(world, entity)
        .filter(|n| !n.is_empty())
        .map_or_else(|| format!("entity {}", entity.to_bits()), |n| format!("`{n}`"))
}

/// Collects project-relative asset paths referenced by `entities` for `scene.check { scope: "level" }`.
fn collect_world_asset_paths(world: &World, entities: &[Entity]) -> Vec<String> {
    let mut paths = Vec::new();
    for &entity in entities {
        if let Some(logic_ref) = world.get::<LogicGraphRef>(entity)
            && !logic_ref.graph.is_empty()
        {
            paths.push(normalize_asset_path(&logic_ref.graph));
        }
    }
    paths
}

// ---------------------------------------------------------------------------
// Check 3: Logic graphs attached to touched entities (`editor.logic_validate` rules)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct LogicFindingTemplate {
    code: String,
    severity: CheckSeverity,
    text: String,
    hint: Option<String>,
}

fn check_logic_on_live_entity(
    world: &World,
    root: &Path,
    entity: Entity,
    overlay: &StagedOverlay,
    cache: &mut BTreeMap<String, Vec<LogicFindingTemplate>>,
    out: &mut Vec<CheckFinding>,
) {
    let tid = TypeId::of::<LogicGraphRef>();
    if overlay.removed.contains(&(entity, tid)) {
        return;
    }
    let graph_path = if let Some(staged) = overlay.overridden.get(&(entity, tid)) {
        staged
            .value
            .try_downcast_ref::<LogicGraphRef>()
            .map(|r| r.graph.clone())
    } else {
        world.get::<LogicGraphRef>(entity).map(|r| r.graph.clone())
    };
    let Some(graph_path) = graph_path.filter(|p| !p.trim().is_empty()) else {
        return;
    };
    validate_logic_path_for_entity(world, root, Some(entity.to_bits()), &graph_path, cache, out);
}

fn check_logic_on_staged_spawn(
    world: &World,
    root: &Path,
    staged: &StagedSpawn,
    cache: &mut BTreeMap<String, Vec<LogicFindingTemplate>>,
    out: &mut Vec<CheckFinding>,
) {
    let tid = TypeId::of::<LogicGraphRef>();
    let Some((_, comp)) = staged.components.iter().find(|(t, _)| *t == tid) else {
        return;
    };
    let Some(graph_ref) = comp.value.try_downcast_ref::<LogicGraphRef>() else {
        return;
    };
    if graph_ref.graph.trim().is_empty() {
        return;
    }
    validate_logic_path_for_entity(world, root, None, &graph_ref.graph, cache, out);
}

fn check_logic_paths(world: &World, paths: &[String]) -> Vec<CheckFinding> {
    let root = crate::req_path::project_root(world);
    let mut cache = BTreeMap::new();
    let mut out = Vec::new();
    for path in paths {
        if path.to_ascii_lowercase().ends_with(".logic.ron") {
            validate_logic_path_for_entity(world, &root, None, path, &mut cache, &mut out);
        }
    }
    out
}

fn validate_logic_path_for_entity(
    world: &World,
    root: &Path,
    entity_bits: Option<u64>,
    raw_path: &str,
    cache: &mut BTreeMap<String, Vec<LogicFindingTemplate>>,
    out: &mut Vec<CheckFinding>,
) {
    let rel = normalize_asset_path(raw_path);
    let templates = cache
        .entry(rel.clone())
        .or_insert_with(|| evaluate_logic_file(world, root, raw_path, &rel));
    for tpl in templates.iter() {
        out.push(CheckFinding {
            code: tpl.code.clone(),
            severity: tpl.severity,
            entity: entity_bits,
            path: Some(rel.clone()),
            text: tpl.text.clone(),
            hint: tpl.hint.clone(),
            source: "logic_validate".to_owned(),
        });
    }
}

fn evaluate_logic_file(
    world: &World,
    root: &Path,
    raw_path: &str,
    normalized: &str,
) -> Vec<LogicFindingTemplate> {
    let full = resolve_project_file(root, raw_path, normalized);
    let Some(full) = full else {
        // Missing file is already reported by Check 2 (`missing_reference`).
        return Vec::new();
    };
    let Ok(text) = crate::req_path::read_text_capped(&full, crate::req_path::MAX_READ_BYTES) else {
        return Vec::new();
    };
    match LogicGraphDoc::from_ron(&text, &Default::default()) {
        Ok(doc) => {
            let issues = match world.get_resource::<WriteCheckHook>() {
                Some(hook) => (hook.validate_logic)(world, &doc),
                None => logic_edit::validate(&doc, world.get_resource::<BtTaskRegistry>()),
            };
            issues
                .into_iter()
                .map(|issue| LogicFindingTemplate {
                    code: issue.code.to_owned(),
                    severity: match issue.severity {
                        LogicSeverity::Error => CheckSeverity::Error,
                        LogicSeverity::Warning => CheckSeverity::Warning,
                    },
                    text: issue.message,
                    hint: issue.node.map(|n| format!("inspect node {n} in `{normalized}`")),
                })
                .collect()
        }
        Err(err) => vec![LogicFindingTemplate {
            code: err.reason().to_owned(),
            severity: CheckSeverity::Error,
            text: format!("`{normalized}` is not a valid logic graph: {err}"),
            hint: Some(format!("fix syntax or version in `{normalized}`")),
        }],
    }
}

/// The project file a path names: under the read rule of `regia_core::project_path`, since a request
/// chose the path or the component that holds it.
fn resolve_project_file(root: &Path, raw_path: &str, normalized: &str) -> Option<PathBuf> {
    let under_assets = format!("assets/{raw_path}");
    [normalized, raw_path, &under_assets]
        .into_iter()
        .filter_map(|rel| regia_core::project_path::resolve_read(root, rel).ok())
        .find(|p| p.is_file())
}

// ---------------------------------------------------------------------------
// Parameter helpers
// ---------------------------------------------------------------------------

fn parse_entity_list(value: Option<&Value>) -> Result<Option<Vec<u64>>, RpcError> {
    let Some(val) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let arr = val
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("`entities` must be an array of entity ids"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let bits = item
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("every item in `entities` must be an entity id"))?;
        out.push(bits);
    }
    Ok(Some(out))
}

/// The `paths` of a request, each inside the project (`path_outside_project` otherwise), as
/// `assets/...` paths.
fn parse_path_list(root: &Path, value: Option<&Value>) -> Result<Option<Vec<String>>, RpcError> {
    let Some(val) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let arr = val
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("`paths` must be an array of strings"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("every item in `paths` must be a string"))?;
        // As given first: normalizing hides that a path was absolute.
        crate::req_path::project_path_in(root, "paths", s.trim())?;
        let normalized = normalize_asset_path(s);
        crate::req_path::project_path_in(root, "paths", &normalized)?;
        out.push(normalized);
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ecs::reflect::AppTypeRegistry;

    #[derive(Component, Reflect, Clone, Debug, PartialEq)]
    #[reflect(Component)]
    struct Door {
        key_item: Entity,
    }

    #[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
    #[reflect(Component, Default)]
    struct PropAsset {
        #[reflect(@AssetFilter("*.material.ron"))]
        material: String,
    }

    #[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
    #[reflect(Component, Default)]
    struct Health {
        hp: u32,
    }

    fn test_world() -> World {
        let mut world = World::new();
        let registry = AppTypeRegistry::default();
        {
            let mut r = registry.write();
            r.register::<Name>();
            r.register::<Door>();
            r.register::<PropAsset>();
            r.register::<Health>();
            r.register::<KindTag>();
            r.register::<LogicGraphRef>();
        }
        world.insert_resource(registry);
        world
    }

    #[test]
    fn unit_kinds_check_reports_unknown_and_missing_required_on_live_world() {
        let mut world = test_world();
        let mut kinds = KindRegistry::default();
        kinds.register_data(regia_scene::kind::KindInfo {
            name: "Enemy".to_owned(),
            icon: "enemy".to_owned(),
            color: [200, 40, 40],
            description: "An enemy".to_owned(),
            category: None,
            required: vec!["Health".to_owned()],
            source: regia_scene::kind::KindSource::Data {
                path: "assets/kinds/enemy.kind.ron".to_owned(),
                marker: None,
            },
        });
        world.insert_resource(kinds);

        let clean = world
            .spawn((
                Name::new("CleanEnemy"),
                KindTag("Enemy".into()),
                Health { hp: 10 },
            ))
            .id();
        let clean_report = check_changed_sync(&mut world, &[clean.to_bits()], &[]);
        assert!(clean_report.findings.is_empty(), "{clean_report:#?}");

        let bad_unknown = world
            .spawn((Name::new("Ghost"), KindTag("BogusKind".into())))
            .id();
        let bad_missing = world
            .spawn((Name::new("WeakEnemy"), KindTag("Enemy".into())))
            .id();
        let report = check_changed_sync(&mut world, &[bad_unknown.to_bits(), bad_missing.to_bits()], &[]);
        let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
        assert!(codes.contains(&"kind_unknown"), "{report:#?}");
        assert!(codes.contains(&"kind_required_missing"), "{report:#?}");
    }

    #[test]
    fn unit_references_check_catches_despawned_entity_and_missing_asset() {
        let dir = regia_test_utils::unique_temp_dir("write-check-refs");
        std::fs::create_dir_all(dir.join("assets/materials")).expect("mkdir");
        std::fs::write(dir.join("assets/materials/ok.material.ron"), "()").expect("write");

        let mut world = test_world();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.clone()),
        });

        let key = world.spawn(Name::new("Key")).id();
        let door = world
            .spawn((
                Name::new("Door"),
                Door { key_item: key },
                PropAsset {
                    material: "assets/materials/ok.material.ron".into(),
                },
            ))
            .id();

        let clean = check_changed_sync(&mut world, &[door.to_bits()], &[]);
        assert!(clean.findings.is_empty(), "{clean:#?}");

        // Despawn key -> Door.key_item is now broken.
        world.despawn(key);
        let broken_ent = check_changed_sync(&mut world, &[door.to_bits()], &[]);
        assert_eq!(broken_ent.errors, 1, "{broken_ent:#?}");
        assert_eq!(broken_ent.findings[0].code, MISSING_REFERENCE_CODE);
        assert_eq!(broken_ent.findings[0].entity, Some(door.to_bits()));
        assert!(broken_ent.findings[0].text.contains("Door.key_item"));

        // Point PropAsset to a missing material.
        world.entity_mut(door).insert(PropAsset {
            material: "assets/materials/gone.material.ron".into(),
        });
        let broken_both = check_changed_sync(&mut world, &[door.to_bits()], &[]);
        assert_eq!(broken_both.errors, 2, "{broken_both:#?}");
        assert!(
            broken_both
                .findings
                .iter()
                .any(|f| f.path.as_deref() == Some("assets/materials/gone.material.ron")),
            "{broken_both:#?}"
        );
    }

    #[test]
    fn unit_logic_graph_check_catches_invalid_attached_graph_and_passes_clean() {
        let dir = regia_test_utils::unique_temp_dir("write-check-logic");
        std::fs::create_dir_all(dir.join("assets/logic")).expect("mkdir");

        // Clean valid graph: minimal valid v1 .logic.ron.
        let clean_doc = LogicGraphDoc::new();
        let clean_ron = clean_doc.to_ron().expect("serialize clean logic");
        std::fs::write(dir.join("assets/logic/clean.logic.ron"), clean_ron).expect("write");

        // Broken graph: invalid RON syntax.
        std::fs::write(
            dir.join("assets/logic/broken.logic.ron"),
            "(format_version: 1, bad",
        )
        .expect("write");

        let mut world = test_world();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.clone()),
        });

        let clean_e = world
            .spawn((
                Name::new("CleanLogic"),
                LogicGraphRef {
                    graph: "assets/logic/clean.logic.ron".into(),
                    ..Default::default()
                },
            ))
            .id();
        let clean_rep = check_changed_sync(&mut world, &[clean_e.to_bits()], &[]);
        assert!(clean_rep.findings.is_empty(), "{clean_rep:#?}");

        let bad_e = world
            .spawn((
                Name::new("BadLogic"),
                LogicGraphRef {
                    graph: "assets/logic/broken.logic.ron".into(),
                    ..Default::default()
                },
            ))
            .id();
        let bad_rep = check_changed_sync(&mut world, &[bad_e.to_bits()], &[]);
        assert_eq!(bad_rep.errors, 1, "{bad_rep:#?}");
        assert_eq!(bad_rep.findings[0].entity, Some(bad_e.to_bits()));
        assert_eq!(
            bad_rep.findings[0].path.as_deref(),
            Some("assets/logic/broken.logic.ron")
        );
    }

    /// `paths` and a component's graph path come from a request: neither reads outside the project,
    /// by an absolute path, `..` or a link, and neither waits on a pipe.
    #[cfg(unix)]
    #[test]
    fn a_logic_path_outside_the_project_is_never_read() {
        let base = regia_test_utils::unique_temp_dir("write-check-outside");
        let project = base.join("project");
        std::fs::create_dir_all(project.join("assets/logic")).expect("project");
        std::fs::create_dir_all(base.join("outside")).expect("outside");
        let secret = base.join("outside/secret.logic.ron");
        std::fs::write(&secret, "( not a graph").expect("write");
        std::os::unix::fs::symlink(base.join("outside"), project.join("assets/away")).expect("link");
        let mut world = test_world();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(project.clone()),
        });
        let absolute = secret.to_string_lossy().into_owned();
        for path in [
            absolute.as_str(),
            "../outside/secret.logic.ron",
            "assets/away/secret.logic.ron",
        ] {
            let error = scene_check(&mut world, &json!({ "paths": [path] })).expect_err(path);
            assert_eq!(
                error.data.expect("data")["reason"],
                "path_outside_project",
                "{path}"
            );
            let holder = world
                .spawn(LogicGraphRef {
                    graph: path.into(),
                    ..Default::default()
                })
                .id();
            let report = check_changed_sync(&mut world, &[holder.to_bits()], &[]);
            assert!(
                report.findings.iter().all(|f| f.source != "logic_validate"),
                "{path}: {report:#?}"
            );
        }
        let findings = crate::req_path::pipes::answers(move || {
            crate::req_path::pipes::pipe(&project.join("assets/logic/pipe.logic.ron"));
            scene_check(&mut world, &json!({ "paths": ["logic/pipe.logic.ron"] })).is_ok()
        });
        assert!(findings.is_some(), "a pipe must not hold the call");
        let _ = std::fs::remove_dir_all(&base);
    }
}
