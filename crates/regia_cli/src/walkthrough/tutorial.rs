// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask walkthrough --release DIR`: the book's tutorials run as checked walkthroughs against
//! a release folder (ADR-16894, `book/agents/walkthrough.md`); and what [`super::rerun`] shares with
//! it: the folders and the driver a tutorial runs with, and the report.
//!
//! A tutorial is a page of [`FOLDERS`] with `sh,tutorial=<step-id>` fences, read by
//! [`regia_agent::tutorial::page`]. Each one runs in a new projects folder with new settings folders;
//! the programs are the release's, never the workspace's.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use regia_agent::tutorial::page::{TutorialPage, tutorial_page};
use regia_agent::tutorial::{TutorialStep, agent_steps};
use serde::Serialize;

use super::editor::LiveDriver;
use super::env::{caller_env, clean_env};
use super::footage::{self, Private, RecordingReport};
use super::published::SourceRelease;
use super::record::{Filming, Footage, RECORD_NO_EDITOR, Take};
use super::release::{self, Release, ReleaseId};
use super::retake::{Start, States};
use super::steps::{Driver, Limits, Status, StepError, StepReport, Stretch, run_page, run_stretch};
use super::{Misuse, Options};

/// Version of the tutorial report. The stage report keeps its own number, 1.
pub const TUTORIAL_REPORT_SCHEMA: u32 = 2;
/// The report's `kind`.
pub const TUTORIAL_REPORT_KIND: &str = "regia_tutorials";
/// The book folders whose pages may be tutorials.
pub const FOLDERS: &[&str] = &["start", "tutorials"];

/// One tutorial of the book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tutorial {
    /// The page's file name without `.md`.
    pub id: String,
    /// The page, relative to the repository.
    pub page: String,
    /// Its steps.
    pub content: TutorialPage,
}

/// The computer a run was made on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Host {
    /// Operating system (`linux`, `windows`, `macos`).
    pub os: &'static str,
    /// Processor architecture.
    pub arch: &'static str,
}

/// One tutorial in the report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TutorialResult {
    /// The page's file name without `.md`.
    pub id: String,
    /// The page, relative to the repository.
    pub page: String,
    /// The page's title.
    pub title: String,
    /// `fail` when a step that is not optional failed, or `error` is set. `changed`, only when published
    /// pages run again: all of it passed and a picture differs.
    pub status: Status,
    /// Wall-clock seconds.
    pub seconds: f64,
    /// The GPU adapter the editor drew with; `null` for none.
    pub adapter: Option<String>,
    /// The log of the programs, a file name in the report folder.
    pub log: String,
    /// Every step of the page, in order.
    pub steps: Vec<StepReport>,
    /// A failure after the last step: the editor did not end cleanly, or the recording failed.
    pub error: Option<StepError>,
    /// The video and the files beside it; only with `--record`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording: Option<RecordingReport>,
    /// The release the tutorial was published with. Only when published pages run again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<SourceRelease>,
    /// Why no picture of the tutorial was compared. Only when published pages run again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_compared: Option<String>,
}

/// Whether a count is left out of the report: only a run of published pages has changed ones.
fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// Counts over all tutorials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Summary {
    /// Tutorials that passed.
    pub tutorials_passed: usize,
    /// Tutorials that failed.
    pub tutorials_failed: usize,
    /// Tutorials that passed with a changed picture; left out when there is none.
    #[serde(skip_serializing_if = "is_zero")]
    pub tutorials_changed: usize,
    /// Steps that passed.
    pub steps_passed: usize,
    /// Steps that failed, optional ones included.
    pub steps_failed: usize,
    /// Steps that passed with a changed picture; left out when there is none.
    #[serde(skip_serializing_if = "is_zero")]
    pub steps_changed: usize,
    /// Steps not run because an earlier one failed.
    pub steps_skipped: usize,
}

/// `report.json` of a tutorial run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TutorialReport {
    /// [`TUTORIAL_REPORT_SCHEMA`].
    pub schema: u32,
    /// [`TUTORIAL_REPORT_KIND`].
    pub kind: &'static str,
    /// Every selected tutorial ran and passed.
    pub ok: bool,
    /// The release that was tested.
    pub release: ReleaseId,
    /// Where it was tested.
    pub host: Host,
    /// One entry per tutorial that has run.
    pub tutorials: Vec<TutorialResult>,
    /// The counts.
    pub summary: Summary,
}

impl TutorialReport {
    /// A report of `release` on this computer, with no tutorial yet.
    #[must_use]
    pub fn new(release: ReleaseId) -> Self {
        Self {
            schema: TUTORIAL_REPORT_SCHEMA,
            kind: TUTORIAL_REPORT_KIND,
            ok: false,
            release,
            host: Host {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
            },
            tutorials: Vec::new(),
            summary: Summary::default(),
        }
    }

    /// Adds the result of one tutorial and counts it.
    pub fn add(&mut self, result: TutorialResult) {
        match result.status {
            Status::Pass => self.summary.tutorials_passed += 1,
            Status::Changed => self.summary.tutorials_changed += 1,
            Status::Fail | Status::Skipped => self.summary.tutorials_failed += 1,
        }
        for step in &result.steps {
            match step.status {
                Status::Pass => self.summary.steps_passed += 1,
                Status::Fail => self.summary.steps_failed += 1,
                Status::Changed => self.summary.steps_changed += 1,
                Status::Skipped => self.summary.steps_skipped += 1,
            }
        }
        self.tutorials.push(result);
    }

    /// Marks the run as complete. A report of a stopped run keeps `ok: false`.
    pub fn finish(&mut self) {
        self.ok = self.summary.tutorials_failed == 0 && self.summary.tutorials_changed == 0;
    }

    /// 0 when every tutorial passed, 1 otherwise.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        u8::from(!self.ok)
    }
}

/// A tutorial's status from its steps: a failed optional step does not fail it.
#[must_use]
pub fn tutorial_status(steps: &[StepReport], error: Option<&StepError>) -> Status {
    let failed = error.is_some() || steps.iter().any(|s| s.status == Status::Fail && !s.optional);
    if failed { Status::Fail } else { Status::Pass }
}

/// What a page's steps may not hold, beyond what the parser refuses: a check value that is not JSON,
/// and the page starting an editor of its own.
fn step_problem(page: &TutorialPage) -> Option<String> {
    for step in &page.steps {
        for call in agent_steps(&step.actions) {
            if let Some(check) = &call.check
                && let Err(e) = serde_json::from_str::<serde_json::Value>(&check.value)
            {
                return Some(format!("line {}: expected value {}: {e}", call.line, check.value));
            }
        }
        for action in &step.actions {
            if let TutorialStep::Cli { line, args } = action
                && args.first().is_some_and(|a| a == "editor")
            {
                return Some(format!(
                    "line {line}: the runner starts the editor itself; show `regia editor` in a `text` fence"
                ));
            }
        }
    }
    None
}

/// Tutorial `id` from the `text` of its `page`; `None` when the page has no steps.
///
/// # Errors
///
/// What is wrong with the page, with its line.
pub fn parse_tutorial(id: &str, page: &str, text: &str) -> Result<Option<Tutorial>, Misuse> {
    let refuse = |problem: String| Misuse(format!("{page}: {problem}"));
    let Some(content) = tutorial_page(text).map_err(refuse)? else {
        return Ok(None);
    };
    match step_problem(&content) {
        Some(problem) => Err(refuse(problem)),
        None => Ok(Some(Tutorial {
            id: id.to_owned(),
            page: page.to_owned(),
            content,
        })),
    }
}

/// The tutorials of the book under `root`, in folder and file name order, or only the `wanted` ones
/// in the order given.
///
/// # Errors
///
/// [`Misuse`] for a page that is not well formed (with its line), two pages with one id, or a wanted
/// name that is no tutorial; an IO error of reading the book.
pub fn load_tutorials(root: &Path, wanted: &[String]) -> Result<Vec<Tutorial>> {
    let mut found: Vec<Tutorial> = Vec::new();
    for folder in FOLDERS {
        let dir = root.join("book").join(folder);
        if !dir.is_dir() {
            continue;
        }
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".md"))
            .collect();
        names.sort();
        for name in names {
            let page = format!("book/{folder}/{name}");
            let text = std::fs::read_to_string(dir.join(&name)).with_context(|| format!("reading {page}"))?;
            let id = name.trim_end_matches(".md");
            let Some(tutorial) = parse_tutorial(id, &page, &text)? else {
                continue;
            };
            if let Some(other) = found.iter().find(|t| t.id == id) {
                bail!(Misuse(format!(
                    "{page} and {} are both tutorial `{id}`",
                    other.page
                )));
            }
            found.push(tutorial);
        }
    }
    let known: Vec<String> = found.iter().map(|t| t.id.clone()).collect();
    if known.is_empty() {
        bail!(Misuse(
            "the book has no page with `sh,tutorial=<step-id>` fences".to_owned()
        ));
    }
    if wanted.is_empty() {
        return Ok(found);
    }
    let mut chosen: Vec<Tutorial> = Vec::new();
    for name in wanted {
        let id = name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(name)
            .trim_end_matches(".md");
        let Some(tutorial) = found.iter().find(|t| t.id == id) else {
            bail!(Misuse(format!(
                "unknown tutorial `{name}` (tutorials: {})",
                known.join(", ")
            )));
        };
        if !chosen.contains(tutorial) {
            chosen.push(tutorial.clone());
        }
    }
    Ok(chosen)
}

/// A new folder of this run's own inside `base`, deleted when dropped unless it is kept.
struct WorkDir {
    path: PathBuf,
    keep: bool,
}

impl WorkDir {
    fn new(base: &Path, keep: bool) -> Result<Self> {
        std::fs::create_dir_all(base).with_context(|| format!("creating {}", base.display()))?;
        let base = std::path::absolute(base)?;
        for n in 0..10_000_u32 {
            let path = base.join(format!("run-{}-{n}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path, keep }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            }
        }
        bail!("no free run folder in {}", base.display())
    }

    /// New home and projects folders for `name`.
    fn folders(&self, name: &str) -> Result<(PathBuf, PathBuf)> {
        let home = self.path.join(name).join("home");
        let projects = self.path.join(name).join("projects");
        for dir in [&home, &projects] {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        Ok((home, projects))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if self.keep {
            println!("walkthrough: kept {}", self.path.display());
        } else if let Err(e) = std::fs::remove_dir_all(&self.path) {
            eprintln!("walkthrough: {} was not deleted: {e}", self.path.display());
        }
    }
}

/// Whether `path`, which need not exist, is `root` or inside it.
fn is_inside(root: &Path, path: &Path) -> bool {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let Ok(path) = std::path::absolute(path) else {
        return false;
    };
    path.ancestors()
        .find_map(|a| std::fs::canonicalize(a).ok())
        .is_some_and(|existing| existing.starts_with(root))
}

/// Deletes what an earlier run of `tutorial` left in the report folder, and nothing else in it: the
/// folder may be one the caller uses for more.
fn clear_old_files(out: &Path, tutorial: &Tutorial) {
    let _ = std::fs::remove_file(out.join(format!("{}.log", tutorial.id)));
    for step in &tutorial.content.steps {
        let _ = std::fs::remove_file(out.join(format!("{}-{}.png", tutorial.id, step.id)));
    }
}

/// How the tutorials of a run are filmed.
#[derive(Debug, Clone)]
pub struct Studio {
    /// The picture, its speed and what is shown.
    pub take: Take,
    /// What must not be in a picture.
    pub private: Vec<Private>,
}

/// The steps a take runs, and how many of them only prepare the project.
#[derive(Debug)]
pub struct Plan {
    start: Start,
    /// The first step that is filmed.
    film_from: usize,
    last: usize,
    /// Where the project's state before each step is kept.
    states: Option<States>,
}

impl Plan {
    /// Every step from the first on, with no state kept.
    #[must_use]
    pub fn whole() -> Self {
        Self {
            start: Start::default(),
            film_from: 0,
            last: usize::MAX,
            states: None,
        }
    }
}

/// Plans the take of `tutorial` with the states kept in `out`, and puts the one it starts from into
/// the run's folders.
fn plan(
    tutorial: &Tutorial,
    release: &ReleaseId,
    take: &Take,
    out: &Path,
    home: &Path,
    projects: &Path,
) -> Result<Plan> {
    let page = &tutorial.content;
    let folder = out.join("states").join(&tutorial.id);
    let states = States::new(&folder, page, release, home, projects)?;
    let Some(id) = &take.retake else {
        states.clear()?;
        return Ok(Plan {
            states: Some(states),
            ..Plan::whole()
        });
    };
    let target = retaken_step(tutorial, id)?;
    let start = states.find(page, target);
    states.restore(&start)?;
    println!(
        "walkthrough: {} starts at step `{}` to film `{id}`",
        tutorial.id, page.steps[start.index].id
    );
    Ok(Plan {
        start,
        film_from: target,
        last: target,
        // A retake leaves the states of the full run as they are.
        states: None,
    })
}

/// The position of step `id` in `tutorial`.
fn retaken_step(tutorial: &Tutorial, id: &str) -> Result<usize, Misuse> {
    let steps = &tutorial.content.steps;
    steps.iter().position(|s| s.id == id).ok_or_else(|| {
        let known: Vec<&str> = steps.iter().map(|s| s.id.as_str()).collect();
        Misuse(format!(
            "--retake {id}: {} has no such step (steps: {})",
            tutorial.id,
            known.join(", ")
        ))
    })
}

/// Runs `tutorial` with `driver` and films it: the steps, the finished video in the project's folder,
/// and why there is none.
pub fn film(
    tutorial: &Tutorial,
    studio: &Studio,
    plan: Plan,
    driver: &mut dyn Driver,
    limits: &Limits,
    out: &Path,
) -> (Vec<StepReport>, Option<Footage>, Option<StepError>) {
    let Studio { take, private } = studio;
    let Plan {
        start,
        film_from,
        last,
        states,
    } = plan;
    if !start.folder.is_empty()
        && let Err(error) = driver.cd(&start.folder)
    {
        return (Vec::new(), None, Some(error));
    }
    let texts: Vec<String> = private.iter().map(|p| p.text.clone()).collect();
    let stem = take.file_stem(&tutorial.id);
    let mut filming = Filming::new(driver, take, &texts, &stem, film_from, states);
    let stretch = Stretch {
        first: start.index,
        last,
        vars: start.vars,
    };
    let shots = Some((out, tutorial.id.as_str()));
    let steps = run_stretch(&tutorial.content, &mut filming, limits, shots, stretch);
    let passed = tutorial_status(&steps, None) == Status::Pass;
    match filming.finish(passed) {
        Ok(Some(footage)) => (steps, Some(footage), None),
        // The failed step says why there was nothing to film.
        Ok(None) if !passed => (steps, None, None),
        Ok(None) => {
            let error = StepError::new(RECORD_NO_EDITOR, "the page has no project to open an editor on");
            (steps, None, Some(error))
        }
        Err(error) => (steps, None, Some(error)),
    }
}

/// Where a tutorial has its own folders and log.
pub(super) struct Place<'a> {
    /// Settings of the programs.
    pub home: &'a Path,
    /// Where the page's projects are made.
    pub projects: &'a Path,
    /// The report folder.
    pub out: &'a Path,
}

/// What playing a page's steps gives: the steps, a failure outside of them, and what the caller wants
/// besides.
pub(super) type Played<T> = (Vec<StepReport>, Option<StepError>, T);

/// What the tutorials of one run share: the release under test, a work folder outside any repository
/// and the report folder.
pub(super) struct Bench<'a> {
    /// The release under test.
    pub release: Release,
    work: WorkDir,
    out: &'a Path,
    no_gpu: bool,
    root: Option<&'a Path>,
    caller: &'a BTreeMap<String, String>,
}

impl<'a> Bench<'a> {
    /// Finds the release `args` names and makes the folders. `root` is the repository the tutorials
    /// must stay out of, when there is one.
    ///
    /// # Errors
    ///
    /// [`Misuse`]: a work folder inside `root`, or a folder that is not a release; an IO error.
    pub fn open(
        folder: &Path,
        args: &Options,
        root: Option<&'a Path>,
        out: &'a Path,
        caller: &'a BTreeMap<String, String>,
    ) -> Result<Self> {
        let base = args
            .work
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("regia-tutorials"));
        if root.is_some_and(|root| is_inside(root, &base)) {
            bail!(Misuse(format!(
                "--work {} is inside the repository; the tutorials run outside it",
                base.display()
            )));
        }
        let work = WorkDir::new(&base, args.keep)?;
        let (home, cwd) = work.folders("release-check")?;
        let env = clean_env(caller, &home, root, cfg!(windows));
        let release = release::open(folder, args.commit.as_deref(), root, &env, &cwd)?;
        std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
        Ok(Self {
            release,
            work,
            out,
            no_gpu: args.no_gpu,
            root,
            caller,
        })
    }

    /// The report folder.
    pub fn out(&self) -> &Path {
        self.out
    }

    /// Whether the editor starts without a GPU adapter.
    pub const fn no_gpu(&self) -> bool {
        self.no_gpu
    }

    /// Runs `tutorial` in new folders called `folder`: `play` runs its steps with the driver it gets.
    ///
    /// # Errors
    ///
    /// An IO error of the harness itself, or one of `play`. A failed step is in the result.
    pub fn run<T>(
        &self,
        tutorial: &Tutorial,
        folder: &str,
        play: impl FnOnce(&mut LiveDriver, &Place<'_>) -> Result<Played<T>>,
    ) -> Result<(TutorialResult, T)> {
        clear_old_files(self.out, tutorial);
        let (home, projects) = self.work.folders(folder)?;
        let env = clean_env(self.caller, &home, self.root, cfg!(windows));
        let log = format!("{}.log", tutorial.id);
        let started = Instant::now();
        let mut driver = LiveDriver::new(&self.release, &env, &projects, &self.out.join(&log), self.no_gpu)
            .with_context(|| format!("starting tutorial {}", tutorial.id))?;
        let place = Place {
            home: &home,
            projects: &projects,
            out: self.out,
        };
        let (steps, error, rest) = play(&mut driver, &place)?;
        let ended = driver.finish().err();
        let error = error.or(ended);
        let result = TutorialResult {
            status: tutorial_status(&steps, error.as_ref()),
            seconds: started.elapsed().as_secs_f64(),
            adapter: driver.adapter().map(str::to_owned),
            steps,
            error,
            ..TutorialResult::empty(&tutorial.id, &tutorial.page, &tutorial.content.title)
        };
        Ok((result, rest))
    }
}

impl TutorialResult {
    /// The entry of a tutorial before any step has run.
    pub(super) fn empty(id: &str, page: &str, title: &str) -> Self {
        Self {
            id: id.to_owned(),
            page: page.to_owned(),
            title: title.to_owned(),
            status: Status::Skipped,
            seconds: 0.0,
            adapter: None,
            log: format!("{id}.log"),
            steps: Vec::new(),
            error: None,
            recording: None,
            published: None,
            not_compared: None,
        }
    }
}

/// Runs a page of the book, and films it into the report folder when there is a `studio`.
fn run_one(tutorial: &Tutorial, bench: &Bench<'_>, studio: Option<&Studio>) -> Result<TutorialResult> {
    let limits = Limits::default();
    let (mut result, recording) = bench.run(tutorial, &tutorial.id, |driver, place| {
        let out = place.out;
        let Some(studio) = studio else {
            let shots = Some((out, tutorial.id.as_str()));
            let steps = run_page(&tutorial.content, driver, &limits, shots);
            return Ok((steps, None, None));
        };
        let Studio { take, private } = studio;
        let release = &bench.release.id;
        driver.end_editor_with_us();
        let plan = plan(tutorial, release, take, out, place.home, place.projects)?;
        footage::delete(out, &take.file_stem(&tutorial.id));
        let (steps, footage, error) = film(tutorial, studio, plan, driver, &limits, out);
        let Some(footage) = footage else {
            return Ok((steps, error, None));
        };
        match footage::write(out, tutorial, release, take, &footage, &steps, private) {
            Ok(recording) => Ok((steps, error, Some(recording))),
            Err(error) => Ok((steps, Some(error), None)),
        }
    })?;
    result.recording = recording;
    Ok(result)
}

/// Writes `report` as `report.json` into `out`.
pub(super) fn write_report(out: &Path, report: &TutorialReport) -> Result<()> {
    let path = out.join("report.json");
    std::fs::write(&path, serde_json::to_string_pretty(report)? + "\n")
        .with_context(|| format!("writing {}", path.display()))
}

/// Runs the tutorials `args` names against its release folder, with `caller` as the environment the
/// clean one is made from, and writes the report into `out`.
///
/// # Errors
///
/// [`Misuse`], before any tutorial has run, or an IO error of the harness itself. A failed tutorial is
/// not an error: it is in the report.
pub fn run_with(
    root: &Path,
    args: &Options,
    out: &Path,
    caller: &BTreeMap<String, String>,
) -> Result<TutorialReport> {
    let Some(folder) = &args.release else {
        bail!(Misuse("a tutorial run needs --release DIR".to_owned()));
    };
    let tutorials = load_tutorials(root, &args.tutorials)?;
    let studio = Take::from_options(args)?.map(|take| Studio {
        take,
        private: footage::private_texts(caller, footage::host_name().as_deref()),
    });
    if let Some(step) = studio.as_ref().and_then(|s| s.take.retake.as_deref()) {
        for tutorial in &tutorials {
            retaken_step(tutorial, step)?;
        }
    }
    let bench = Bench::open(folder, args, Some(root), out, caller)?;
    let mut report = TutorialReport::new(bench.release.id.clone());
    println!(
        "walkthrough: Regia {} ({}), {} tutorial(s)",
        report.release.version,
        report.release.commit.as_deref().unwrap_or("commit unknown"),
        tutorials.len()
    );
    // Written before the first tutorial and after each one, so a stopped run leaves what it finished
    // and never an earlier run's result.
    write_report(out, &report)?;
    for tutorial in &tutorials {
        let result = run_one(tutorial, &bench, studio.as_ref())?;
        print_result(&result);
        report.add(result);
        write_report(out, &report)?;
    }
    report.finish();
    write_report(out, &report)?;
    Ok(report)
}

/// Prints the result of one tutorial, a line per step.
pub(super) fn print_result(result: &TutorialResult) {
    let word = |status| match status {
        Status::Pass => "pass",
        Status::Fail => "FAIL",
        Status::Changed => "changed",
        Status::Skipped => "skip",
    };
    println!("{} {} ({:.1} s)", word(result.status), result.id, result.seconds);
    for step in &result.steps {
        println!("  {} {}: {}", word(step.status), step.id, step.title);
        if let Some(error) = &step.error {
            let line = error.line.unwrap_or(step.line);
            let cause = step.cause.map_or_else(String::new, |c| format!("{}: ", c.name()));
            println!(
                "       {}:{line}: {cause}{}: {}",
                result.page, error.code, error.message
            );
        }
        if let Some(picture) = &step.picture {
            println!("       {}", picture.line());
        }
    }
    if let Some(error) = &result.error {
        println!("       after the last step: {}: {}", error.code, error.message);
    }
    if let Some(reason) = &result.not_compared {
        println!("       pictures not compared: {reason}");
    }
    if let Some(recording) = &result.recording {
        println!(
            "       {}: {:.1} s, {} frames",
            recording.video, recording.seconds, recording.frames
        );
    }
}

/// Prints the steps of `tutorials`.
pub(super) fn list(tutorials: &[Tutorial]) {
    for tutorial in tutorials {
        println!("{} ({}): {}", tutorial.id, tutorial.page, tutorial.content.title);
        for step in &tutorial.content.steps {
            let mut flags: Vec<String> = Vec::new();
            if step.optional {
                flags.push("optional".to_owned());
            }
            if step.screenshot {
                flags.push("screenshot".to_owned());
            }
            if let Some(limit) = step.limit {
                flags.push(format!("limit {} s", limit.as_secs()));
            }
            if let Some(corner) = &step.corner {
                flags.push(corner.map_or_else(
                    || "corner off".to_owned(),
                    |c| format!("corner {} {} %", c.at.name(), c.percent),
                ));
            }
            let flags = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join(", "))
            };
            println!("  {}{flags}: {}", step.id, step.title);
            for action in &step.actions {
                match action {
                    TutorialStep::Cli { args, .. } => println!("    regia {}", args.join(" ")),
                    TutorialStep::Cd { dir, .. } => println!("    cd {dir}"),
                    TutorialStep::Agent(call) => {
                        let check = call.check.as_ref().map_or_else(String::new, |c| {
                            let word = if c.until { "until" } else { "expect" };
                            format!("  # {word} {} == {}", c.pointer, c.value)
                        });
                        println!("    {} {}{check}", call.method, call.params);
                    }
                }
            }
        }
    }
}

/// The tutorial mode of `cargo xtask walkthrough`.
///
/// # Errors
///
/// As [`run_with`].
pub fn run_tutorials(root: &Path, args: &Options) -> Result<ExitCode> {
    if args.list {
        list(&load_tutorials(root, &args.tutorials)?);
        return Ok(ExitCode::SUCCESS);
    }
    let out = args.out.clone().unwrap_or_else(|| root.join("target/tutorials"));
    let report = run_with(root, args, &out, &caller_env())?;
    let counts = report.summary;
    println!(
        "walkthrough: {} of {} tutorial(s) passed; steps: {} passed, {} failed, {} skipped; {}",
        counts.tutorials_passed,
        report.tutorials.len(),
        counts.steps_passed,
        counts.steps_failed,
        counts.steps_skipped,
        out.join("report.json").display()
    );
    Ok(ExitCode::from(report.exit_code()))
}
