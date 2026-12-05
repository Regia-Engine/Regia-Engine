// SPDX-License-Identifier: MPL-2.0
//! `mac-pass`: the macOS pass of the budget matrix's `mac-m5` rows as one command (gap G-03,
//! ADR-10542; book `user-guide/macos.md`).
//!
//! Until this command the Mac pass was a hand-run shell procedure, and its rows were a hand
//! list. Run on the Mac (testing only, ADR-264: no Apple account, no signing, no package), it
//! does, in order ([`STEPS`]):
//!
//! 1. `build`: the release `regia`, `regia-editor` and `showcase` binaries;
//! 2. `window`: the showcase windowed at Desktop Low, its frame times from
//!    `telemetry.get_last_summary` (needs an unlocked console with the display on: the pass checks
//!    the lock first and records the row as not measured when it is locked);
//! 3. `first-frame`: the editor launched `--editor-runs` times on a new project, launch to the first
//!    `agent.hello` answer (the first run is the cold one);
//! 4. `memory`: the headless showcase's `seeing.memory_report` `rss_bytes`;
//! 5. `bench`: `regia bench synthetic_atrium` headless at 1920x1080, Desktop High.
//!
//! The windowed step runs right after the build because the console locks over a long pass (the
//! rc5 pass lost its window rows that way). Each row of [`ROWS`] gets one verdict in
//! `budgets.json` and `budgets.tsv` (the `android-pass` shape, plus `metric`, `step` and
//! `command`): `pass` or `fail` against its bar, `recorded` for an informational row with no bar,
//! `not_measured` with the reason. `--dry-run` prints the steps with their exact commands and
//! writes only the two verdict files with every slot `not_measured`; it builds and launches
//! nothing, so it is the Linux test. `--read <budgets.json>` prints a verdict anywhere.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use regia_agent::client::Client;
use serde_json::{Value, json};

/// Version of the `budgets.json` this pass writes; `--read` refuses any other.
pub const SCHEMA: u64 = 1;

/// The budget matrix device these rows belong to (`docs/perf-budgets.md`).
pub const DEVICE: &str = "mac-m5";

/// The showcase scene the window and memory steps load, relative to the repository root.
pub const SHOWCASE_SCENE: &str = "samples/showcase/example_scene";

/// The `regia bench` scene of the frame row (the matrix's "atrium").
pub const BENCH_SCENE: &str = "synthetic_atrium";

/// One step of the pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Build the release binaries.
    Build,
    /// The showcase windowed at Desktop Low.
    Window,
    /// Editor launch to the first agent answer.
    FirstFrame,
    /// The headless showcase's resident memory.
    Memory,
    /// `regia bench` headless.
    Bench,
}

/// The steps in the order they run.
pub const STEPS: [Step; 5] = [
    Step::Build,
    Step::Window,
    Step::FirstFrame,
    Step::Memory,
    Step::Bench,
];

impl Step {
    /// The name `--only` takes and the dry run prints.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Window => "window",
            Self::FirstFrame => "first-frame",
            Self::Memory => "memory",
            Self::Bench => "bench",
        }
    }

    /// The step named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        STEPS.into_iter().find(|step| step.name() == name.trim())
    }
}

/// One verdict slot: a row of the budget matrix this pass measures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Row {
    /// The matrix row id (`mac-m5.memory`).
    pub id: &'static str,
    /// The matrix metric (`frame`, `first-frame`, `memory`).
    pub metric: &'static str,
    /// The step that measures it.
    pub step: Step,
    /// The bar, in `unit`; `None` for an informational row (verdict `recorded`).
    pub limit: Option<f64>,
    /// Unit of `limit` and the measured value.
    pub unit: &'static str,
    /// What the measured value is.
    pub what: &'static str,
}

/// The rows of gap G-03 (`mac-m5.frame.*`, `mac-m5.first-frame`, `mac-m5.memory`). The bars are
/// `docs/06-testing-and-ci.md` § 4's (cold start ≤ 3 s, sample memory ≤ 1.5 GB RSS); the frame
/// rows have none on macOS (master-plan § 5.1: trend only).
pub const ROWS: [Row; 4] = [
    Row {
        id: "mac-m5.frame.bench_high",
        metric: "frame",
        step: Step::Bench,
        limit: None,
        unit: "ms",
        what: "regia bench synthetic_atrium 1920x1080 Desktop High, wall p50",
    },
    Row {
        id: "mac-m5.frame.window_low",
        metric: "frame",
        step: Step::Window,
        limit: None,
        unit: "ms",
        what: "showcase windowed Desktop Low, frame p50 of the last telemetry summary",
    },
    Row {
        id: "mac-m5.first-frame",
        metric: "first-frame",
        step: Step::FirstFrame,
        limit: Some(3000.0),
        unit: "ms",
        what: "editor launch to the first agent.hello answer, slowest run (the cold one)",
    },
    Row {
        id: "mac-m5.memory",
        metric: "memory",
        step: Step::Memory,
        limit: Some(1500.0),
        unit: "MB",
        what: "headless showcase seeing.memory_report rss_bytes",
    },
];

/// A row's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Measured and within the bar.
    Pass,
    /// Measured over the bar, or the step failed.
    Fail,
    /// Measured; the row is informational (no bar).
    Recorded,
    /// No number (dry run, step not selected, console locked, ...): see the detail.
    NotMeasured,
}

impl Verdict {
    /// The name in `budgets.json` and `budgets.tsv`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Recorded => "recorded",
            Self::NotMeasured => "not_measured",
        }
    }

    /// The verdict named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Pass, Self::Fail, Self::Recorded, Self::NotMeasured]
            .into_iter()
            .find(|v| v.name() == name)
    }
}

/// What a step produced for one row.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// A number, in the row's unit, and the numbers behind it in words.
    Measured(f64, String),
    /// The step ran and failed (a crash, a timeout, no answer): the row fails.
    Failed(String),
    /// The step did not run or could not measure: the reason.
    NotRun(String),
}

/// One row's verdict.
#[derive(Debug, Clone, PartialEq)]
pub struct RowResult {
    /// The row.
    pub row: Row,
    /// The measured value, in the row's unit.
    pub measured: Option<f64>,
    /// The verdict.
    pub verdict: Verdict,
    /// The numbers or the reason in words.
    pub detail: String,
}

/// Judges `outcome` against `row`'s bar.
#[must_use]
pub fn judge(row: Row, outcome: Outcome) -> RowResult {
    let (measured, verdict, detail) = match outcome {
        Outcome::Measured(value, detail) => {
            let verdict = match row.limit {
                None => Verdict::Recorded,
                Some(limit) if value <= limit => Verdict::Pass,
                Some(_) => Verdict::Fail,
            };
            (Some(value), verdict, detail)
        }
        Outcome::Failed(why) => (None, Verdict::Fail, why),
        Outcome::NotRun(why) => (None, Verdict::NotMeasured, why),
    };
    RowResult {
        row,
        measured,
        verdict,
        detail,
    }
}

/// The release binaries the pass runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bins {
    /// `regia`.
    pub regia: PathBuf,
    /// `regia-editor`.
    pub editor: PathBuf,
    /// `showcase`.
    pub showcase: PathBuf,
}

impl Bins {
    /// The binaries in `dir`.
    #[must_use]
    pub fn in_dir(dir: &Path) -> Self {
        let exe = |name: &str| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        Self {
            regia: exe("regia"),
            editor: exe("regia-editor"),
            showcase: exe("showcase"),
        }
    }
}

/// Where the pass's files go, per step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The repository root (the commands' working directory).
    pub root: PathBuf,
    /// The output folder.
    pub out: PathBuf,
    /// The binaries.
    pub bins: Bins,
}

impl Layout {
    /// The windowed showcase's project directory (agent endpoint, summaries).
    #[must_use]
    pub fn window_dir(&self) -> PathBuf {
        self.out.join("window-low")
    }

    /// The folder holding the editor's new project.
    #[must_use]
    pub fn editor_dir(&self) -> PathBuf {
        self.out.join("editor")
    }

    /// The editor's project (`regia new proj` creates `proj` in [`Layout::editor_dir`]).
    #[must_use]
    pub fn editor_project(&self) -> PathBuf {
        self.editor_dir().join("proj")
    }

    /// The headless showcase's project directory.
    #[must_use]
    pub fn memory_dir(&self) -> PathBuf {
        self.out.join("memory")
    }

    /// The bench report.
    #[must_use]
    pub fn bench_json(&self) -> PathBuf {
        self.out.join("bench").join("bench.json")
    }
}

/// A command line: the program and its arguments.
pub type Argv = Vec<String>;

fn argv(program: &Path, args: &[&str]) -> Argv {
    std::iter::once(program.display().to_string())
        .chain(args.iter().map(|a| (*a).to_owned()))
        .collect()
}

fn path_arg(path: &Path) -> String {
    path.display().to_string()
}

/// The build command (`cargo build --release --locked` of the three packages).
#[must_use]
pub fn build_argv() -> Argv {
    [
        "cargo",
        "build",
        "--release",
        "--locked",
        "-p",
        "regia_cli",
        "-p",
        "regia_editor",
        "-p",
        "showcase",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// The windowed showcase at Desktop Low.
#[must_use]
pub fn window_argv(layout: &Layout) -> Argv {
    let mut out = argv(&layout.bins.showcase, &[]);
    out.push(path_arg(&layout.root.join(SHOWCASE_SCENE)));
    out.extend(
        [
            "--window",
            "--plain",
            "--gpu-timing",
            "--render-profile",
            "DesktopLow",
            "--project-dir",
        ]
        .map(str::to_owned),
    );
    out.push(path_arg(&layout.window_dir()));
    out
}

/// `regia new proj --path <editor dir>`.
#[must_use]
pub fn new_project_argv(layout: &Layout) -> Argv {
    let mut out = argv(&layout.bins.regia, &["new", "proj", "--path"]);
    out.push(path_arg(&layout.editor_dir()));
    out
}

/// The editor on the new project, with `--normal-mode`: two unfinished starts in a row (a run
/// this pass or an earlier one had to kill) turn on the editor's safe mode, which starts no agent
/// listener, and the row would then fail for a reason that is not the launch time. The editor's
/// own smoke run restarts with the same flag.
#[must_use]
pub fn editor_argv(layout: &Layout) -> Argv {
    let mut out = argv(&layout.bins.editor, &["--project"]);
    out.push(path_arg(&layout.editor_project()));
    out.push("--normal-mode".to_owned());
    out
}

/// The headless showcase of the memory row (640x360, as the earlier passes measured it).
#[must_use]
pub fn memory_argv(layout: &Layout) -> Argv {
    let mut out = argv(&layout.bins.showcase, &[]);
    out.push(path_arg(&layout.root.join(SHOWCASE_SCENE)));
    out.extend(["--size", "640x360", "--plain", "--project-dir"].map(str::to_owned));
    out.push(path_arg(&layout.memory_dir()));
    out
}

/// `regia bench` of the frame row; its stdout is the JSON report.
#[must_use]
pub fn bench_argv(layout: &Layout) -> Argv {
    argv(
        &layout.bins.regia,
        &[
            "bench",
            BENCH_SCENE,
            "--size",
            "1920x1080",
            "--preset",
            "desktop-high",
            "--json",
        ],
    )
}

/// Timing options of the launched apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Editor launches (the first is the cold one).
    pub editor_runs: u32,
    /// Seconds the windowed showcase runs before the first summary is read.
    pub window_warm_secs: u32,
    /// Telemetry summaries read from the windowed showcase (one about every 10 s).
    pub window_summaries: u32,
}

/// What a step does, as the dry run prints it: its command lines, then its agent calls in words.
#[must_use]
pub fn step_plan(step: Step, layout: &Layout, timing: Timing) -> Vec<String> {
    let line = |argv: &Argv| format!("$ {}", argv.join(" "));
    match step {
        Step::Build => vec![line(&build_argv())],
        Step::Window => vec![
            "check: the console is unlocked (ioreg -n Root -d1: CGSSessionScreenIsLocked, IOConsoleLocked), else the row is not measured".into(),
            line(&window_argv(layout)),
            format!(
                "agent: agent.hello until it answers (180 s), wait {} s, telemetry.get_last_summary x{} (every 10.5 s), seeing.memory_report, quit.request",
                timing.window_warm_secs, timing.window_summaries
            ),
        ],
        Step::FirstFrame => vec![
            line(&new_project_argv(layout)),
            format!(
                "{} x{}: launch to the first agent.hello answer (120 s), then quit.request",
                line(&editor_argv(layout)),
                timing.editor_runs
            ),
        ],
        Step::Memory => vec![
            line(&memory_argv(layout)),
            "agent: agent.hello until it answers (120 s), play.wait_until Time.frame >= 30, seeing.memory_report, quit.request"
                .into(),
        ],
        Step::Bench => vec![format!(
            "{} > {}",
            line(&bench_argv(layout)),
            layout.bench_json().display()
        )],
    }
}

/// The dry run's text: every step with its commands and the slots it fills, then the slots.
#[must_use]
pub fn dry_run_text(layout: &Layout, timing: Timing, steps: &[Step]) -> String {
    let mut out = format!(
        "mac-pass dry run: {} steps, {} verdict slots (device {DEVICE}); nothing is built or launched\n",
        steps.len(),
        ROWS.len()
    );
    for (i, step) in steps.iter().enumerate() {
        let _ = writeln!(out, "\n{}. {}", i + 1, step.name());
        for line in step_plan(*step, layout, timing) {
            let _ = writeln!(out, "   {line}");
        }
        for row in ROWS.iter().filter(|r| r.step == *step) {
            let _ = writeln!(out, "   -> slot {}", row.id);
        }
    }
    out.push_str("\nverdict slots:\n");
    for row in &ROWS {
        let bar = row
            .limit
            .map_or_else(|| "informational".to_owned(), |l| format!("<= {l} {}", row.unit));
        let _ = writeln!(
            out,
            "  {:<26} {:<12} step {:<12} bar {bar}",
            row.id,
            row.metric,
            row.step.name()
        );
    }
    out
}

/// The command a row's step runs, for `budgets.json`.
fn row_command(row: Row, layout: &Layout) -> String {
    match row.step {
        Step::Build => build_argv().join(" "),
        Step::Window => window_argv(layout).join(" "),
        Step::FirstFrame => editor_argv(layout).join(" "),
        Step::Memory => memory_argv(layout).join(" "),
        Step::Bench => bench_argv(layout).join(" "),
    }
}

/// How many results have `verdict`.
#[must_use]
pub fn count(results: &[RowResult], verdict: Verdict) -> usize {
    results.iter().filter(|r| r.verdict == verdict).count()
}

/// `budgets.json`: the `android-pass` shape (`budget`, `limit`, `unit`, `measured`, `verdict`,
/// `detail` per row) plus `metric`, `step` and `command`, and the pass's header.
#[must_use]
pub fn report_json(results: &[RowResult], layout: &Layout, header: &Value) -> Value {
    json!({
        "schema": SCHEMA,
        "tool": "mac-pass",
        "device": DEVICE,
        "header": header,
        "pass": count(results, Verdict::Pass),
        "fail": count(results, Verdict::Fail),
        "recorded": count(results, Verdict::Recorded),
        "not_measured": count(results, Verdict::NotMeasured),
        "rows": results.iter().map(|r| json!({
            "budget": r.row.id,
            "metric": r.row.metric,
            "step": r.row.step.name(),
            "limit": r.row.limit,
            "unit": r.row.unit,
            "measured": r.measured,
            "verdict": r.verdict.name(),
            "detail": r.detail,
            "what": r.row.what,
            "command": row_command(r.row, layout),
        })).collect::<Vec<_>>(),
    })
}

/// The header of `budgets.tsv`.
pub const TSV_HEADER: &str = "budget\tlimit\tunit\tmeasured\tverdict";

/// `budgets.tsv`.
#[must_use]
pub fn report_tsv(results: &[RowResult]) -> String {
    let mut out = format!("{TSV_HEADER}\n");
    for r in results {
        let limit = r.row.limit.map_or_else(|| "-".to_owned(), |l| format!("{l:.2}"));
        let measured = r.measured.map_or_else(|| "-".to_owned(), |v| format!("{v:.2}"));
        let _ = writeln!(
            out,
            "{}\t{limit}\t{}\t{measured}\t{}",
            r.row.id,
            r.row.unit,
            r.verdict.name()
        );
    }
    out
}

/// Overall status of a `budgets.json`: `fail` when a row failed, `not_measured` when a row has no
/// number, else `pass` (passed and recorded rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Every row passed or was recorded.
    Pass,
    /// A row has no number.
    Incomplete,
    /// A row failed.
    Fail,
}

/// The verdict text of a `budgets.json` (`--read` and the end of a run) and its status. Refuses a
/// file of another schema or tool, a row with an unknown verdict, and a file that lacks one of
/// [`ROWS`].
#[must_use]
pub fn read_verdict(report: &Value) -> (Status, String) {
    if report.get("schema").and_then(Value::as_u64) != Some(SCHEMA)
        || report.get("tool").and_then(Value::as_str) != Some("mac-pass")
    {
        return (
            Status::Fail,
            format!("mac-pass verdict: FAIL\n  not a schema {SCHEMA} mac-pass budgets.json\n"),
        );
    }
    let rows = report
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut problems = Vec::new();
    let mut lines = String::new();
    let (mut failed, mut missing) = (false, false);
    for want in &ROWS {
        let Some(row) = rows.iter().find(|r| r["budget"].as_str() == Some(want.id)) else {
            problems.push(format!("row {} is missing", want.id));
            continue;
        };
        let verdict = row["verdict"].as_str().and_then(Verdict::parse);
        let measured = row["measured"]
            .as_f64()
            .map_or_else(|| "not measured".to_owned(), |v| format!("{v:.2} {}", want.unit));
        let detail = row["detail"].as_str().unwrap_or("");
        match verdict {
            Some(Verdict::Fail) => failed = true,
            Some(Verdict::NotMeasured) => missing = true,
            Some(Verdict::Pass | Verdict::Recorded) => {}
            None => problems.push(format!(
                "row {} has an unknown verdict {}",
                want.id, row["verdict"]
            )),
        }
        let word = verdict.map_or("?", |v| match v {
            Verdict::Pass => "PASS",
            Verdict::Fail => "FAIL",
            Verdict::Recorded => "RECORDED",
            Verdict::NotMeasured => "NOT MEASURED",
        });
        let _ = writeln!(lines, "  {}: {word} ({measured}; {detail})", want.id);
    }
    let status = if failed || !problems.is_empty() {
        Status::Fail
    } else if missing {
        Status::Incomplete
    } else {
        Status::Pass
    };
    let label = match status {
        Status::Pass => "PASS",
        Status::Incomplete => "INCOMPLETE",
        Status::Fail => "FAIL",
    };
    let mut text = format!("mac-pass verdict: {label}\n{lines}");
    for problem in problems {
        let _ = writeln!(text, "  problem: {problem}");
    }
    (status, text)
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// The bench row from `regia bench --json`: the atrium's wall p50, with p95, p99, fps and the
/// backend in words. A report with `ok: false` or no atrium row is a failure.
#[must_use]
pub fn bench_outcome(report: &Value) -> Outcome {
    if report.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = report["code"].as_str().unwrap_or("no code");
        let message = report["message"].as_str().unwrap_or("");
        return Outcome::Failed(
            format!("regia bench refused or failed: {code} {message}")
                .trim_end()
                .to_owned(),
        );
    }
    let Some(scene) = report["scenes"]
        .as_array()
        .and_then(|scenes| scenes.iter().find(|s| s["id"].as_str() == Some(BENCH_SCENE)))
    else {
        return Outcome::Failed(format!("the bench report has no {BENCH_SCENE} row"));
    };
    let Some(p50) = scene.pointer("/wall_ms/p50").and_then(Value::as_f64) else {
        return Outcome::Failed(format!("the {BENCH_SCENE} row has no wall_ms.p50"));
    };
    let num = |p: &str| {
        scene
            .pointer(p)
            .and_then(Value::as_f64)
            .map_or("?".to_owned(), |v| format!("{v}"))
    };
    Outcome::Measured(
        p50,
        format!(
            "wall p50 {p50} / p95 {} / p99 {} ms, fps p50 {}, backend {}, adapter {}",
            num("/wall_ms/p95"),
            num("/wall_ms/p99"),
            num("/fps_p50"),
            report
                .pointer("/adapter/backend")
                .and_then(Value::as_str)
                .unwrap_or("?"),
            report
                .pointer("/adapter/name")
                .and_then(Value::as_str)
                .unwrap_or("?"),
        ),
    )
}

/// The window row from the `telemetry.get_last_summary` answers: the last one with frames. Its
/// frame p50, with p95, p99, max, GPU mean and the bound in words.
#[must_use]
pub fn window_outcome(answers: &[Value]) -> Outcome {
    let Some(summary) = answers
        .iter()
        .rev()
        .filter_map(|a| a.get("summary"))
        .find(|s| s["frames"].as_f64().unwrap_or(0.0) > 0.0)
    else {
        return Outcome::Failed(format!(
            "no telemetry summary with frames in {} answers",
            answers.len()
        ));
    };
    let Some(p50) = summary.pointer("/frame_ms/p50").and_then(Value::as_f64) else {
        return Outcome::Failed("the telemetry summary has no frame_ms.p50".into());
    };
    let num = |p: &str| {
        summary
            .pointer(p)
            .and_then(Value::as_f64)
            .map_or("?".to_owned(), |v| format!("{v}"))
    };
    Outcome::Measured(
        p50,
        format!(
            "frame p50 {p50} / p95 {} / p99 {} / max {} ms over {} frames in {} s, gpu mean {} ms, bound {}",
            num("/frame_ms/p95"),
            num("/frame_ms/p99"),
            num("/frame_ms/max"),
            num("/frames"),
            num("/window_s"),
            num("/gpu_ms/mean"),
            summary["bound"].as_str().unwrap_or("?"),
        ),
    )
}

/// The first-frame row from each editor launch's time to the first agent answer (`Err` = why the
/// launch failed). Every launch must answer; the measured value is the slowest (the cold run).
#[must_use]
pub fn first_frame_outcome(runs: &[Result<u64, String>]) -> Outcome {
    if runs.is_empty() {
        return Outcome::NotRun("no editor launch was asked for (--editor-runs 0)".into());
    }
    let mut times = Vec::new();
    for (i, run) in runs.iter().enumerate() {
        match run {
            Ok(ms) => times.push(*ms),
            Err(why) => return Outcome::Failed(format!("editor run {}: {why}", i + 1)),
        }
    }
    let words: Vec<String> = times.iter().map(u64::to_string).collect();
    let slowest = times.iter().copied().max().unwrap_or(0);
    Outcome::Measured(
        slowest as f64,
        format!("launch to agent up {} ms (first run cold)", words.join(" / ")),
    )
}

/// The memory row from a `seeing.memory_report` answer: `rss_bytes` (or `process.rss_bytes`) in
/// MB (10^6 bytes), with the peak and the backend in words. `null` (an OS query that failed) is
/// not measured.
#[must_use]
pub fn memory_outcome(report: &Value) -> Outcome {
    let rss = report
        .get("rss_bytes")
        .or_else(|| report.pointer("/process/rss_bytes"))
        .and_then(Value::as_f64);
    let Some(rss) = rss else {
        return Outcome::NotRun("seeing.memory_report has no rss_bytes (null: the OS query failed)".into());
    };
    let peak = report
        .get("peak_rss_bytes")
        .or_else(|| report.pointer("/process/rss_peak_bytes"))
        .and_then(Value::as_f64);
    Outcome::Measured(
        round2(rss / 1e6),
        format!(
            "rss_bytes {rss:.0}, peak {}, backend {}",
            peak.map_or("?".to_owned(), |p| format!("{p:.0}")),
            report["backend"].as_str().unwrap_or("?")
        ),
    )
}

/// The `ioreg -n Root -d1` keys that say the console is locked: the screen lock of the console
/// session (inside the `IOConsoleUsers` dictionary, printed `"CGSSessionScreenIsLocked"=Yes` in the
/// middle of a line) and the registry's own `"IOConsoleLocked" = Yes`.
const LOCK_KEYS: [&str; 2] = ["\"CGSSessionScreenIsLocked\"", "\"IOConsoleLocked\""];

/// Whether `ioreg -n Root -d1` output says the console is locked: any `LOCK_KEYS` key followed
/// by `=` and `Yes`, wherever it is on a line and with or without spaces around the `=`.
#[must_use]
pub fn console_locked(ioreg: &str) -> bool {
    LOCK_KEYS.iter().any(|key| {
        ioreg.match_indices(key).any(|(at, _)| {
            ioreg[at + key.len()..]
                .trim_start()
                .strip_prefix('=')
                .is_some_and(|value| value.trim_start().starts_with("Yes"))
        })
    })
}

/// Command-line options of `cargo xtask mac-pass`.
#[derive(clap::Args, Debug, Clone)]
pub struct Args {
    /// Print the steps with their commands and write the verdict slots (all not measured); build
    /// and launch nothing. Runs on any host.
    #[arg(long)]
    dry_run: bool,
    /// Print the verdict of an existing `budgets.json` and exit (no Mac needed).
    #[arg(long, value_name = "BUDGETS_JSON")]
    read: Option<PathBuf>,
    /// Output folder (default `docs/evidence/mac/<UTC date>`; `target/mac-pass/dry-run` for
    /// `--dry-run`).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Folder of the release binaries (default `<target dir>/release`).
    #[arg(long)]
    bin_dir: Option<PathBuf>,
    /// Use the binaries already in the bin folder.
    #[arg(long)]
    skip_build: bool,
    /// Run only these steps (comma-separated: build, window, first-frame, memory, bench). The rows
    /// of the others are not measured.
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// Editor launches of the first-frame row (the first is the cold one).
    #[arg(long, default_value_t = 3)]
    editor_runs: u32,
    /// Seconds the windowed showcase runs before its first summary is read.
    #[arg(long, default_value_t = 20)]
    window_warm_secs: u32,
    /// Telemetry summaries read from the windowed showcase.
    #[arg(long, default_value_t = 3)]
    window_summaries: u32,
    /// Run on a host that is not macOS (to try the harness; the rows are then not the Mac's).
    #[arg(long)]
    any_host: bool,
}

impl Args {
    fn timing(&self) -> Timing {
        Timing {
            editor_runs: self.editor_runs,
            window_warm_secs: self.window_warm_secs,
            window_summaries: self.window_summaries.max(1),
        }
    }

    /// The selected steps, in run order. `--skip-build` drops the build.
    fn steps(&self) -> Result<Vec<Step>> {
        let mut chosen = Vec::new();
        for name in &self.only {
            match Step::parse(name) {
                Some(step) => chosen.push(step),
                None => {
                    let known: Vec<&str> = STEPS.iter().map(|s| s.name()).collect();
                    bail!("unknown step `{name}` (known: {})", known.join(", "));
                }
            }
        }
        Ok(STEPS
            .into_iter()
            .filter(|s| chosen.is_empty() || chosen.contains(s))
            .filter(|s| !(self.skip_build && *s == Step::Build))
            .collect())
    }
}

fn cargo_target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from)
}

fn today() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    crate::windows_pass::civil_date(secs / 86_400)
}

fn capture(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The machine: OS, chip, memory, power source and thermal state (macOS tools; `null` elsewhere).
fn host_header(dry_run: bool) -> Value {
    let mac = cfg!(target_os = "macos");
    let probe = |program: &str, args: &[&str]| if mac { capture(program, args) } else { None };
    json!({
        "date": today(),
        "dry_run": dry_run,
        "regia": { "version": env!("CARGO_PKG_VERSION") },
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "threads": std::thread::available_parallelism().map_or(0, std::num::NonZero::get),
        "macos": probe("sw_vers", &["-productVersion"]),
        "chip": probe("sysctl", &["-n", "machdep.cpu.brand_string"]),
        "memory_bytes": probe("sysctl", &["-n", "hw.memsize"]).and_then(|s| s.parse::<u64>().ok()),
        "power": probe("pmset", &["-g", "batt"]).and_then(|s| s.lines().next().map(str::to_owned)),
        "thermal": probe("pmset", &["-g", "therm"]),
    })
}

/// Writes `budgets.json` and `budgets.tsv` atomically (temp file, then rename).
fn write_report(out: &Path, results: &[RowResult], layout: &Layout, header: &Value) -> Result<()> {
    let json_text = serde_json::to_string_pretty(&report_json(results, layout, header))
        .context("serializing budgets.json")?;
    for (name, text) in [("budgets.json", json_text), ("budgets.tsv", report_tsv(results))] {
        let tmp = out.join(format!("{name}.tmp"));
        fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, out.join(name)).with_context(|| format!("replacing {name}"))?;
    }
    Ok(())
}

fn status_exit(status: Status) -> ExitCode {
    match status {
        Status::Pass => ExitCode::SUCCESS,
        Status::Fail => ExitCode::FAILURE,
        Status::Incomplete => ExitCode::from(2),
    }
}

/// The dry run: prints the plan and writes the slots, all `not_measured`. Builds and launches
/// nothing; the only files written are `budgets.json` and `budgets.tsv` in `out`.
pub fn dry_run(layout: &Layout, timing: Timing, steps: &[Step]) -> Result<Vec<RowResult>> {
    print!("{}", dry_run_text(layout, timing, steps));
    fs::create_dir_all(&layout.out).with_context(|| format!("creating {}", layout.out.display()))?;
    let results: Vec<RowResult> = ROWS
        .iter()
        .map(|row| judge(*row, Outcome::NotRun("dry run: nothing was launched".into())))
        .collect();
    write_report(&layout.out, &results, layout, &host_header(true))?;
    println!(
        "\nverdict slots written to {}",
        layout.out.join("budgets.json").display()
    );
    Ok(results)
}

/// Runs the pass, the dry run, or with `--read` prints a verdict.
pub fn run(args: &Args, root: &Path) -> Result<ExitCode> {
    if let Some(path) = &args.read {
        let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let report: Value =
            serde_json::from_str(&text).with_context(|| format!("{} is not JSON", path.display()))?;
        let (status, text) = read_verdict(&report);
        print!("{text}");
        return Ok(status_exit(status));
    }
    let steps = args.steps()?;
    let out = args.out.clone().unwrap_or_else(|| {
        if args.dry_run {
            cargo_target_dir(root).join("mac-pass").join("dry-run")
        } else {
            root.join("docs/evidence/mac").join(today())
        }
    });
    let bin_dir = args
        .bin_dir
        .clone()
        .unwrap_or_else(|| cargo_target_dir(root).join("release"));
    let layout = Layout {
        root: root.to_path_buf(),
        out,
        bins: Bins::in_dir(&bin_dir),
    };
    if args.dry_run {
        dry_run(&layout, args.timing(), &steps)?;
        return Ok(ExitCode::SUCCESS);
    }
    if !cfg!(target_os = "macos") && !args.any_host {
        bail!(
            "mac-pass measures the {DEVICE} rows on macOS; on this host use --dry-run (or --any-host to try the harness)"
        );
    }
    live::run(&layout, args.timing(), &steps)
}

/// The live pass: launches the binaries and talks to them over the agent protocol.
mod live {
    use super::*;

    /// A launched app and its agent connection.
    struct App {
        child: Child,
        client: Client,
    }

    fn step(name: &str) {
        println!("== mac-pass: {name}");
    }

    fn command(argv: &Argv, cwd: &Path, log: &Path) -> Result<Command> {
        let file = fs::File::create(log).with_context(|| format!("creating {}", log.display()))?;
        let err = file.try_clone().context("cloning the log handle")?;
        let (program, args) = argv.split_first().context("empty command line")?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::from(file))
            .stderr(Stdio::from(err));
        Ok(cmd)
    }

    /// Starts `argv` and polls `agent.hello` on `project` until it answers. Returns the app and
    /// the milliseconds from spawn to the first answer.
    fn launch(
        argv: &Argv,
        cwd: &Path,
        project: &Path,
        log: &Path,
        timeout: Duration,
    ) -> Result<(App, u64), String> {
        // A stale endpoint from an earlier run must not answer for this one.
        let _ = fs::remove_dir_all(regia_agent::endpoint::agent_dir(project));
        let mut cmd = command(argv, cwd, log).map_err(|e| format!("{e:#}"))?;
        let started = Instant::now();
        let mut child = cmd.spawn().map_err(|e| format!("starting {}: {e}", argv[0]))?;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Err(format!(
                        "exited ({status}) before its agent endpoint answered; log {}",
                        log.display()
                    ));
                }
                Ok(None) => {}
                Err(e) => return Err(format!("waiting for the app: {e}")),
            }
            // A short read timeout on the probe: an app that accepts the connection but does not
            // answer must not hold the pass past `timeout`.
            if let Ok(mut client) = Client::connect_project(project)
                && client.set_read_timeout(Some(Duration::from_secs(5))).is_ok()
                && client
                    .call("agent.hello", json!({ "client": "xtask-mac-pass" }))
                    .is_ok()
            {
                let ms = started.elapsed().as_millis() as u64;
                let _ = client.set_read_timeout(Some(Duration::from_secs(60)));
                return Ok((App { child, client }, ms));
            }
            if started.elapsed() >= timeout {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "no agent answer within {} s; log {}",
                    timeout.as_secs(),
                    log.display()
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// `quit.request`, then waits up to 30 s for the exit (else kills). Returns the words.
    fn quit(mut app: App) -> String {
        let started = Instant::now();
        let _ = app.client.call("quit.request", json!({}));
        loop {
            if let Ok(Some(status)) = app.child.try_wait() {
                return format!("quit->exit {} ms, {status}", started.elapsed().as_millis());
            }
            if started.elapsed() >= Duration::from_secs(30) {
                let _ = app.child.kill();
                let _ = app.child.wait();
                return "still running 30 s after quit.request (killed)".into();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn save(path: &Path, value: &Value) {
        if let Ok(text) = serde_json::to_string_pretty(value) {
            let _ = fs::write(path, text);
        }
    }

    fn fresh_dir(dir: &Path) -> Result<()> {
        if dir.exists() {
            fs::remove_dir_all(dir).with_context(|| format!("clearing {}", dir.display()))?;
        }
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
    }

    fn with_detail(outcome: Outcome, extra: &str) -> Outcome {
        match outcome {
            Outcome::Measured(v, d) => Outcome::Measured(v, format!("{d}; {extra}")),
            other => other,
        }
    }

    fn build(layout: &Layout) -> Result<()> {
        step("build (release)");
        let argv = build_argv();
        let status = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args(&argv[1..])
            .current_dir(&layout.root)
            .status()
            .context("running cargo build")?;
        if !status.success() {
            bail!("`{}` failed; fix that first", argv.join(" "));
        }
        Ok(())
    }

    fn window(layout: &Layout, timing: Timing) -> Result<Outcome> {
        step("showcase windowed, Desktop Low");
        if let Some(ioreg) = capture("ioreg", &["-n", "Root", "-d1"])
            && console_locked(&ioreg)
        {
            return Ok(Outcome::NotRun(
                "the console is locked: unlock the Mac, keep the display on and rerun with --only window"
                    .into(),
            ));
        }
        let dir = layout.window_dir();
        fresh_dir(&dir)?;
        let (mut app, up_ms) = match launch(
            &window_argv(layout),
            &layout.root,
            &dir,
            &dir.join("showcase.log"),
            Duration::from_secs(180),
        ) {
            Ok(up) => up,
            Err(why) => return Ok(Outcome::Failed(why)),
        };
        std::thread::sleep(Duration::from_secs(u64::from(timing.window_warm_secs)));
        let mut answers = Vec::new();
        for k in 1..=timing.window_summaries {
            std::thread::sleep(Duration::from_millis(10_500));
            match app.client.call("telemetry.get_last_summary", json!({})) {
                Ok(answer) => {
                    save(&dir.join(format!("summary{k}.json")), &answer);
                    answers.push(answer);
                }
                Err(e) => {
                    let quit_words = quit(app);
                    return Ok(Outcome::Failed(format!(
                        "telemetry.get_last_summary {k}: {e}; {quit_words}"
                    )));
                }
            }
        }
        let rss = app
            .client
            .call("seeing.memory_report", json!({ "top": 5 }))
            .ok()
            .inspect(|m| save(&dir.join("memory.json"), m))
            .and_then(|m| m["rss_bytes"].as_f64());
        let quit_words = quit(app);
        let extra = format!(
            "endpoint up {up_ms} ms, rss {}, {quit_words}",
            rss.map_or("?".to_owned(), |b| format!("{:.0} MB", b / 1e6))
        );
        Ok(with_detail(window_outcome(&answers), &extra))
    }

    fn first_frame(layout: &Layout, timing: Timing) -> Result<Outcome> {
        step("editor launch to agent ready");
        let dir = layout.editor_dir();
        fresh_dir(&dir)?;
        let made = command(&new_project_argv(layout), &layout.root, &dir.join("new.log"))?
            .status()
            .context("running regia new")?;
        if !made.success() {
            return Ok(Outcome::Failed(format!(
                "regia new failed ({made}); log {}",
                dir.join("new.log").display()
            )));
        }
        let mut runs = Vec::new();
        let mut quits = Vec::new();
        for run in 1..=timing.editor_runs {
            let log = dir.join(format!("editor{run}.log"));
            match launch(
                &editor_argv(layout),
                &layout.root,
                &layout.editor_project(),
                &log,
                Duration::from_secs(120),
            ) {
                Ok((app, ms)) => {
                    println!("   run {run}: agent up {ms} ms");
                    quits.push(quit(app));
                    runs.push(Ok(ms));
                }
                Err(why) => runs.push(Err(why)),
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        Ok(with_detail(first_frame_outcome(&runs), &quits.join("; ")))
    }

    fn memory(layout: &Layout) -> Result<Outcome> {
        step("headless showcase memory");
        let dir = layout.memory_dir();
        fresh_dir(&dir)?;
        let (mut app, _) = match launch(
            &memory_argv(layout),
            &layout.root,
            &dir,
            &dir.join("showcase.log"),
            Duration::from_secs(120),
        ) {
            Ok(up) => up,
            Err(why) => return Ok(Outcome::Failed(why)),
        };
        let _ = app.client.call(
            "play.wait_until",
            json!({ "condition": { "resource": "Time", "path": "frame", "op": "gte", "value": 30 }, "timeout_ms": 30_000 }),
        );
        let report = app.client.call("seeing.memory_report", json!({ "top": 5 }));
        let quit_words = quit(app);
        Ok(match report {
            Ok(report) => {
                save(&dir.join("memory.json"), &report);
                with_detail(memory_outcome(&report), &quit_words)
            }
            Err(e) => Outcome::Failed(format!("seeing.memory_report: {e}; {quit_words}")),
        })
    }

    /// How long `regia bench` may run (one scene, 60 warm-up and 300 measured frames: about a
    /// minute on the M5) before it counts as hung.
    const BENCH_TIMEOUT: Duration = Duration::from_secs(20 * 60);

    fn bench(layout: &Layout) -> Result<Outcome> {
        step("regia bench synthetic_atrium 1920x1080");
        let path = layout.bench_json();
        let dir = path.parent().unwrap_or(&layout.out).to_path_buf();
        fresh_dir(&dir)?;
        let argv = bench_argv(layout);
        let log = dir.join("bench.log");
        let report = fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        let err = fs::File::create(&log).with_context(|| format!("creating {}", log.display()))?;
        let mut child = match Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&layout.root)
            .stdin(Stdio::null())
            .stdout(Stdio::from(report))
            .stderr(Stdio::from(err))
            .spawn()
        {
            Ok(child) => child,
            Err(e) => return Ok(Outcome::Failed(format!("starting {}: {e}", argv[0]))),
        };
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() >= BENCH_TIMEOUT => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(Outcome::Failed(format!(
                        "regia bench still running after {} s (killed); log {}",
                        BENCH_TIMEOUT.as_secs(),
                        log.display()
                    )));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(250)),
                Err(e) => return Ok(Outcome::Failed(format!("waiting for regia bench: {e}"))),
            }
        };
        let text = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        Ok(match serde_json::from_slice::<Value>(&text) {
            Ok(report) => bench_outcome(&report),
            Err(e) => Outcome::Failed(format!(
                "regia bench exited {status} without a JSON report ({e}); log {}",
                log.display()
            )),
        })
    }

    /// Keeps the Mac awake for this process (`caffeinate -s -i -w <pid>`; ends with it).
    fn caffeinate() -> Option<Child> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        Command::new("caffeinate")
            .args(["-s", "-i", "-w", &std::process::id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    }

    pub(super) fn run(layout: &Layout, timing: Timing, steps: &[Step]) -> Result<ExitCode> {
        fs::create_dir_all(&layout.out).with_context(|| format!("creating {}", layout.out.display()))?;
        println!("mac-pass: results in {}", layout.out.display());
        let awake = caffeinate();
        let mut header = host_header(false);
        header["caffeinate"] = json!(awake.is_some());
        let mut results: Vec<RowResult> = ROWS
            .iter()
            .map(|row| {
                let why = if steps.contains(&row.step) {
                    "not reached (the pass stopped before this step)"
                } else {
                    "step not selected (--only / --skip-build)"
                };
                judge(*row, Outcome::NotRun(why.into()))
            })
            .collect();
        write_report(&layout.out, &results, layout, &header)?;
        for step in steps {
            let outcome = match step {
                Step::Build => {
                    build(layout)?;
                    continue;
                }
                Step::Window => window(layout, timing)?,
                Step::FirstFrame => first_frame(layout, timing)?,
                Step::Memory => memory(layout)?,
                Step::Bench => bench(layout)?,
            };
            for result in results.iter_mut().filter(|r| r.row.step == *step) {
                *result = judge(result.row, outcome.clone());
                println!(
                    "   {}: {} ({})",
                    result.row.id,
                    result.verdict.name(),
                    result.detail
                );
            }
            write_report(&layout.out, &results, layout, &header)?;
        }
        let report = report_json(&results, layout, &header);
        let (status, text) = read_verdict(&report);
        print!("\n{text}");
        println!("\nsend back the folder {}", layout.out.display());
        Ok(status_exit(status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(out: &Path) -> Layout {
        Layout {
            root: PathBuf::from("/repo"),
            out: out.to_path_buf(),
            bins: Bins::in_dir(Path::new("/repo/target/release")),
        }
    }

    const TIMING: Timing = Timing {
        editor_runs: 3,
        window_warm_secs: 20,
        window_summaries: 3,
    };

    /// The acceptance of G-03: one slot per row the gap names, and every row's step is a step.
    #[test]
    fn the_slots_are_the_rows_gap_g03_names() {
        let ids: Vec<&str> = ROWS.iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            [
                "mac-m5.frame.bench_high",
                "mac-m5.frame.window_low",
                "mac-m5.first-frame",
                "mac-m5.memory"
            ]
        );
        for row in &ROWS {
            assert!(row.id.starts_with(&format!("{DEVICE}.")), "{}", row.id);
            assert!(STEPS.contains(&row.step), "{}", row.id);
            assert_ne!(row.step, Step::Build, "{}: the build measures nothing", row.id);
        }
        // `docs/06` § 4: cold start <= 3 s, sample memory <= 1.5 GB RSS; the frame rows are trend only.
        let limit = |id: &str| ROWS.iter().find(|r| r.id == id).and_then(|r| r.limit);
        assert_eq!(limit("mac-m5.first-frame"), Some(3000.0));
        assert_eq!(limit("mac-m5.memory"), Some(1500.0));
        assert_eq!(limit("mac-m5.frame.bench_high"), None);
        assert_eq!(limit("mac-m5.frame.window_low"), None);
    }

    /// The rc5 lesson: the windowed row runs right after the build, before the long headless rows.
    #[test]
    fn the_window_step_runs_right_after_the_build() {
        assert_eq!(STEPS[0], Step::Build);
        assert_eq!(STEPS[1], Step::Window);
        for step in STEPS {
            assert_eq!(Step::parse(step.name()), Some(step));
        }
        assert_eq!(Step::parse("nope"), None);
    }

    /// `--dry-run` prints every step's command and one slot per row, writes only the two verdict
    /// files with every slot not measured, and builds or packages nothing.
    #[test]
    fn the_dry_run_lists_the_slots_and_writes_only_the_verdict_files() {
        let out = regia_test_utils::unique_temp_dir("mac_pass_dry_run");
        let layout = layout(&out.join("pass"));
        let results = dry_run(&layout, TIMING, &STEPS).expect("dry run");
        assert_eq!(results.len(), ROWS.len());
        assert!(results.iter().all(|r| r.verdict == Verdict::NotMeasured));

        let mut written: Vec<String> = fs::read_dir(&layout.out)
            .expect("out dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        written.sort();
        assert_eq!(written, ["budgets.json", "budgets.tsv"]);

        let report: Value =
            serde_json::from_str(&fs::read_to_string(layout.out.join("budgets.json")).expect("read"))
                .expect("json");
        assert_eq!(report["tool"], "mac-pass");
        assert_eq!(report["header"]["dry_run"], true);
        assert_eq!(report["not_measured"], 4);
        let ids: Vec<&str> = report["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .map(|r| r["budget"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, ROWS.map(|r| r.id));
        let (status, text) = read_verdict(&report);
        assert_eq!(status, Status::Incomplete, "{text}");

        let text = dry_run_text(&layout, TIMING, &STEPS);
        for row in &ROWS {
            assert!(text.contains(&format!("-> slot {}", row.id)), "{text}");
        }
        assert!(text.contains("$ cargo build --release --locked -p regia_cli -p regia_editor -p showcase"));
        assert!(text.contains("bench synthetic_atrium --size 1920x1080 --preset desktop-high --json"));
        assert!(text.contains("--render-profile DesktopLow"));
        assert!(text.contains(" x3: launch to the first agent.hello answer"));
        assert!(!text.contains("package"), "a Mac pass packages nothing:\n{text}");
        assert!(!text.contains("codesign"), "a Mac pass signs nothing:\n{text}");
        let _ = fs::remove_dir_all(out);
    }

    #[test]
    fn the_command_lines_use_the_bin_dir_the_scene_and_the_step_folders() {
        let layout = layout(Path::new("/out"));
        let window = window_argv(&layout);
        assert_eq!(
            window[0],
            Path::new("/repo/target/release")
                .join(format!("showcase{}", std::env::consts::EXE_SUFFIX))
                .display()
                .to_string()
        );
        assert_eq!(
            window[1],
            Path::new("/repo").join(SHOWCASE_SCENE).display().to_string()
        );
        assert_eq!(
            window.last().map(String::as_str),
            Some(path_arg(&layout.window_dir()).as_str())
        );
        assert!(
            memory_argv(&layout)
                .windows(2)
                .any(|w| w == ["--size", "640x360"])
        );
        assert!(!memory_argv(&layout).contains(&"--window".to_owned()));
        assert_eq!(
            editor_argv(&layout)[1..],
            [
                "--project".to_owned(),
                path_arg(&Path::new("/out").join("editor").join("proj")),
                "--normal-mode".to_owned()
            ]
        );
        assert_eq!(
            new_project_argv(&layout)[1..],
            [
                "new".to_owned(),
                "proj".into(),
                "--path".into(),
                path_arg(&Path::new("/out").join("editor"))
            ]
        );
    }

    #[test]
    fn judge_applies_the_bar_and_informational_rows_are_recorded() {
        let first = ROWS[2];
        let memory = ROWS[3];
        assert_eq!(
            judge(first, Outcome::Measured(1685.0, String::new())).verdict,
            Verdict::Pass
        );
        assert_eq!(
            judge(first, Outcome::Measured(3000.0, String::new())).verdict,
            Verdict::Pass
        );
        assert_eq!(
            judge(first, Outcome::Measured(3001.0, String::new())).verdict,
            Verdict::Fail
        );
        assert_eq!(
            judge(memory, Outcome::Measured(165.84, String::new())).verdict,
            Verdict::Pass
        );
        let bench = judge(ROWS[0], Outcome::Measured(43.7, "x".into()));
        assert_eq!((bench.verdict, bench.measured), (Verdict::Recorded, Some(43.7)));
        let failed = judge(ROWS[1], Outcome::Failed("crashed".into()));
        assert_eq!(
            (failed.verdict, failed.measured, failed.detail.as_str()),
            (Verdict::Fail, None, "crashed")
        );
        assert_eq!(
            judge(ROWS[1], Outcome::NotRun("locked".into())).verdict,
            Verdict::NotMeasured
        );
    }

    #[test]
    fn the_bench_row_reads_the_atrium_wall_p50() {
        let report = json!({
            "schema": 1, "ok": true,
            "adapter": { "name": "Apple M5", "backend": "Metal" },
            "scenes": [
                { "id": "synthetic_cubes", "wall_ms": { "p50": 5.0 } },
                { "id": "synthetic_atrium", "wall_ms": { "p50": 43.67, "p95": 49.87, "p99": 52.0 }, "fps_p50": 22.9 }
            ]
        });
        let Outcome::Measured(p50, detail) = bench_outcome(&report) else {
            panic!("not measured");
        };
        assert_eq!(p50, 43.67);
        assert!(
            detail.contains("p95 49.87") && detail.contains("fps p50 22.9") && detail.contains("Metal"),
            "{detail}"
        );

        let refused = json!({ "ok": false, "code": "bench_no_gpu", "message": "no adapter" });
        assert_eq!(
            bench_outcome(&refused),
            Outcome::Failed("regia bench refused or failed: bench_no_gpu no adapter".into())
        );
        let no_row = json!({ "ok": true, "scenes": [] });
        assert!(matches!(bench_outcome(&no_row), Outcome::Failed(w) if w.contains("synthetic_atrium")));
    }

    #[test]
    fn the_window_row_reads_the_last_summary_with_frames() {
        let summary = |p50: f64, frames: u64| {
            json!({ "summary": { "frames": frames, "window_s": 10.0,
                "frame_ms": { "p50": p50, "p95": 17.13, "p99": 17.25, "max": 17.43 },
                "gpu_ms": { "mean": 9.1 }, "bound": "gpu" } })
        };
        let answers = [
            summary(20.0, 600),
            summary(16.75, 597),
            json!({ "summary": null }),
        ];
        let Outcome::Measured(p50, detail) = window_outcome(&answers) else {
            panic!("not measured");
        };
        assert_eq!(p50, 16.75);
        assert!(
            detail.contains("p99 17.25") && detail.contains("597 frames") && detail.contains("bound gpu"),
            "{detail}"
        );
        assert!(matches!(window_outcome(&[summary(16.0, 0)]), Outcome::Failed(_)));
        assert!(matches!(window_outcome(&[]), Outcome::Failed(_)));
    }

    #[test]
    fn the_first_frame_row_is_the_slowest_launch_and_any_failed_launch_fails() {
        let Outcome::Measured(ms, detail) = first_frame_outcome(&[Ok(1685), Ok(334), Ok(324)]) else {
            panic!("not measured");
        };
        assert_eq!(ms, 1685.0);
        assert_eq!(detail, "launch to agent up 1685 / 334 / 324 ms (first run cold)");
        assert_eq!(
            first_frame_outcome(&[Ok(1685), Err("no agent answer within 120 s".into())]),
            Outcome::Failed("editor run 2: no agent answer within 120 s".into())
        );
        assert!(matches!(first_frame_outcome(&[]), Outcome::NotRun(_)));
    }

    #[test]
    fn the_memory_row_is_rss_in_mb_and_null_is_not_measured() {
        let report = json!({ "available": false, "backend": "Metal", "rss_bytes": 165_838_848u64, "peak_rss_bytes": 180_000_000u64 });
        let Outcome::Measured(mb, detail) = memory_outcome(&report) else {
            panic!("not measured");
        };
        assert_eq!(mb, 165.84);
        assert!(
            detail.contains("rss_bytes 165838848") && detail.contains("Metal"),
            "{detail}"
        );
        let nested = json!({ "process": { "rss_bytes": 2_000_000_000u64 } });
        assert_eq!(judge(ROWS[3], memory_outcome(&nested)).verdict, Verdict::Fail);
        assert!(matches!(
            memory_outcome(&json!({ "rss_bytes": null })),
            Outcome::NotRun(_)
        ));
    }

    #[test]
    fn the_console_lock_is_read_from_ioreg() {
        // The shape `ioreg -n Root -d1` printed on the M5 (macOS 26.6) with the screen locked,
        // trimmed, with the user name and session UUID replaced: the session flag sits inside the
        // `IOConsoleUsers` dictionary with no spaces around `=`.
        let m5_locked = concat!(
            "+-o Root  <class IORegistryEntry, id 0x100000100, retain 60>\n",
            "    {\n",
            "      \"IOConsoleLocked\" = Yes\n",
            "      \"IOConsoleUsers\" = ({\"kCGSSessionOnConsoleKey\"=Yes,\"kCGSSessionUserNameKey\"=\"user\",",
            "\"CGSSessionUniqueSessionUUID\"=\"00000000-0000-0000-0000-000000000000\",",
            "\"CGSSessionScreenLockedTime\"=1795445321,\"CGSSessionScreenIsLocked\"=Yes,\"kCGSSessionUserIDKey\"=501})\n",
            "    }\n",
        );
        assert!(console_locked(m5_locked));
        // Either key alone is enough.
        assert!(console_locked(
            &m5_locked.replace("\"IOConsoleLocked\" = Yes", "\"IOConsoleLocked\" = No")
        ));
        assert!(console_locked(
            &m5_locked.replace("\"CGSSessionScreenIsLocked\"=Yes", "")
        ));
        // Unlocked: the registry says No and the session has no screen-lock flag.
        let unlocked = m5_locked
            .replace("\"IOConsoleLocked\" = Yes", "\"IOConsoleLocked\" = No")
            .replace(
                "\"CGSSessionScreenLockedTime\"=1795445321,\"CGSSessionScreenIsLocked\"=Yes,",
                "",
            );
        assert!(!console_locked(&unlocked));
        assert!(!console_locked(
            "\"CGSSessionScreenIsLocked\"=No,\"kCGSSessionOnConsoleKey\"=Yes"
        ));
        assert!(!console_locked(""));
    }

    #[test]
    fn read_verdict_fails_a_failed_row_or_a_foreign_file_and_passes_recorded_rows() {
        let layout = layout(Path::new("/out"));
        let header = json!({});
        let measured = [
            Outcome::Measured(43.7, "b".into()),
            Outcome::Measured(16.75, "w".into()),
            Outcome::Measured(1685.0, "f".into()),
            Outcome::Measured(165.84, "m".into()),
        ];
        let results: Vec<RowResult> = ROWS.iter().zip(measured).map(|(r, o)| judge(*r, o)).collect();
        let report = report_json(&results, &layout, &header);
        assert_eq!(
            (report["pass"].as_u64(), report["recorded"].as_u64()),
            (Some(2), Some(2))
        );
        let (status, text) = read_verdict(&report);
        assert_eq!(status, Status::Pass, "{text}");
        assert!(
            text.contains("mac-m5.first-frame: PASS (1685.00 ms; f)"),
            "{text}"
        );

        let mut failed = results.clone();
        failed[3] = judge(ROWS[3], Outcome::Failed("crashed".into()));
        assert_eq!(
            read_verdict(&report_json(&failed, &layout, &header)).0,
            Status::Fail
        );

        let mut missing_row = report.clone();
        missing_row["rows"].as_array_mut().expect("rows").pop();
        let (status, text) = read_verdict(&missing_row);
        assert_eq!(status, Status::Fail);
        assert!(text.contains("row mac-m5.memory is missing"), "{text}");

        assert_eq!(
            read_verdict(&json!({ "schema": 1, "tool": "deck-pass" })).0,
            Status::Fail
        );
        let tsv = report_tsv(&results);
        assert!(tsv.starts_with(TSV_HEADER));
        assert!(
            tsv.contains("mac-m5.frame.bench_high\t-\tms\t43.70\trecorded"),
            "{tsv}"
        );
        assert!(tsv.contains("mac-m5.memory\t1500.00\tMB\t165.84\tpass"), "{tsv}");
    }
}
