// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask agent-bench`: the agent benchmark of `docs/specs/23-agent-native.md` § 8.
//!
//! The set is `bench/agent_tasks/<id>.toml` (format in `docs/formats/agent-task.md`): a prompt for a
//! model, the headless target to start, the setup calls that build the starting world, and
//! machine-checkable `[[check]]` rows. Next to each task sits `<id>.oracle.jsonl`, the scripted
//! reference calls that solve it.
//!
//! Ways to run it:
//!
//! - `--oracle`: for every task, start its target, apply the setup, play the oracle, evaluate every
//!   check. `--empty` plays no oracle instead: every task must then FAIL, which proves the checks can
//!   fail.
//! - `--serve <task>`: start the target, apply the setup, record the baselines and wait. An outside
//!   MCP client (a model run, `regia mcp --project <dir> --attach`) drives it.
//! - `--check-only --attach <project dir | ws url>`: evaluate the checks against the engine the
//!   client has just driven. `--calls <n>` records the protocol calls the client made; over the
//!   task's budget fails the task.
//! - `--score <dir>`: merge the `--check-only` reports of a model run (one file per task) into one
//!   report over the whole set and judge it against [`PASS_BAR`]. A task with no report fails.
//!   The bar is the single-feature rate. Capstones are a separate line (ADR-16402).
//! - `--trend`: one row per record in `bench/agent_scores/`, and a flag when the single-feature
//!   rate drops between two records that share a model and a tool list.
//!
//! This file holds the format, the predicates, the oracle player and the report. The headless
//! targets are in [`targets`]. Pixel-region checks, cost and the trend reader are in [`v2`].

pub mod targets;
pub mod v2;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Args as ClapArgs;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The task format version (`docs/formats/agent-task.md`). v1 files still parse. A file that sets
/// `kind`, `time_budget_s` or a `pixel_region` check uses version 2.
pub const TASK_FORMAT_VERSION: u32 = 2;

/// The version of the `--json` report shape. New reports write 2. A v1 score record still reads.
pub const REPORT_FORMAT_VERSION: u32 = 2;

/// The number of tasks the set holds (spec 23 § 8).
pub const TASK_COUNT: usize = 25;

/// The share of the set a model run must pass with no human help (spec 23 § 8).
pub const PASS_BAR: f64 = 0.8;

/// A protocol call: the unit of setup, oracle and checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    /// The protocol method, e.g. `scene.spawn`.
    pub method: String,
    /// The parameters (`null` when the method takes none).
    #[serde(default)]
    pub params: Value,
    /// Names bound to values of the result (`name = "/json/pointer"`), usable as `"$name"` in later calls.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub save: BTreeMap<String, String>,
}

/// What the task starts from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    /// The headless target (see [`targets::TARGETS`]): which plugins the app has.
    pub target: String,
    /// Calls that build the starting world, before the model (or the oracle) starts.
    #[serde(default, rename = "call")]
    pub calls: Vec<Call>,
}

/// One success criterion: a protocol query and a predicate on a part of its result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    /// A short name for the report.
    pub name: String,
    /// The query method; read-only.
    pub method: String,
    /// The query parameters. A string that is exactly `$name` is replaced by the value the setup saved
    /// under that name (an entity id, say).
    #[serde(default)]
    pub params: Value,
    /// A JSON pointer into the result (`""` is the whole result).
    #[serde(default)]
    pub pointer: String,
    /// What the value at the pointer has to satisfy.
    pub expect: Predicate,
}

/// What a check requires of the value at its pointer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Predicate {
    /// The value equals `value` (numbers compare as numbers).
    Equals {
        /// The expected value.
        value: Value,
    },
    /// The value differs from `value`.
    NotEquals {
        /// The value it must not be.
        value: Value,
    },
    /// The array (or object, or string) has between `min` and `max` items.
    CountRange {
        /// Smallest count.
        min: u64,
        /// Largest count.
        max: u64,
    },
    /// The number is within `[min, max]`.
    NumberRange {
        /// Smallest value.
        min: f64,
        /// Largest value.
        max: f64,
    },
    /// The `[x, y, z]` position is within `max` meters of `point`.
    WithinDistance {
        /// The reference position.
        point: [f64; 3],
        /// The largest distance in meters.
        max: f64,
    },
    /// The pointer resolves to something (not `null`).
    Exists,
    /// The pointer resolves to nothing (or `null`).
    Absent,
    /// The string contains `text`, or the array has an item equal to the string `text`.
    Contains {
        /// The text to find.
        text: String,
    },
    /// The value (a screenshot's `png_base64`, or anything else) differs from what it was when the
    /// setup finished.
    ImageDiffers,
    /// At least `min_fraction` of the pixels inside `region` differ from `background` by more than
    /// `tolerance` on some channel. The value is a base64 PNG string or an object with `png_base64`.
    PixelRegion {
        /// The rectangle, as fractions of the frame or as pixels.
        region: v2::PixelRect,
        /// Background color, one byte per channel.
        background: [u8; 3],
        /// A channel may differ by at most this and still count as the background.
        tolerance: u8,
        /// The smallest fraction of differing pixels that passes.
        min_fraction: f64,
    },
}

/// A benchmark task (`bench/agent_tasks/<id>.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    /// Must be [`TASK_FORMAT_VERSION`].
    pub format_version: u32,
    /// Lowercase ascii, digits and `-`; the file stem.
    pub id: String,
    /// One line for the report.
    pub title: String,
    /// The natural-language request given to the model.
    pub prompt: String,
    /// The areas it exercises (scene, terrain, materials, lighting, ui, audio, nav, physics,
    /// sequencer, scripting).
    pub features: Vec<String>,
    /// The engine crates whose features it needs.
    pub crates: Vec<String>,
    /// The most protocol calls a model may use; the oracle fits it.
    pub call_budget: u32,
    /// `feature` (a single-feature task; the default) or `capstone`.
    #[serde(default = "default_kind", skip_serializing_if = "is_feature_kind")]
    pub kind: String,
    /// Soft wall-time budget in seconds. Going over it is listed and does not fail the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_budget_s: Option<u32>,
    /// The starting world.
    pub setup: Setup,
    /// The success criteria; all must hold.
    #[serde(rename = "check")]
    pub checks: Vec<Check>,
}

/// One line of an oracle file.
pub type OracleStep = Call;

/// The areas a task may name in `features` (spec 23 § 8 asks for this spread).
pub const FEATURE_AREAS: &[&str] = &[
    "scene",
    "terrain",
    "materials",
    "lighting",
    "ui",
    "audio",
    "nav",
    "physics",
    "sequencer",
    "scripting",
];

/// The fingerprint `check-formats` hashes: the field lists of every struct of the task file, so a
/// shape change fails the check until the version is bumped (`docs/specs/12-assets.md` § 4a).
#[must_use]
pub fn task_schema_fingerprint() -> String {
    [
        "Task{format_version,id,title,prompt,features,crates,call_budget,kind,time_budget_s,setup,check}",
        "Setup{target,call}",
        "Call{method,params,save}",
        "Check{name,method,params,pointer,expect}",
        "Predicate{equals(value),not_equals(value),count_range(min,max),number_range(min,max),\
         within_distance(point,max),exists,absent,contains(text),image_differs,\
         pixel_region(region,background,tolerance,min_fraction)}",
    ]
    .join("|")
}

/// v1 task text loads as v2 (`kind = "feature"`, no time budget). There is no byte rewrite.
#[must_use]
pub fn task_migration_sources() -> Vec<u32> {
    vec![1]
}

fn default_kind() -> String {
    v2::KIND_FEATURE.to_string()
}

fn is_feature_kind(kind: &String) -> bool {
    kind == v2::KIND_FEATURE
}

/// Parses a task file. Fails on a wrong `format_version`, an unknown field, an id that is not the
/// expected one, an empty check list or a budget of zero.
///
/// # Errors
/// A message naming the problem.
pub fn parse_task(text: &str, expected_id: Option<&str>) -> Result<Task> {
    let raw: toml::Value = toml::from_str(text).context("parsing the task")?;
    let version = raw
        .get("format_version")
        .and_then(toml::Value::as_integer)
        .unwrap_or(-1);
    if version != 1 && version != i64::from(TASK_FORMAT_VERSION) {
        bail!("format_version {version} is not supported (this tool reads 1 and {TASK_FORMAT_VERSION})");
    }
    if version == 1
        && let Some(field) = v2::v1_new_field(&raw)
    {
        bail!("format_version 1 cannot set {field}; a file uses format_version 2 when it uses a new field");
    }
    let task = Task::deserialize(raw).context("parsing the task")?;
    if task.id.is_empty()
        || !task
            .id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("id {:?} must be lowercase ascii, digits and '-'", task.id);
    }
    if let Some(expected) = expected_id
        && task.id != expected
    {
        bail!("id {:?} does not match the file name {expected:?}", task.id);
    }
    if task.prompt.trim().is_empty() || task.title.trim().is_empty() {
        bail!("title and prompt must not be empty");
    }
    if task.checks.is_empty() {
        bail!("a task needs at least one [[check]]");
    }
    if task.call_budget == 0 {
        bail!("call_budget must be at least 1");
    }
    if task.features.is_empty() {
        bail!("features must name at least one area");
    }
    for feature in &task.features {
        if !FEATURE_AREAS.contains(&feature.as_str()) {
            bail!(
                "unknown feature area {feature:?} (known: {})",
                FEATURE_AREAS.join(", ")
            );
        }
    }
    if !targets::TARGETS.iter().any(|t| t.name == task.setup.target) {
        bail!("unknown target {:?}", task.setup.target);
    }
    for check in &task.checks {
        if check.name.trim().is_empty() {
            bail!("a check has no name");
        }
        if !check.pointer.is_empty() && !check.pointer.starts_with('/') {
            bail!(
                "check {:?}: pointer {:?} must be empty or start with '/'",
                check.name,
                check.pointer
            );
        }
        if let Predicate::PixelRegion {
            region, min_fraction, ..
        } = &check.expect
        {
            v2::validate_pixel_predicate(region, *min_fraction)
                .with_context(|| format!("check {:?}", check.name))?;
        }
    }
    if task.kind != v2::KIND_FEATURE && task.kind != v2::KIND_CAPSTONE {
        bail!(
            "kind {:?} must be \"{}\" or \"{}\"",
            task.kind,
            v2::KIND_FEATURE,
            v2::KIND_CAPSTONE
        );
    }
    if let Some(budget) = task.time_budget_s
        && budget < 1
    {
        bail!("time_budget_s must be at least 1");
    }
    Ok(task)
}

/// Parses an oracle file: one JSON call per non-empty line; `#` lines are comments.
///
/// # Errors
/// The line number and the parse error.
pub fn parse_oracle(text: &str) -> Result<Vec<OracleStep>> {
    let mut steps = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let step: OracleStep =
            serde_json::from_str(line).with_context(|| format!("oracle line {}", index + 1))?;
        steps.push(step);
    }
    Ok(steps)
}

/// One loaded task with its oracle.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// The task.
    pub task: Task,
    /// Its reference calls.
    pub oracle: Vec<OracleStep>,
}

/// Loads every task of `dir`, sorted by id, with its oracle.
///
/// # Errors
/// A problem with any file, naming it.
pub fn load_dir(dir: &Path) -> Result<Vec<Loaded>> {
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(id) = name.strip_suffix(".toml") {
            ids.push(id.to_string());
        }
    }
    ids.sort();
    let mut out = Vec::new();
    for id in ids {
        let task_path = dir.join(format!("{id}.toml"));
        let text = std::fs::read_to_string(&task_path).with_context(|| task_path.display().to_string())?;
        let task = parse_task(&text, Some(&id)).with_context(|| task_path.display().to_string())?;
        let oracle_path = dir.join(format!("{id}.oracle.jsonl"));
        let oracle_text =
            std::fs::read_to_string(&oracle_path).with_context(|| oracle_path.display().to_string())?;
        let oracle = parse_oracle(&oracle_text).with_context(|| oracle_path.display().to_string())?;
        out.push(Loaded { task, oracle });
    }
    Ok(out)
}

/// Replaces every string that is exactly `$name` with the saved value, recursively.
///
/// # Errors
/// The name of an unbound variable.
pub fn substitute(value: &Value, vars: &BTreeMap<String, Value>) -> Result<Value> {
    Ok(match value {
        Value::String(text) => match text.strip_prefix('$') {
            Some(name) if !name.is_empty() => vars
                .get(name)
                .cloned()
                .with_context(|| format!("variable ${name} is not bound"))?,
            _ => value.clone(),
        },
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| substitute(v, vars)).collect::<Result<_>>()?)
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), substitute(v, vars)?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

/// The hash a baseline stores for a value (screenshots are large; the hash is what is compared).
#[must_use]
pub fn value_hash(value: &Value) -> String {
    blake3::hash(value.to_string().as_bytes()).to_hex().to_string()
}

/// Judges `value` (what the check's pointer resolved to, `None` when nothing) against `predicate`.
/// `baseline` is the hash recorded when the setup finished. Returns the verdict and a detail line.
#[must_use]
pub fn evaluate(predicate: &Predicate, value: Option<&Value>, baseline: Option<&str>) -> (bool, String) {
    let present = value.filter(|v| !v.is_null());
    match predicate {
        Predicate::Exists => (present.is_some(), describe(value)),
        Predicate::Absent => (present.is_none(), describe(value)),
        Predicate::Equals { value: want } => match value {
            Some(got) => (json_equal(got, want), format!("got {}, want {want}", short(got))),
            None => (false, format!("nothing at the pointer, want {want}")),
        },
        Predicate::NotEquals { value: avoid } => match value {
            Some(got) => (
                !json_equal(got, avoid),
                format!("got {}, must differ from {avoid}", short(got)),
            ),
            None => (true, "nothing at the pointer".into()),
        },
        Predicate::CountRange { min, max } => {
            let count = value.and_then(|v| match v {
                Value::Array(a) => Some(a.len() as u64),
                Value::Object(o) => Some(o.len() as u64),
                Value::String(s) => Some(s.chars().count() as u64),
                _ => None,
            });
            match count {
                Some(n) => (
                    (*min..=*max).contains(&n),
                    format!("count {n}, want {min}..={max}"),
                ),
                None => (false, format!("no array at the pointer ({})", describe(value))),
            }
        }
        Predicate::NumberRange { min, max } => match value.and_then(Value::as_f64) {
            Some(n) => (n >= *min && n <= *max, format!("{n}, want {min}..={max}")),
            None => (false, format!("no number at the pointer ({})", describe(value))),
        },
        Predicate::WithinDistance { point, max } => match position(value) {
            Some(p) => {
                let d = ((p[0] - point[0]).powi(2) + (p[1] - point[1]).powi(2) + (p[2] - point[2]).powi(2))
                    .sqrt();
                (
                    d <= *max,
                    format!("distance {d:.3} m from {point:?}, want <= {max}"),
                )
            }
            None => (
                false,
                format!("no [x, y, z] at the pointer ({})", describe(value)),
            ),
        },
        Predicate::Contains { text } => match value {
            Some(Value::String(s)) => (s.contains(text.as_str()), format!("string of {} chars", s.len())),
            Some(Value::Array(items)) => (
                items.iter().any(|i| i.as_str() == Some(text.as_str())),
                format!("array of {} items", items.len()),
            ),
            _ => (
                false,
                format!("no string or array at the pointer ({})", describe(value)),
            ),
        },
        Predicate::ImageDiffers => match (value, baseline) {
            (Some(now), Some(before)) => {
                let hash = value_hash(now);
                (hash != before, "compared with the setup baseline".into())
            }
            (None, _) => (false, "nothing at the pointer".into()),
            (_, None) => (false, "no baseline was recorded".into()),
        },
        Predicate::PixelRegion {
            region,
            background,
            tolerance,
            min_fraction,
        } => match value {
            Some(got) => v2::judge_pixels(region, *background, *tolerance, *min_fraction, got),
            None => (false, "nothing at the pointer".into()),
        },
    }
}

/// Numbers compare as numbers (`1` equals `1.0`); everything else structurally.
fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => (x - y).abs() <= f64::EPSILON * x.abs().max(y.abs()).max(1.0),
            _ => x == y,
        },
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| json_equal(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| json_equal(v, w)))
        }
        _ => a == b,
    }
}

/// `[x, y, z]` of an array of three numbers.
fn position(value: Option<&Value>) -> Option<[f64; 3]> {
    let items = value?.as_array()?;
    if items.len() != 3 {
        return None;
    }
    Some([items[0].as_f64()?, items[1].as_f64()?, items[2].as_f64()?])
}

/// A short rendering of a value for a detail line.
fn short(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 120 {
        format!("{}…", text.chars().take(120).collect::<String>())
    } else {
        text
    }
}

/// [`short`] of an optional value.
fn describe(value: Option<&Value>) -> String {
    value.map_or_else(|| "nothing".to_string(), short)
}

/// Where the calls go: a live engine, or a fake in the unit tests.
pub trait Session {
    /// Calls a protocol method.
    ///
    /// # Errors
    /// The error text (a protocol error, or a lost connection).
    fn call(&mut self, method: &str, params: Value) -> Result<Value, String>;
}

/// The verdict of one check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckOutcome {
    /// The check's name.
    pub name: String,
    /// Whether the predicate held.
    pub pass: bool,
    /// Why, in one line.
    pub detail: String,
}

/// The verdict of one task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskOutcome {
    /// Task id.
    pub id: String,
    /// Task title.
    pub title: String,
    /// Every check held and nothing failed on the way.
    pub pass: bool,
    /// Protocol calls the run made: the oracle's, or in a `check-only` or `model` report the calls
    /// the client made (`--calls`).
    pub oracle_calls: usize,
    /// The call budget of the task.
    pub call_budget: u32,
    /// A problem outside the checks (target would not start, an oracle call failed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The checks, in order.
    pub checks: Vec<CheckOutcome>,
    /// `feature` or `capstone`. Absent in a v1 record, which reads as `feature`.
    #[serde(default = "default_kind", skip_serializing_if = "is_feature_kind")]
    pub kind: String,
    /// Wall time of the task in milliseconds, when a start stamp or an in-process play measured it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
    /// Protocol errors the run's calls returned. `Some(0)` is a real count; absent means not reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors: Option<u64>,
    /// Input tokens, when the client reported them. Never 0: a missing count stays absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<u64>,
    /// Output tokens, when the client reported them. Never 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<u64>,
    /// Set when `wall_ms` is over the task's soft `time_budget_s`. Not a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_note: Option<String>,
}

impl Default for TaskOutcome {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            pass: false,
            oracle_calls: 0,
            call_budget: 0,
            error: None,
            checks: Vec::new(),
            kind: default_kind(),
            wall_ms: None,
            errors: None,
            tokens_in: None,
            tokens_out: None,
            time_note: None,
        }
    }
}

/// The baselines of the checks that need one, by check name: hashes of the values at setup end.
pub type Baselines = BTreeMap<String, String>;

/// Runs the query of a check (its params may use the setup's saved variables) and resolves its pointer.
fn query(
    session: &mut dyn Session,
    check: &Check,
    vars: &BTreeMap<String, Value>,
) -> Result<Option<Value>, String> {
    let params = substitute(&check.params, vars).map_err(|e| format!("{e:#}"))?;
    let result = session.call(&check.method, params)?;
    Ok(result.pointer(&check.pointer).cloned())
}

/// Applies a call list in order, binding saved values.
fn run_calls(session: &mut dyn Session, calls: &[Call], vars: &mut BTreeMap<String, Value>) -> Result<usize> {
    for (index, call) in calls.iter().enumerate() {
        let params = substitute(&call.params, vars)
            .with_context(|| format!("call {} ({})", index + 1, call.method))?;
        let result = session
            .call(&call.method, params)
            .map_err(|e| anyhow::anyhow!("call {} ({}) failed: {e}", index + 1, call.method))?;
        for (name, pointer) in &call.save {
            let value = result.pointer(pointer).cloned().with_context(|| {
                format!(
                    "call {} ({}): no value at {pointer} to save as ${name}",
                    index + 1,
                    call.method
                )
            })?;
            vars.insert(name.clone(), value);
        }
    }
    Ok(calls.len())
}

/// Applies the setup, then records the baselines. The returned variables stay bound for the oracle
/// and for the checks.
///
/// # Errors
/// A failed setup call or baseline query.
pub fn prepare(session: &mut dyn Session, task: &Task) -> Result<(BTreeMap<String, Value>, Baselines)> {
    let mut vars = BTreeMap::new();
    run_calls(session, &task.setup.calls, &mut vars).context("setup")?;
    let mut baselines = Baselines::new();
    for check in &task.checks {
        if matches!(check.expect, Predicate::ImageDiffers) {
            let value = query(session, check, &vars)
                .map_err(|e| anyhow::anyhow!("baseline of {:?}: {e}", check.name))?
                .with_context(|| format!("baseline of {:?}: nothing at {}", check.name, check.pointer))?;
            baselines.insert(check.name.clone(), value_hash(&value));
        }
    }
    Ok((vars, baselines))
}

/// Evaluates every check of `task` against the engine behind `session`.
pub fn evaluate_checks(
    session: &mut dyn Session,
    task: &Task,
    baselines: &Baselines,
    vars: &BTreeMap<String, Value>,
) -> Vec<CheckOutcome> {
    task.checks
        .iter()
        .map(|check| match query(session, check, vars) {
            Ok(value) => {
                let (pass, detail) = evaluate(
                    &check.expect,
                    value.as_ref(),
                    baselines.get(&check.name).map(String::as_str),
                );
                CheckOutcome {
                    name: check.name.clone(),
                    pass,
                    detail,
                }
            }
            Err(e) => CheckOutcome {
                name: check.name.clone(),
                pass: false,
                detail: format!("query {} failed: {e}", check.method),
            },
        })
        .collect()
}

/// Plays one task: setup, baselines, the oracle (none for an empty run), checks.
pub fn play_task(session: &mut dyn Session, loaded: &Loaded, oracle: bool) -> TaskOutcome {
    let task = &loaded.task;
    let mut outcome = TaskOutcome {
        id: task.id.clone(),
        title: task.title.clone(),
        pass: false,
        oracle_calls: 0,
        call_budget: task.call_budget,
        kind: task.kind.clone(),
        ..TaskOutcome::default()
    };
    let (mut vars, baselines) = match prepare(session, task) {
        Ok(prepared) => prepared,
        Err(e) => {
            outcome.error = Some(format!("{e:#}"));
            seal_play(&mut outcome);
            return outcome;
        }
    };
    if oracle {
        match run_calls(session, &loaded.oracle, &mut vars) {
            Ok(n) => outcome.oracle_calls = n,
            Err(e) => {
                outcome.error = Some(format!("oracle: {e:#}"));
                seal_play(&mut outcome);
                return outcome;
            }
        }
        if outcome.oracle_calls > task.call_budget as usize {
            outcome.error = Some(format!(
                "the oracle needs {} calls, over the budget of {}",
                outcome.oracle_calls, task.call_budget
            ));
        }
    }
    outcome.checks = evaluate_checks(session, task, &baselines, &vars);
    outcome.pass = outcome.error.is_none() && outcome.checks.iter().all(|c| c.pass);
    seal_play(&mut outcome);
    outcome
}

/// An in-process play always reports an error count: 1 when `error` is set, otherwise 0.
fn seal_play(outcome: &mut TaskOutcome) {
    outcome.errors = Some(u64::from(outcome.error.is_some()));
}

/// The run's report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// [`REPORT_FORMAT_VERSION`].
    pub format_version: u32,
    /// `oracle`, `empty`, `check-only` or `model` (a scored model run, `--score`).
    pub mode: String,
    /// One row per task.
    pub tasks: Vec<TaskOutcome>,
    /// Tasks that passed.
    pub passed: usize,
    /// Tasks run.
    pub total: usize,
    /// `passed / total`, over every task including capstones.
    pub success_rate: f64,
    /// The engine version that wrote the report. Absent on a v1 record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regia_version: Option<String>,
    /// `full`, `compact`, or `toolsets:<names>`. Absent on a v1 record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_list: Option<String>,
    /// The program that drove the model, when the run named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// The model name, when the run named one. A v1 file name still carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The host class of the run (`cpu` or `card`), when the run named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_class: Option<String>,
    /// Sum of per-task input tokens. Absent unless every task reported a count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<u64>,
    /// Sum of per-task output tokens. Absent unless every task reported a count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<u64>,
    /// Sum of per-task wall time. Absent unless every task reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
    /// Single-feature tasks that passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_passed: Option<usize>,
    /// Single-feature tasks in the report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_total: Option<usize>,
    /// `feature_passed / feature_total`. Absent when there are no single-feature tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_rate: Option<f64>,
    /// Capstone tasks that passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capstone_passed: Option<usize>,
    /// Capstone tasks in the report. `Some(0)` when the set has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capstone_total: Option<usize>,
    /// `capstone_passed / capstone_total`. Absent when there are no capstones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capstone_rate: Option<f64>,
}

impl Report {
    /// Builds the report of `tasks`.
    #[must_use]
    pub fn new(mode: &str, tasks: Vec<TaskOutcome>) -> Self {
        let passed = tasks.iter().filter(|t| t.pass).count();
        let total = tasks.len();
        let feature_total = tasks.iter().filter(|t| t.kind != v2::KIND_CAPSTONE).count();
        let feature_passed = tasks
            .iter()
            .filter(|t| t.kind != v2::KIND_CAPSTONE && t.pass)
            .count();
        let capstone_total = tasks.iter().filter(|t| t.kind == v2::KIND_CAPSTONE).count();
        let capstone_passed = tasks
            .iter()
            .filter(|t| t.kind == v2::KIND_CAPSTONE && t.pass)
            .count();
        let rate = |n: usize, d: usize| (d > 0).then_some(n as f64 / d as f64);
        Self {
            format_version: REPORT_FORMAT_VERSION,
            mode: mode.to_string(),
            tokens_in: v2::sum_reported(tasks.iter().map(|t| t.tokens_in)),
            tokens_out: v2::sum_reported(tasks.iter().map(|t| t.tokens_out)),
            wall_ms: v2::sum_reported(tasks.iter().map(|t| t.wall_ms)),
            feature_passed: Some(feature_passed),
            feature_total: Some(feature_total),
            feature_rate: rate(feature_passed, feature_total),
            capstone_passed: Some(capstone_passed),
            capstone_total: Some(capstone_total),
            capstone_rate: rate(capstone_passed, capstone_total),
            tasks,
            passed,
            total,
            success_rate: if total == 0 {
                0.0
            } else {
                passed as f64 / total as f64
            },
            regia_version: None,
            tool_list: None,
            client: None,
            model: None,
            host_class: None,
        }
    }

    /// Copies the run's identity onto the report. Token and wall totals stay the per-task sums.
    pub fn stamp(&mut self, args: &Args) {
        self.regia_version = Some(env!("CARGO_PKG_VERSION").to_string());
        self.tool_list.clone_from(&args.tool_list);
        self.client.clone_from(&args.client);
        self.model.clone_from(&args.model);
        self.host_class.clone_from(&args.host_class);
    }

    /// The table for a terminal: one row per task, failures with their first failing check.
    #[must_use]
    pub fn table(&self) -> String {
        let width = self.tasks.iter().map(|t| t.id.len()).max().unwrap_or(2).max(2);
        let mut out = format!("{:<width$}  {:<4}  {:>5}  {}\n", "id", "ok", "calls", "title");
        for t in &self.tasks {
            out.push_str(&format!(
                "{:<width$}  {:<4}  {:>5}  {}\n",
                t.id,
                if t.pass { "ok" } else { "FAIL" },
                t.oracle_calls,
                t.title
            ));
            if let Some(note) = &t.time_note {
                out.push_str(&format!("{:width$}    {note}\n", ""));
            }
            if !t.pass {
                if let Some(e) = &t.error {
                    out.push_str(&format!("{:width$}    error: {e}\n", ""));
                }
                for c in t.checks.iter().filter(|c| !c.pass) {
                    out.push_str(&format!("{:width$}    check {:?}: {}\n", "", c.name, c.detail));
                }
            }
        }
        out.push_str(&format!(
            "{} of {} tasks passed ({:.0}% success)\n",
            self.passed,
            self.total,
            self.success_rate * 100.0
        ));
        if self.capstone_total.unwrap_or(0) > 0 {
            out.push_str(&format!(
                "single-feature {} of {} ({:.0}%); capstones {} of {} ({:.0}%)\n",
                self.feature_passed.unwrap_or(0),
                self.feature_total.unwrap_or(0),
                self.feature_rate.unwrap_or(0.0) * 100.0,
                self.capstone_passed.unwrap_or(0),
                self.capstone_total.unwrap_or(0),
                self.capstone_rate.unwrap_or(0.0) * 100.0
            ));
        }
        out
    }

    /// Whether the single-feature rate reaches [`PASS_BAR`]. A report with no feature split uses
    /// [`Self::success_rate`], which is what a v1 record stored.
    #[must_use]
    pub fn meets_bar(&self) -> bool {
        self.feature_rate.unwrap_or(self.success_rate) >= PASS_BAR
    }

    /// One line: the score against [`PASS_BAR`] and the ids of the failing tasks.
    #[must_use]
    pub fn verdict(&self) -> String {
        let failing: Vec<&str> = self
            .tasks
            .iter()
            .filter(|t| !t.pass)
            .map(|t| t.id.as_str())
            .collect();
        let base = format!(
            "score {:.0}% ({} of {}), bar {:.0}%: {}; failing: {}",
            self.success_rate * 100.0,
            self.passed,
            self.total,
            PASS_BAR * 100.0,
            if self.meets_bar() {
                "meets the bar"
            } else {
                "BELOW the bar"
            },
            if failing.is_empty() {
                "none".to_string()
            } else {
                failing.join(", ")
            }
        );
        if self.capstone_total.unwrap_or(0) == 0 {
            base
        } else {
            format!(
                "{base}; single-feature {:.0}% ({} of {}); capstones {:.0}% ({} of {})",
                self.feature_rate.unwrap_or(0.0) * 100.0,
                self.feature_passed.unwrap_or(0),
                self.feature_total.unwrap_or(0),
                self.capstone_rate.unwrap_or(0.0) * 100.0,
                self.capstone_passed.unwrap_or(0),
                self.capstone_total.unwrap_or(0)
            )
        }
    }
}

/// Applies a task's call budget to an outcome: zero recorded calls on a pass or more calls than
/// the budget fail the task.
fn apply_budget(outcome: &mut TaskOutcome) {
    if outcome.error.is_none() && outcome.pass && outcome.oracle_calls == 0 {
        outcome.error =
            Some("a pass recorded 0 calls; pass --calls with the protocol calls the client made".into());
    }
    if outcome.oracle_calls > outcome.call_budget as usize && outcome.error.is_none() {
        outcome.error = Some(format!(
            "the run used {} calls, over the budget of {}",
            outcome.oracle_calls, outcome.call_budget
        ));
    }
    if outcome.error.is_some() {
        outcome.pass = false;
    }
}

/// Scores a model run over the whole set: one row per task of `set`, in its order. A task with no
/// outcome in `runs` fails ("not run"); the budget is the task's own, whatever a run report says.
/// A failed task or check stays failed, even when the other verdicts in the report pass.
///
/// # Errors
/// An outcome for a task the set does not have, or two outcomes for one task.
pub fn score_runs(set: &[Loaded], runs: &[TaskOutcome]) -> Result<Report> {
    let mut by_id: BTreeMap<&str, &TaskOutcome> = BTreeMap::new();
    for run in runs {
        if !set.iter().any(|l| l.task.id == run.id) {
            bail!("a run report has task {:?}, which the set does not have", run.id);
        }
        if by_id.insert(run.id.as_str(), run).is_some() {
            bail!("two run reports for task {:?}", run.id);
        }
    }
    let rows = set
        .iter()
        .map(|item| {
            let task = &item.task;
            let mut row = match by_id.get(task.id.as_str()) {
                Some(run) => (*run).clone(),
                None => TaskOutcome {
                    id: task.id.clone(),
                    title: task.title.clone(),
                    pass: false,
                    call_budget: task.call_budget,
                    error: Some("not run: no report for this task".to_string()),
                    kind: task.kind.clone(),
                    ..TaskOutcome::default()
                },
            };
            row.title.clone_from(&task.title);
            row.call_budget = task.call_budget;
            row.kind.clone_from(&task.kind);
            v2::note_time_budget(&mut row, task.time_budget_s);
            let names: Vec<&str> = row.checks.iter().map(|c| c.name.as_str()).collect();
            let wanted: Vec<&str> = task.checks.iter().map(|c| c.name.as_str()).collect();
            if row.error.is_none() && names != wanted {
                row.error = Some("the report does not hold the task's checks".to_string());
            }
            row.pass &= row.checks.iter().all(|check| check.pass);
            apply_budget(&mut row);
            row
        })
        .collect();
    Ok(Report::new("model", rows))
}

/// Reads the `--check-only` reports in `dir` (`*.json`), the per-task results of one model run.
///
/// # Errors
/// An unreadable directory or file, or a report that is not a `check-only` report.
pub fn read_runs(dir: &Path) -> Result<Vec<TaskOutcome>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| dir.display().to_string())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    let mut runs = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).with_context(|| file.display().to_string())?;
        let report: Report =
            serde_json::from_str(&text).with_context(|| format!("{}: not a report", file.display()))?;
        if report.format_version != 1 && report.format_version != REPORT_FORMAT_VERSION {
            bail!(
                "{}: format_version {} is not supported (this tool reads 1 and {REPORT_FORMAT_VERSION})",
                file.display(),
                report.format_version
            );
        }
        if report.mode != "check-only" {
            bail!(
                "{}: a {:?} report; a model run is scored from check-only reports",
                file.display(),
                report.mode
            );
        }
        runs.extend(report.tasks);
    }
    Ok(runs)
}

/// Arguments of `cargo xtask agent-bench`.
#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Start each task's headless target, play its oracle and evaluate its checks.
    #[arg(long, conflicts_with_all = ["check_only", "serve", "trend"])]
    pub oracle: bool,
    /// With `--oracle`: play no oracle. Every task must then fail (the checks can fail).
    #[arg(long, requires = "oracle")]
    pub empty: bool,
    /// Start one task's target, apply its setup and wait for an outside MCP client.
    #[arg(long, value_name = "TASK", conflicts_with_all = ["check_only", "trend"])]
    pub serve: Option<String>,
    /// Evaluate the checks against an engine a client has driven (needs `--attach`).
    #[arg(long, requires = "attach")]
    pub check_only: bool,
    /// The engine to check: a project directory (its `.regia/agent` endpoint) or a `ws://` URL.
    #[arg(long, value_name = "DIR|URL")]
    pub attach: Option<String>,
    /// With a `ws://` URL: the file holding the bearer token.
    #[arg(long, value_name = "FILE")]
    pub token_file: Option<PathBuf>,
    /// With `--check-only`: the protocol calls the client made. More than the task's budget fails it.
    #[arg(long, value_name = "N", requires = "check_only")]
    pub calls: Option<usize>,
    /// Score a model run: merge the `--check-only` reports in DIR (one per task) into one report
    /// over the whole set. A task with no report fails. Succeeds when the score reaches the bar.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["oracle", "check_only", "serve", "probe", "trend"])]
    pub score: Option<PathBuf>,
    /// Dev aid for writing oracles: run the JSONL calls on stdin against a fresh TARGET and print
    /// every answer.
    #[arg(long, value_name = "TARGET", conflicts_with_all = ["oracle", "check_only", "serve", "trend"])]
    pub probe: Option<String>,
    /// Print one row per score record and flag a single-feature pass-rate drop.
    #[arg(long, conflicts_with_all = ["oracle", "check_only", "serve", "score", "probe"])]
    pub trend: bool,
    /// With `--trend`: the score directory (default `bench/agent_scores`).
    #[arg(long, value_name = "DIR")]
    pub scores: Option<PathBuf>,
    /// With `--check-only` on one task: input tokens the client reported. 0 is refused.
    #[arg(long, value_name = "N", requires = "check_only")]
    pub tokens_in: Option<u64>,
    /// With `--check-only` on one task: output tokens the client reported. 0 is refused.
    #[arg(long, value_name = "N", requires = "check_only")]
    pub tokens_out: Option<u64>,
    /// With `--check-only` on one task: protocol errors the client's calls returned. 0 is a real count.
    #[arg(long, value_name = "N", requires = "check_only")]
    pub errors: Option<u64>,
    /// Tool-list mode stamped on the report: `full`, `compact`, or `toolsets:<names>`.
    #[arg(long, value_name = "MODE")]
    pub tool_list: Option<String>,
    /// Client program stamped on the report.
    #[arg(long)]
    pub client: Option<String>,
    /// Model name stamped on the report.
    #[arg(long)]
    pub model: Option<String>,
    /// Host class stamped on the report (`cpu` or `card`).
    #[arg(long, value_name = "CLASS")]
    pub host_class: Option<String>,
    /// Limit to these task ids (repeatable; default all).
    #[arg(long = "task", value_name = "ID")]
    pub tasks: Vec<String>,
    /// The task directory (default `bench/agent_tasks`).
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// Print the report as JSON only.
    #[arg(long)]
    pub json: bool,
    /// Also write the JSON report to this file.
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
}

/// Runs the command.
///
/// # Errors
/// An unreadable task set, an engine that would not start or connect.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    if let Some(list) = &args.tool_list {
        v2::validate_tool_list(list)?;
    }
    if args.trend {
        let dir = args
            .scores
            .clone()
            .unwrap_or_else(|| root.join("bench/agent_scores"));
        return v2::print_trend(&dir, args.json);
    }
    if args.scores.is_some() {
        bail!("--scores is only used with --trend");
    }
    if let Some(target) = &args.probe {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text).context("reading stdin")?;
        return targets::probe(target, &text);
    }
    let dir = args.dir.clone().unwrap_or_else(|| root.join("bench/agent_tasks"));
    let mut loaded = load_dir(&dir)?;
    if let Some(runs) = &args.score {
        if !args.tasks.is_empty() {
            bail!("--score judges the whole set; --task does not apply");
        }
        let report = score_runs(&loaded, &read_runs(runs)?)?;
        let _ = finish(&report, args, false)?;
        eprintln!("agent-bench: {}", report.verdict());
        return Ok(if report.meets_bar() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    let served = if args.check_only && args.tasks.is_empty() {
        args.attach.as_deref().and_then(targets::served_task)
    } else {
        None
    };
    let wanted: Vec<String> = if args.tasks.is_empty() {
        served.into_iter().collect()
    } else {
        args.tasks.clone()
    };
    if !wanted.is_empty() {
        for id in &wanted {
            if !loaded.iter().any(|l| &l.task.id == id) {
                bail!("no task {id:?} in {}", dir.display());
            }
        }
        loaded.retain(|l| wanted.contains(&l.task.id));
    }
    if let Some(id) = &args.serve {
        let Some(task) = loaded.iter().find(|l| &l.task.id == id) else {
            bail!("no task {id:?} in {}", dir.display());
        };
        return targets::serve(task);
    }
    if args.check_only {
        return check_only(&loaded, args);
    }
    if !args.oracle {
        bail!(
            "choose a mode: --oracle [--empty], --serve <task>, --check-only --attach <DIR|URL>, --score <DIR>, or --trend"
        );
    }
    let mut outcomes = Vec::new();
    for item in &loaded {
        eprintln!("agent-bench: {}", item.task.id);
        outcomes.push(targets::run_in_process(item, !args.empty));
    }
    let mode = if args.empty { "empty" } else { "oracle" };
    finish(&Report::new(mode, outcomes), args, args.empty)
}

/// `--check-only`: the checks against an attached engine; the baselines are the ones `--serve` saved.
fn check_only(loaded: &[Loaded], args: &Args) -> Result<ExitCode> {
    let Some(attach) = &args.attach else {
        bail!("--check-only needs --attach");
    };
    if loaded.len() != 1 && (args.tokens_in.is_some() || args.tokens_out.is_some() || args.errors.is_some()) {
        bail!("--tokens-in, --tokens-out and --errors apply to one task; pass --task <id>");
    }
    v2::reject_zero_tokens(args.tokens_in, args.tokens_out)?;
    let mut outcomes = Vec::new();
    let mut client = targets::attach(attach, args.token_file.as_deref())?;
    for item in loaded {
        let (baselines, vars, started_ms) = targets::read_served_meta(attach, &item.task.id);
        let checks = evaluate_checks(&mut client, &item.task, &baselines, &vars);
        let mut outcome = TaskOutcome {
            id: item.task.id.clone(),
            title: item.task.title.clone(),
            pass: checks.iter().all(|c| c.pass),
            oracle_calls: args.calls.unwrap_or(0),
            call_budget: item.task.call_budget,
            kind: item.task.kind.clone(),
            checks,
            ..TaskOutcome::default()
        };
        if loaded.len() == 1 {
            v2::apply_task_cost(&mut outcome, args.tokens_in, args.tokens_out, args.errors)?;
        }
        if let (Some(started), Some(now)) = (started_ms, v2::unix_millis_now()) {
            outcome.wall_ms = v2::wall_between(started, now);
        }
        v2::note_time_budget(&mut outcome, item.task.time_budget_s);
        apply_budget(&mut outcome);
        outcomes.push(outcome);
    }
    finish(&Report::new("check-only", outcomes), args, false)
}

/// Prints and saves the report. `expect_failure`: the empty run succeeds when every task fails.
fn finish(report: &Report, args: &Args, expect_failure: bool) -> Result<ExitCode> {
    let mut report = report.clone();
    report.stamp(args);
    let json = serde_json::to_string_pretty(&json!(report)).context("serializing the report")?;
    if let Some(out) = &args.out {
        std::fs::write(out, format!("{json}\n")).with_context(|| out.display().to_string())?;
    }
    if args.json {
        println!("{json}");
    } else {
        print!("{}", report.table());
    }
    let ok = if expect_failure {
        let wrongly_passing: Vec<&str> = report
            .tasks
            .iter()
            .filter(|t| t.pass)
            .map(|t| t.id.as_str())
            .collect();
        if !wrongly_passing.is_empty() {
            eprintln!(
                "agent-bench: with no oracle these tasks still pass (their checks cannot fail): {}",
                wrongly_passing.join(", ")
            );
        }
        // A task that errored before its checks ran proves nothing about them.
        let errored: Vec<&str> = report
            .tasks
            .iter()
            .filter(|t| t.error.is_some())
            .map(|t| t.id.as_str())
            .collect();
        if !errored.is_empty() {
            eprintln!(
                "agent-bench: these tasks failed outside their checks: {}",
                errored.join(", ")
            );
        }
        wrongly_passing.is_empty() && errored.is_empty()
    } else {
        report.passed == report.total
    };
    Ok(if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TASK: &str = r#"
format_version = 1
id = "demo"
title = "Demo"
prompt = "Do the thing."
features = ["scene"]
crates = ["regia_agent"]
call_budget = 5

[setup]
target = "scene"

[[setup.call]]
method = "scene.spawn"
params = { name = "Seed" }
save = { seed = "/entity" }

[[check]]
name = "one"
method = "scene.query_entities"
params = { name = "Seed" }
pointer = "/count"
expect = { kind = "equals", value = 1 }
"#;

    #[test]
    fn a_task_parses_with_setup_and_check() {
        let task = parse_task(TASK, Some("demo")).expect("parses");
        assert_eq!(task.setup.calls.len(), 1);
        assert_eq!(task.setup.calls[0].save["seed"], "/entity");
        assert_eq!(task.checks[0].expect, Predicate::Equals { value: json!(1) });
    }

    /// The frozen `agent-task` format's fuzz coverage (`regia_agent` `tests/fuzz_targets.rs`
    /// `COVERED_ELSEWHERE`): mutated task files parse or are refused with a message, never panic.
    #[test]
    fn agent_task_toml_never_panics() {
        parse_task(TASK, None).expect("the test task parses");
        regia_test_utils::fuzz::fuzz_text_loader(TASK, 0xA6E7, 2000, |text: &str| parse_task(text, None));
    }

    #[test]
    fn bad_tasks_are_refused() {
        let v2_same = TASK.replace("format_version = 1", "format_version = 2");
        assert!(
            parse_task(&v2_same, None).is_ok(),
            "version 2 with no new field still parses"
        );
        let wrong_version = TASK.replace("format_version = 1", "format_version = 3");
        assert!(parse_task(&wrong_version, None).is_err());
        let with_kind = TASK.replace("call_budget = 5", "call_budget = 5\nkind = \"feature\"");
        assert!(
            parse_task(&with_kind, None).is_err(),
            "a v1 file that sets kind is refused"
        );
        let with_budget = TASK.replace("call_budget = 5", "call_budget = 5\ntime_budget_s = 30");
        assert!(parse_task(&with_budget, None).is_err());
        assert!(parse_task(&TASK.replace("id = \"demo\"", "id = \"Demo\""), None).is_err());
        assert!(parse_task(TASK, Some("other")).is_err());
        assert!(parse_task(&TASK.replace("target = \"scene\"", "target = \"nope\""), None).is_err());
        assert!(parse_task(&TASK.replace("[\"scene\"]", "[\"cooking\"]"), None).is_err());
        assert!(parse_task(&TASK.replace("call_budget = 5", "call_budget = 0"), None).is_err());
        assert!(parse_task(&TASK.replace("pointer = \"/count\"", "pointer = \"count\""), None).is_err());
        assert!(
            parse_task(&format!("{TASK}\nextra = 1\n"), None).is_err(),
            "unknown fields are refused"
        );
        let no_check = TASK.split("[[check]]").next().expect("head");
        assert!(parse_task(no_check, None).is_err());
    }

    #[test]
    fn oracle_lines_parse_and_comments_are_skipped() {
        let text = "# comment\n\n{\"method\":\"play.pause\"}\n{\"method\":\"scene.spawn\",\"params\":{\"name\":\"A\"},\"save\":{\"a\":\"/entity\"}}\n";
        let steps = parse_oracle(text).expect("parses");
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1].save["a"], "/entity");
        assert!(parse_oracle("{not json}").is_err());
        assert!(parse_oracle("{\"method\":\"x\",\"bogus\":1}").is_err());
    }

    #[test]
    fn variables_are_substituted_deeply() {
        let mut vars = BTreeMap::new();
        vars.insert("e".to_string(), json!(42));
        let out =
            substitute(&json!({"entity": "$e", "list": ["$e", "plain"], "n": 1}), &vars).expect("bound");
        assert_eq!(out, json!({"entity": 42, "list": [42, "plain"], "n": 1}));
        assert!(substitute(&json!("$missing"), &vars).is_err());
        assert_eq!(substitute(&json!("$"), &vars).expect("lone dollar"), json!("$"));
    }

    #[test]
    fn predicates_judge_values() {
        let p = |pred: Predicate, v: Option<Value>| evaluate(&pred, v.as_ref(), None).0;
        assert!(p(Predicate::Equals { value: json!(1) }, Some(json!(1.0))));
        assert!(!p(Predicate::Equals { value: json!(1) }, Some(json!(2))));
        assert!(!p(Predicate::Equals { value: json!(1) }, None));
        assert!(p(Predicate::NotEquals { value: json!("a") }, Some(json!("b"))));
        assert!(p(Predicate::CountRange { min: 2, max: 3 }, Some(json!([1, 2]))));
        assert!(!p(
            Predicate::CountRange { min: 2, max: 3 },
            Some(json!([1, 2, 3, 4]))
        ));
        assert!(
            !p(Predicate::CountRange { min: 0, max: 3 }, Some(json!(7))),
            "a number has no count"
        );
        assert!(p(
            Predicate::NumberRange { min: 0.5, max: 1.0 },
            Some(json!(0.75))
        ));
        assert!(!p(
            Predicate::NumberRange { min: 0.5, max: 1.0 },
            Some(json!("x"))
        ));
        let near = Predicate::WithinDistance {
            point: [1.0, 0.0, 0.0],
            max: 0.5,
        };
        assert!(p(near.clone(), Some(json!([1.2, 0.0, 0.0]))));
        assert!(!p(near.clone(), Some(json!([2.0, 0.0, 0.0]))));
        assert!(!p(near, Some(json!([1.0, 0.0]))), "needs three numbers");
        assert!(p(Predicate::Exists, Some(json!(0))));
        assert!(!p(Predicate::Exists, Some(Value::Null)));
        assert!(p(Predicate::Absent, None));
        assert!(p(Predicate::Absent, Some(Value::Null)));
        assert!(!p(Predicate::Absent, Some(json!(false))));
        let has = Predicate::Contains { text: "ok".into() };
        assert!(p(has.clone(), Some(json!("looks ok"))));
        assert!(p(has.clone(), Some(json!(["ok", "no"]))));
        assert!(!p(has, Some(json!(["okay"]))));
    }

    #[test]
    fn image_differs_needs_a_baseline_and_a_change() {
        let before = json!("AAAA");
        let hash = value_hash(&before);
        let differs = Predicate::ImageDiffers;
        assert!(!evaluate(&differs, Some(&before), Some(&hash)).0, "same bytes");
        assert!(
            evaluate(&differs, Some(&json!("BBBB")), Some(&hash)).0,
            "changed bytes"
        );
        assert!(!evaluate(&differs, Some(&before), None).0, "no baseline fails");
        assert!(!evaluate(&differs, None, Some(&hash)).0);
    }

    /// A fake engine: a counter the calls change.
    struct Fake {
        entities: Vec<String>,
        calls: usize,
    }

    impl Session for Fake {
        fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
            self.calls += 1;
            match method {
                "scene.spawn" => {
                    self.entities
                        .push(params["name"].as_str().unwrap_or("").to_string());
                    Ok(json!({"entity": self.entities.len() as u64 + 100}))
                }
                "scene.query_entities" => {
                    let n = self
                        .entities
                        .iter()
                        .filter(|e| Some(e.as_str()) == params["name"].as_str())
                        .count();
                    Ok(json!({"count": n}))
                }
                "scene.despawn" => {
                    self.entities.clear();
                    Ok(json!({}))
                }
                other => Err(format!("unknown method {other}")),
            }
        }
    }

    fn loaded(oracle: &str) -> Loaded {
        Loaded {
            task: parse_task(TASK, Some("demo")).expect("parses"),
            oracle: parse_oracle(oracle).expect("oracle"),
        }
    }

    #[test]
    fn a_task_passes_with_its_oracle_and_fails_without() {
        let item = loaded("{\"method\":\"scene.spawn\",\"params\":{\"name\":\"Seed\"}}\n");
        // The setup spawns one `Seed`; the check wants exactly one. The oracle's second one breaks it.
        let mut engine = Fake {
            entities: Vec::new(),
            calls: 0,
        };
        let empty = play_task(&mut engine, &item, false);
        assert!(empty.pass, "setup alone satisfies this toy check: {empty:?}");
        let mut engine = Fake {
            entities: Vec::new(),
            calls: 0,
        };
        let solved = play_task(&mut engine, &item, true);
        assert!(!solved.pass, "two seeds break the check");
        assert_eq!(solved.oracle_calls, 1);
        assert!(solved.checks[0].detail.contains("count 2") || solved.checks[0].detail.contains("got 2"));
    }

    #[test]
    fn saved_variables_reach_the_oracle() {
        let item = loaded("{\"method\":\"scene.despawn\",\"params\":{\"entity\":\"$seed\"}}\n");
        let mut engine = Fake {
            entities: Vec::new(),
            calls: 0,
        };
        let outcome = play_task(&mut engine, &item, true);
        assert!(outcome.error.is_none(), "{outcome:?}");
        assert!(!outcome.pass, "the despawn removed the seed, so the count is 0");
    }

    #[test]
    fn a_failing_oracle_call_is_a_task_error() {
        let item = loaded("{\"method\":\"nope\"}\n");
        let mut engine = Fake {
            entities: Vec::new(),
            calls: 0,
        };
        let outcome = play_task(&mut engine, &item, true);
        assert!(!outcome.pass);
        assert!(
            outcome
                .error
                .as_deref()
                .is_some_and(|e| e.contains("oracle") && e.contains("nope"))
        );
    }

    #[test]
    fn an_oracle_over_budget_fails_the_task() {
        let mut item = loaded("{\"method\":\"scene.query_entities\"}\n");
        item.task.call_budget = 1;
        item.oracle = vec![item.oracle[0].clone(), item.oracle[0].clone()];
        let mut engine = Fake {
            entities: Vec::new(),
            calls: 0,
        };
        let outcome = play_task(&mut engine, &item, true);
        assert!(outcome.error.as_deref().is_some_and(|e| e.contains("budget")));
        assert!(!outcome.pass);
    }

    #[test]
    fn the_report_counts_and_prints_failures() {
        let ok = TaskOutcome {
            id: "a".into(),
            title: "A".into(),
            pass: true,
            oracle_calls: 2,
            call_budget: 5,
            ..TaskOutcome::default()
        };
        let bad = TaskOutcome {
            id: "b".into(),
            title: "B".into(),
            pass: false,
            oracle_calls: 0,
            call_budget: 5,
            checks: vec![CheckOutcome {
                name: "c".into(),
                pass: false,
                detail: "count 1, want 2..=3".into(),
            }],
            ..TaskOutcome::default()
        };
        let report = Report::new("oracle", vec![ok, bad]);
        assert_eq!((report.passed, report.total), (1, 2));
        assert!((report.success_rate - 0.5).abs() < 1e-9);
        let table = report.table();
        assert!(
            table.contains("FAIL") && table.contains("count 1, want 2..=3"),
            "{table}"
        );
        assert!(table.contains("1 of 2 tasks passed (50% success)"), "{table}");
    }

    /// A two-task set built from [`TASK`].
    fn two_tasks() -> Vec<Loaded> {
        ["a", "b"]
            .iter()
            .map(|id| {
                let mut item = loaded("");
                item.task.id = (*id).to_string();
                item
            })
            .collect()
    }

    fn run_of(id: &str, calls: usize, pass: bool) -> TaskOutcome {
        TaskOutcome {
            id: id.into(),
            title: "stale".into(),
            pass,
            oracle_calls: calls,
            call_budget: 99,
            checks: vec![CheckOutcome {
                name: "one".into(),
                pass,
                detail: String::new(),
            }],
            ..TaskOutcome::default()
        }
    }

    #[test]
    fn a_score_fails_a_missing_task_and_keeps_it_in_the_count() {
        let set = two_tasks();
        let report = score_runs(&set, &[run_of("a", 3, true)]).expect("scores");
        assert_eq!(report.mode, "model");
        assert_eq!((report.passed, report.total), (1, 2));
        let b = &report.tasks[1];
        assert!(!b.pass && b.error.as_deref().is_some_and(|e| e.contains("not run")));
        assert!(!report.meets_bar());
        let verdict = report.verdict();
        assert!(
            verdict.contains("score 50% (1 of 2), bar 80%: BELOW the bar; failing: b"),
            "{verdict}"
        );
    }

    #[test]
    fn a_pass_that_recorded_no_calls_fails() {
        let set = two_tasks();
        let report = score_runs(&set, &[run_of("a", 0, true), run_of("b", 1, true)]).expect("scores");
        assert!(!report.tasks[0].pass, "0 recorded calls on a pass fails");
        assert!(
            report.tasks[0]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("a pass recorded 0 calls")),
            "{:?}",
            report.tasks[0].error
        );
        assert!(report.tasks[1].pass, "1 call within budget passes");
        assert_eq!((report.passed, report.total), (1, 2));
    }

    #[test]
    fn a_score_applies_the_task_budget_not_the_report_budget() {
        let set = two_tasks();
        // TASK's budget is 5; the run report claims 99.
        let report = score_runs(&set, &[run_of("a", 6, true), run_of("b", 5, true)]).expect("scores");
        assert_eq!(report.tasks[0].call_budget, 5);
        assert!(!report.tasks[0].pass, "6 calls over a budget of 5 fails");
        assert!(
            report.tasks[0]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("budget"))
        );
        assert!(report.tasks[1].pass, "5 calls fit");
        assert_eq!(report.tasks[1].title, "Demo", "the title is the task's");
    }

    #[test]
    fn a_score_refuses_strangers_duplicates_and_partial_checks() {
        let set = two_tasks();
        assert!(score_runs(&set, &[run_of("zzz", 1, true)]).is_err());
        assert!(score_runs(&set, &[run_of("a", 1, true), run_of("a", 1, true)]).is_err());
        let mut partial = run_of("a", 1, true);
        partial.checks.clear();
        let report = score_runs(&set, &[partial]).expect("scores");
        assert!(
            !report.tasks[0].pass,
            "a report without the task's checks is not a pass"
        );
    }

    #[test]
    fn a_score_never_promotes_a_failed_check_or_task() {
        let set = two_tasks();
        let mut failed_check = run_of("a", 1, true);
        failed_check.checks[0].pass = false;
        let mut failed_task = run_of("b", 1, false);
        failed_task.checks[0].pass = true;
        let report = score_runs(&set, &[failed_check, failed_task]).expect("scores");
        assert_eq!(report.passed, 0, "both task and check verdicts must pass");
        assert!(report.tasks.iter().all(|task| !task.pass));
    }

    #[test]
    fn a_full_score_meets_the_bar_and_the_bar_is_eighty_percent() {
        assert!((PASS_BAR - 0.8).abs() < f64::EPSILON, "spec 23 § 8: at least 80%");
        let set = two_tasks();
        let report = score_runs(&set, &[run_of("a", 1, true), run_of("b", 5, true)]).expect("scores");
        assert!(report.meets_bar());
        assert!(
            report.verdict().ends_with("meets the bar; failing: none"),
            "{}",
            report.verdict()
        );
    }

    #[test]
    fn run_reports_round_trip_and_oracle_reports_are_refused() {
        let dir = regia_test_utils::unique_temp_dir("agent-bench-score");
        let check_only = Report::new("check-only", vec![run_of("a", 2, true)]);
        let text = serde_json::to_string(&check_only).expect("serializes");
        std::fs::write(dir.join("a.json"), &text).expect("writes");
        let runs = read_runs(&dir).expect("reads");
        assert_eq!(runs, check_only.tasks);
        let oracle = Report::new("oracle", vec![run_of("b", 2, true)]);
        std::fs::write(
            dir.join("b.json"),
            serde_json::to_string(&oracle).expect("serializes"),
        )
        .expect("writes");
        let err = read_runs(&dir).expect_err("an oracle report is no model run");
        assert!(format!("{err:#}").contains("check-only"), "{err:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The shipped set, read from the repository.
    fn shipped() -> Vec<Loaded> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../bench/agent_tasks");
        load_dir(&dir).expect("bench/agent_tasks loads")
    }

    #[test]
    fn the_shipped_set_has_25_sound_tasks() {
        let set = shipped();
        let feature = set.iter().filter(|l| l.task.kind == v2::KIND_FEATURE).count();
        let capstone = set.iter().filter(|l| l.task.kind == v2::KIND_CAPSTONE).count();
        assert_eq!(
            feature, TASK_COUNT,
            "spec 23 § 8 asks for 25 single-feature tasks"
        );
        assert_eq!(capstone, 2, "collect-the-coins and door-and-key");
        let ids: Vec<&str> = set.iter().map(|l| l.task.id.as_str()).collect();
        let mut unique = ids.clone();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "ids are unique");
        assert!(ids.contains(&"collect-the-coins"));
        assert!(ids.contains(&"door-and-key"));
        assert!(!ids.contains(&"timed-platforms"));
        for item in &set {
            let task = &item.task;
            if task.kind == v2::KIND_CAPSTONE {
                assert_eq!(task.format_version, TASK_FORMAT_VERSION, "{}", task.id);
                assert!(task.time_budget_s.is_some(), "{}", task.id);
                assert!(
                    task.setup.calls.is_empty(),
                    "{}: a capstone starts blank",
                    task.id
                );
            } else {
                assert_eq!(task.format_version, 1, "{} stays a v1 file", task.id);
                assert!(task.time_budget_s.is_none(), "{}", task.id);
            }
            assert!(!item.oracle.is_empty(), "{}: an oracle has calls", task.id);
            assert!(
                item.oracle.len() <= task.call_budget as usize,
                "{}: the oracle ({} calls) fits the budget ({})",
                task.id,
                item.oracle.len(),
                task.call_budget
            );
            // A task whose setup and checks use variables only uses ones something binds.
            let mut bound: Vec<&str> = Vec::new();
            for call in &task.setup.calls {
                bound.extend(call.save.keys().map(String::as_str));
            }
            for step in &item.oracle {
                for name in referenced(&step.params) {
                    assert!(
                        bound.contains(&name.as_str()),
                        "{}: oracle uses unbound ${name}",
                        task.id
                    );
                }
                bound.extend(step.save.keys().map(String::as_str));
            }
            for check in &task.checks {
                for name in referenced(&check.params) {
                    assert!(
                        task.setup.calls.iter().any(|c| c.save.contains_key(&name)),
                        "{}: check {:?} uses ${name}, which the setup does not save",
                        task.id,
                        check.name
                    );
                }
            }
        }
    }

    /// The `$name` variables a JSON value mentions.
    fn referenced(value: &Value) -> Vec<String> {
        match value {
            Value::String(s) => s
                .strip_prefix('$')
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .into_iter()
                .collect(),
            Value::Array(items) => items.iter().flat_map(referenced).collect(),
            Value::Object(map) => map.values().flat_map(referenced).collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn the_shipped_set_spans_every_area() {
        let set = shipped();
        for area in FEATURE_AREAS {
            let n = set
                .iter()
                .filter(|l| l.task.features.iter().any(|f| f == area))
                .count();
            assert!(n >= 1, "no task exercises {area}");
        }
        for target in targets::TARGETS {
            assert!(
                set.iter().any(|l| l.task.setup.target == target.name),
                "no task uses the target {}",
                target.name
            );
        }
    }

    #[test]
    fn the_shipped_checks_use_known_predicate_shapes() {
        // Every check names a method the protocol schema has.
        for item in shipped() {
            for check in &item.task.checks {
                assert!(
                    regia_agent::schema::method(&check.method).is_some(),
                    "{}: check {:?} calls unknown method {}",
                    item.task.id,
                    check.name,
                    check.method
                );
            }
            for call in item.task.setup.calls.iter().chain(&item.oracle) {
                assert!(
                    regia_agent::schema::method(&call.method).is_some(),
                    "{}: unknown method {}",
                    item.task.id,
                    call.method
                );
            }
        }
    }

    /// The newest recorded model score in `bench/agent_scores/` (file names sort by date).
    fn recorded_score() -> (PathBuf, Value) {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../bench/agent_scores");
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.extension().is_some_and(|x| x == "json"))
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        let Some(path) = files.pop() else {
            panic!("no recorded model score in {}", dir.display());
        };
        let text = std::fs::read_to_string(&path).expect("the score file reads");
        let value: Value = serde_json::from_str(&text).expect("the score file is JSON");
        (path, value)
    }

    #[test]
    fn agent_benchmark_score_is_recorded() {
        let (path, record) = recorded_score();
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        // `<YYYY-MM-DD>-<model>`: the date of the run and the model that ran it.
        let (date, model) = name.split_at(name.len().min(10));
        assert!(
            date.len() == 10
                && date.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 {
                    b == b'-'
                } else {
                    b.is_ascii_digit()
                })
                && model.len() > 1
                && model.starts_with('-'),
            "{}: name the file <YYYY-MM-DD>-<model>.json",
            path.display()
        );
        assert_eq!(
            record["format_version"],
            json!(1),
            "the checked-in model record stays a v1 score"
        );
        assert_eq!(
            record["mode"],
            json!("model"),
            "a score is a model run, not an oracle run"
        );
        let set = shipped();
        let rows = record["tasks"].as_array().expect("tasks");
        let ids: Vec<&str> = rows.iter().filter_map(|t| t["id"].as_str()).collect();
        let feature_ids: Vec<&str> = set
            .iter()
            .filter(|l| l.task.kind == v2::KIND_FEATURE)
            .map(|l| l.task.id.as_str())
            .collect();
        assert_eq!(
            ids, feature_ids,
            "the v1 score covers exactly the single-feature set, none dropped"
        );
        let mut passed = 0;
        let features: Vec<&Loaded> = set.iter().filter(|l| l.task.kind == v2::KIND_FEATURE).collect();
        for (row, item) in rows.iter().zip(&features) {
            let task = &item.task;
            assert_eq!(row["call_budget"], json!(task.call_budget), "{}: budget", task.id);
            let checks = row["checks"].as_array().cloned().unwrap_or_default();
            if row["pass"] == json!(true) {
                passed += 1;
                assert!(row.get("error").is_none(), "{}: a pass has no error", task.id);
                let calls = row["oracle_calls"].as_u64().unwrap_or(u64::MAX);
                assert!(
                    calls >= 1 && calls <= u64::from(task.call_budget),
                    "{}: a pass used {calls} calls, budget {}",
                    task.id,
                    task.call_budget
                );
                let names: Vec<&str> = checks.iter().filter_map(|c| c["name"].as_str()).collect();
                let wanted: Vec<&str> = task.checks.iter().map(|c| c.name.as_str()).collect();
                assert_eq!(names, wanted, "{}: a pass ran every check", task.id);
                assert!(checks.iter().all(|c| c["pass"] == json!(true)), "{}", task.id);
            }
        }
        assert_eq!(record["passed"], json!(passed));
        assert_eq!(record["total"], json!(TASK_COUNT));
        let rate = record["success_rate"].as_f64().unwrap_or(-1.0);
        assert!(
            (rate - passed as f64 / TASK_COUNT as f64).abs() < 1e-9,
            "success_rate {rate}"
        );
        let failing: Vec<&str> = rows
            .iter()
            .filter(|t| t["pass"] != json!(true))
            .filter_map(|t| t["id"].as_str())
            .collect();
        eprintln!(
            "{}: {passed} of {TASK_COUNT} ({:.0}%), failing: {}",
            path.display(),
            rate * 100.0,
            if failing.is_empty() {
                "none".to_string()
            } else {
                failing.join(", ")
            }
        );
    }

    #[test]
    fn the_fingerprint_names_every_predicate() {
        let f = task_schema_fingerprint();
        for kind in [
            "equals",
            "count_range",
            "within_distance",
            "image_differs",
            "pixel_region",
        ] {
            assert!(f.contains(kind), "{kind}");
        }
    }

    #[test]
    fn a_v2_capstone_parses_and_an_unknown_field_is_refused() {
        let text = r#"
format_version = 2
id = "demo"
title = "Demo"
prompt = "Do the thing."
features = ["scene"]
crates = ["regia_agent"]
call_budget = 5
kind = "capstone"
time_budget_s = 120

[setup]
target = "scene"

[[check]]
name = "mark"
method = "scene.query_entities"
params = { name = "Mark" }
pointer = "/count"
expect = { kind = "equals", value = 1 }

[[check]]
name = "ink"
method = "scene.query_entities"
pointer = ""
expect = { kind = "pixel_region", region = { normalized = [0.0, 0.0, 0.5, 0.5] }, background = [0, 0, 0], tolerance = 8, min_fraction = 0.01 }
"#;
        let task = parse_task(text, Some("demo")).expect("v2 parses");
        assert_eq!(task.kind, v2::KIND_CAPSTONE);
        assert_eq!(task.time_budget_s, Some(120));
        assert!(matches!(
            task.checks[1].expect,
            Predicate::PixelRegion { min_fraction, .. } if (min_fraction - 0.01).abs() < 1e-9
        ));
        assert!(parse_task(&format!("{text}\nextra = 1\n"), None).is_err());
        let bad_kind = text.replace("kind = \"capstone\"", "kind = \"boss\"");
        assert!(parse_task(&bad_kind, None).is_err());
        let zero_budget = text.replace("time_budget_s = 120", "time_budget_s = 0");
        assert!(parse_task(&zero_budget, None).is_err());
    }

    #[test]
    fn capstones_do_not_move_the_single_feature_bar() {
        let mut set = two_tasks();
        set[1].task.kind = v2::KIND_CAPSTONE.to_string();
        set[1].task.format_version = TASK_FORMAT_VERSION;
        let report = score_runs(&set, &[run_of("a", 1, false), run_of("b", 1, true)]).expect("scores");
        assert_eq!(report.feature_total, Some(1));
        assert_eq!(report.feature_passed, Some(0));
        assert_eq!(report.capstone_total, Some(1));
        assert_eq!(report.capstone_passed, Some(1));
        assert!(!report.meets_bar(), "the bar is the single-feature rate");
        let verdict = report.verdict();
        assert!(verdict.contains("capstones"), "{verdict}");
        let mut passed = two_tasks();
        passed[1].task.kind = v2::KIND_CAPSTONE.to_string();
        let report = score_runs(&passed, &[run_of("a", 1, true), run_of("b", 1, false)]).expect("scores");
        assert!(
            report.meets_bar(),
            "one passing feature task meets the bar even when the capstone fails"
        );
    }

    #[test]
    fn migration_sources_name_v1() {
        assert_eq!(task_migration_sources(), vec![1]);
        assert_eq!(TASK_FORMAT_VERSION, 2);
        assert_eq!(REPORT_FORMAT_VERSION, 2);
    }

    /// The committed `agent-task` row is version 2 and the BLAKE3 of [`task_schema_fingerprint`].
    #[test]
    fn the_committed_agent_task_hash_matches_the_fingerprint() {
        let live = blake3::hash(task_schema_fingerprint().as_bytes())
            .to_hex()
            .to_string();
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/formats/format-hashes.ron");
        let text = std::fs::read_to_string(&path).expect("format-hashes.ron reads");
        let start = text.find("\"agent-task\":").expect("agent-task entry");
        let end = (start + 220).min(text.len());
        let window = &text[start..end];
        assert!(
            window.contains("version: 2"),
            "agent-task must be version 2; live hash {live}\n{window}"
        );
        assert!(
            window.contains(&live),
            "docs/formats/format-hashes.ron agent-task hash must be {live}\n{window}"
        );
    }
}
