// SPDX-License-Identifier: MPL-2.0
//! Running the steps of one tutorial page: what each step does, which checks it makes and what
//! happens after a failure. The programs are behind [`Driver`], so these rules are tested without an
//! editor.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use regia_agent::tutorial::page::{PageStep, TutorialPage};
use regia_agent::tutorial::{AgentStep, AnswerCheck, TutorialStep};
use serde::Serialize;
use serde_json::{Value, json};

use super::compare::PictureReport;
use super::picture::png_nonflat;
use super::rerun::Cause;

/// Longest caption the presenter shows (`regia_presenter::MAX_TEXT_CHARS`).
const CAPTION_CHARS: usize = 240;

/// The state of a step or a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// It did what the page says.
    Pass,
    /// It did not.
    Fail,
    /// It did, and the picture differs from the published one. Only when published pages run again.
    Changed,
    /// It was not run.
    Skipped,
}

/// What a failed check compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compared {
    /// Two texts.
    Texts,
    /// Anything else.
    Values,
}

/// Why a step failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepError {
    /// The editor's error code, or one of the runner's (`book/agents/walkthrough.md`).
    pub code: String,
    /// What went wrong.
    pub message: String,
    /// The page line.
    pub line: Option<usize>,
    /// The method called, for an agent call.
    pub method: Option<String>,
    /// For a failed `# expect` or `# until`: what was compared. Not in the report.
    #[serde(skip)]
    pub compared: Option<Compared>,
}

impl StepError {
    /// An error with no page line yet; the runner adds the line and the method of the call it made.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            line: None,
            method: None,
            compared: None,
        }
    }

    fn at(mut self, line: usize, method: Option<&str>) -> Self {
        self.line.get_or_insert(line);
        if self.method.is_none() {
            self.method = method.map(str::to_owned);
        }
        self
    }
}

/// One check of a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckReport {
    /// The page line.
    pub line: usize,
    /// The method whose answer is checked.
    pub method: String,
    /// `expect` or `until` (written in the page), `satisfied` (a `wait_until` call), `pass` (an
    /// `expect` call) or `screenshot`.
    pub kind: &'static str,
    /// The result.
    pub status: Status,
    /// What was expected, and what was found when that differs.
    pub detail: String,
}

/// One step in the report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepReport {
    /// The id written in the page. It does not depend on the step's position.
    pub id: String,
    /// 1-based position in the page.
    pub index: usize,
    /// The heading above the step.
    pub title: String,
    /// The paragraph above the step.
    pub text: String,
    /// 1-based page line of the step.
    pub line: usize,
    /// A failure of this step does not stop or fail the tutorial.
    pub optional: bool,
    /// The result.
    pub status: Status,
    /// Wall-clock seconds.
    pub seconds: f64,
    /// The checks made, in order. The one that failed is the last.
    pub checks: Vec<CheckReport>,
    /// Why it failed.
    pub error: Option<StepError>,
    /// Why it was skipped.
    pub reason: Option<String>,
    /// The last log lines written during a failed step.
    pub log: Vec<String>,
    /// The editor's view after a failed step: a file name in the report folder.
    pub screenshot: Option<String>,
    /// What kind of failure it is. Only when published pages run again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    /// The comparison with the published picture. Only when published pages run again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture: Option<PictureReport>,
}

/// What the steps act on.
pub trait Driver {
    /// Runs the release's `regia` with `args` in the current folder.
    ///
    /// # Errors
    ///
    /// The command could not be started, failed or did not end.
    fn cli(&mut self, args: &[String]) -> Result<(), StepError>;

    /// Moves the folder later commands run in, and the project the next editor opens.
    ///
    /// # Errors
    ///
    /// No such folder, or one outside the tutorial's own.
    fn cd(&mut self, dir: &str) -> Result<(), StepError>;

    /// Calls the editor, starting it when none runs. `caption` is what a presenter may show.
    ///
    /// # Errors
    ///
    /// The editor did not start, ended, did not answer, or refused the call.
    fn call(&mut self, method: &str, params: Value, caption: &str) -> Result<Value, StepError>;

    /// Whether the editor's schema marks `method` as one that changes something; `None` when the
    /// schema does not list it.
    ///
    /// # Errors
    ///
    /// The editor did not start.
    fn mutating(&mut self, method: &str) -> Result<Option<bool>, StepError>;

    /// The editor's view as a PNG, or `None` when the editor has no GPU adapter to draw it with.
    ///
    /// # Errors
    ///
    /// The editor did not start or refused the call.
    fn screenshot(&mut self) -> Result<Option<Vec<u8>>, StepError>;

    /// Whether an editor runs now.
    fn running(&self) -> bool;

    /// The folder commands run in, and the project the next editor opens.
    fn folder(&self) -> &Path;

    /// Told before step number `index` (from 0) runs, with the values kept so far.
    ///
    /// # Errors
    ///
    /// The step must not run; it is reported as failed.
    fn step_begins(
        &mut self,
        _index: usize,
        _step: &PageStep,
        _vars: &BTreeMap<String, String>,
    ) -> Result<(), StepError> {
        Ok(())
    }

    /// Bounds what the running step does from now on, in place of the driver's own bounds where it is
    /// shorter; `None` ends that. Starting an editor does not count.
    fn set_limit(&mut self, _limit: Option<Duration>) {}

    /// Waits `time` before a poll is repeated; the editor's frames go on meanwhile.
    fn pause(&mut self, time: Duration) {
        std::thread::sleep(time);
    }

    /// Told after a step has run, before its failure is looked into.
    ///
    /// # Errors
    ///
    /// The step is reported as failed even when it passed.
    fn step_ends(&mut self, _index: usize, _step: &PageStep, _passed: bool) -> Result<(), StepError> {
        Ok(())
    }

    /// Starts the log lines of a new step.
    fn mark_log(&mut self);

    /// The last log lines since [`Self::mark_log`].
    fn log_since_mark(&self) -> Vec<String>;
}

/// Bounds of one `# until` check. They turn a value that never comes into a failure; they do not
/// measure speed.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Most repeats of the call.
    pub until_calls: usize,
    /// Repeats made without a pause.
    pub until_eager: usize,
    /// The pause between later repeats.
    pub until_pause: Duration,
    /// Longest time for all repeats.
    pub until_bound: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            until_calls: 5_000,
            until_eager: 100,
            until_pause: Duration::from_millis(20),
            until_bound: Duration::from_secs(600),
        }
    }
}

impl Limits {
    /// These bounds for `step`: the page's own limit takes the place of the count and the time.
    #[must_use]
    pub fn of(&self, step: &PageStep) -> Self {
        match step.limit {
            None => *self,
            Some(limit) => Self {
                until_calls: usize::MAX,
                until_bound: limit,
                ..*self
            },
        }
    }
}

/// The step's title and text as one caption, cut to the presenter's length.
#[must_use]
pub fn caption(step: &PageStep) -> String {
    let full = format!("{}: {}", step.title, step.text);
    if full.chars().count() <= CAPTION_CHARS {
        return full;
    }
    let mut cut: String = full.chars().take(CAPTION_CHARS - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

/// The steps of a page that are run, and the values kept by the ones before them.
#[derive(Debug, Clone)]
pub struct Stretch {
    /// The first step, from 0.
    pub first: usize,
    /// The last step.
    pub last: usize,
    /// What `NAME=$(…)` lines of earlier steps kept.
    pub vars: BTreeMap<String, String>,
}

/// Runs a page's steps in order. The first failed step that is not optional stops the tutorial: the
/// steps after it are reported as skipped. A failed step's view is written to `shots` (a folder and a
/// file name prefix) when an editor runs.
pub fn run_page(
    page: &TutorialPage,
    driver: &mut dyn Driver,
    limits: &Limits,
    shots: Option<(&Path, &str)>,
) -> Vec<StepReport> {
    let all = Stretch {
        first: 0,
        last: usize::MAX,
        vars: BTreeMap::new(),
    };
    run_stretch(page, driver, limits, shots, all)
}

/// [`run_page`] for the steps of `stretch`; the others are reported as skipped.
pub fn run_stretch(
    page: &TutorialPage,
    driver: &mut dyn Driver,
    limits: &Limits,
    shots: Option<(&Path, &str)>,
    stretch: Stretch,
) -> Vec<StepReport> {
    let Stretch {
        first,
        last,
        mut vars,
    } = stretch;
    let mut stopped: Option<String> = None;
    let mut reports = Vec::with_capacity(page.steps.len());
    for (index, step) in page.steps.iter().enumerate() {
        let mut report = StepReport {
            id: step.id.clone(),
            index: index + 1,
            title: step.title.clone(),
            text: step.text.clone(),
            line: step.line,
            optional: step.optional,
            status: Status::Skipped,
            seconds: 0.0,
            checks: Vec::new(),
            error: None,
            reason: None,
            log: Vec::new(),
            screenshot: None,
            cause: None,
            picture: None,
        };
        report.reason = match &stopped {
            _ if index < first => Some("restored from a saved state".to_owned()),
            _ if index > last => Some("after the retaken step".to_owned()),
            Some(failed) => Some(format!("step `{failed}` failed")),
            None => None,
        };
        if report.reason.is_some() {
            reports.push(report);
            continue;
        }
        driver.mark_log();
        let started = Instant::now();
        let result = driver
            .step_begins(index, step, &vars)
            .map_err(|e| e.at(step.line, None))
            .and_then(|()| {
                driver.set_limit(step.limit);
                run_step(step, driver, &limits.of(step), &mut vars, &mut report.checks)
            });
        driver.set_limit(None);
        let ended = driver
            .step_ends(index, step, result.is_ok())
            .map_err(|e| e.at(step.line, None));
        let result = result.and(ended);
        report.seconds = started.elapsed().as_secs_f64();
        report.status = Status::Pass;
        if let Err(error) = result {
            report.status = Status::Fail;
            report.error = Some(error);
            report.log = driver.log_since_mark();
            report.screenshot = shots.and_then(|(folder, prefix)| {
                let png = driver.running().then(|| driver.screenshot().ok().flatten())??;
                let name = format!("{prefix}-{}.png", step.id);
                std::fs::write(folder.join(&name), png).ok()?;
                Some(name)
            });
            if !step.optional {
                stopped = Some(step.id.clone());
            }
        }
        reports.push(report);
    }
    reports
}

fn run_step(
    step: &PageStep,
    driver: &mut dyn Driver,
    limits: &Limits,
    vars: &mut BTreeMap<String, String>,
    checks: &mut Vec<CheckReport>,
) -> Result<(), StepError> {
    let caption = caption(step);
    let mut last_line = step.line;
    for action in &step.actions {
        match action {
            TutorialStep::Cli { line, args } => {
                driver.cli(args).map_err(|e| e.at(*line, None))?;
                last_line = *line;
            }
            TutorialStep::Cd { line, dir } => {
                driver.cd(dir).map_err(|e| e.at(*line, None))?;
                last_line = *line;
            }
            TutorialStep::Agent(call) => {
                run_call(call, &caption, driver, limits, vars, checks)
                    .map_err(|e| e.at(call.line, Some(&call.method)))?;
                last_line = call.line;
            }
        }
    }
    if step.screenshot {
        const METHOD: &str = "seeing.screenshot";
        let png = driver.screenshot().map_err(|e| e.at(last_line, Some(METHOD)))?;
        let (status, detail) = match &png {
            None => (Status::Skipped, "the editor has no GPU adapter"),
            Some(png) if png_nonflat(png) => (Status::Pass, "the view is not one flat color"),
            Some(_) => (Status::Fail, "the view is one flat color, or not a PNG"),
        };
        checks.push(CheckReport {
            line: last_line,
            method: METHOD.to_owned(),
            kind: "screenshot",
            status,
            detail: detail.to_owned(),
        });
        if status == Status::Fail {
            return Err(StepError::new("screenshot_uniform", detail).at(last_line, Some(METHOD)));
        }
    }
    Ok(())
}

/// The parameters of `call` with the kept values in place, as a JSON object.
fn params_of(call: &AgentStep, vars: &BTreeMap<String, String>) -> Result<Value, StepError> {
    let text = call
        .params_with(|name| vars.get(name).cloned())
        .map_err(|e| StepError::new("variable_missing", e))?;
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.is_object() => Ok(value),
        Ok(_) => Err(StepError::new(
            "bad_params",
            format!("{text} is not a JSON object"),
        )),
        Err(e) => Err(StepError::new("bad_params", format!("{text}: {e}"))),
    }
}

fn run_call(
    call: &AgentStep,
    caption: &str,
    driver: &mut dyn Driver,
    limits: &Limits,
    vars: &mut BTreeMap<String, String>,
    checks: &mut Vec<CheckReport>,
) -> Result<(), StepError> {
    let params = params_of(call, vars)?;
    let mut check = |kind, status, detail: String| {
        checks.push(CheckReport {
            line: call.line,
            method: call.method.clone(),
            kind,
            status,
            detail,
        });
    };
    let answer = match &call.check {
        None => driver.call(&call.method, params, caption)?,
        Some(wanted) => {
            let want: Value = serde_json::from_str(&wanted.value)
                .map_err(|e| StepError::new("bad_params", format!("expected value {}: {e}", wanted.value)))?;
            // A repeated call must not change anything: thousands of repeats would.
            if wanted.until && driver.mutating(&call.method)? != Some(false) {
                return Err(StepError::new(
                    "mutating_until",
                    format!(
                        "`# until` repeats its call, and {} is not a read call",
                        call.method
                    ),
                ));
            }
            let (answer, found) = ask(call, &params, caption, wanted, &want, driver, limits)?;
            let kind = if wanted.until { "until" } else { "expect" };
            if !found {
                let got = answer
                    .pointer(&wanted.pointer)
                    .map_or_else(|| "nothing".to_owned(), short);
                let detail = format!("{} should be {}, found {got}", wanted.pointer, short(&want));
                check(kind, Status::Fail, detail.clone());
                let code = if wanted.until {
                    "until_timeout"
                } else {
                    "expect_failed"
                };
                let texts = want.is_string() && answer.pointer(&wanted.pointer).is_some_and(Value::is_string);
                let mut error = StepError::new(code, detail);
                error.compared = Some(if texts { Compared::Texts } else { Compared::Values });
                return Err(error);
            }
            check(
                kind,
                Status::Pass,
                format!("{} is {}", wanted.pointer, short(&want)),
            );
            answer
        }
    };
    // The general wait and expect calls answer with a verdict instead of an error. A page need not
    // repeat it as a check, unless it wants the verdict to be something else.
    let verdict = match call.method.rsplit('.').next() {
        Some("wait_until") => Some(("satisfied", "/satisfied", "wait_unsatisfied")),
        Some("expect") => Some(("pass", "/pass", "expect_failed")),
        _ => None,
    };
    if let Some((kind, pointer, code)) = verdict
        && call.check.as_ref().is_none_or(|c| c.pointer != pointer)
    {
        if answer.pointer(pointer) != Some(&json!(true)) {
            let detail = format!("the answer is {}", short(&answer));
            check(kind, Status::Fail, detail.clone());
            return Err(StepError::new(code, detail));
        }
        check(kind, Status::Pass, format!("{pointer} is true"));
    }
    if let Some((name, field)) = &call.keep {
        let kept = answer.get(field).ok_or_else(|| {
            StepError::new(
                "variable_missing",
                format!("${name}: the answer {} has no `{field}`", short(&answer)),
            )
        })?;
        vars.insert(name.clone(), kept.to_string());
    }
    Ok(())
}

/// Calls once for `# expect`, or until the value matches for `# until`; the last answer, and whether
/// it matched.
fn ask(
    call: &AgentStep,
    params: &Value,
    caption: &str,
    wanted: &AnswerCheck,
    want: &Value,
    driver: &mut dyn Driver,
    limits: &Limits,
) -> Result<(Value, bool), StepError> {
    let started = Instant::now();
    let mut calls = 0;
    loop {
        let answer = driver.call(&call.method, params.clone(), caption)?;
        calls += 1;
        let found = answer.pointer(&wanted.pointer) == Some(want);
        let over = calls >= limits.until_calls || started.elapsed() >= limits.until_bound;
        if found || !wanted.until || over {
            return Ok((answer, found));
        }
        if calls >= limits.until_eager {
            std::thread::sleep(limits.until_pause);
        }
    }
}

/// JSON text short enough for a report line.
fn short(value: &Value) -> String {
    const CHARS: usize = 300;
    let text = value.to_string();
    match text.char_indices().nth(CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}
