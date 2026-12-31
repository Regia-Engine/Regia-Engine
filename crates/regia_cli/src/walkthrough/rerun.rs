// SPDX-License-Identifier: MPL-2.0
//! `regia walkthrough MANIFEST`: published tutorials run again against an installed release
//! (`book/agents/walkthrough.md`).
//!
//! The page that runs is the published copy, never the book's present one. A tutorial that was
//! published with a recording is filmed the same way, and the last picture of each step is compared
//! with the published one in the region the step points at ([`super::compare`]). The new video is not
//! kept.
//!
//! A tutorial whose release crashes, hangs or cannot be started fails, and the next one runs: every
//! program under test is a process of its own, and the report is written after each tutorial.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use super::compare::{self, PictureReport};
use super::env::caller_env;
use super::footage::{self, Private};
use super::published::{self, Film, Manifest, Published};
use super::record::Footage;
use super::steps::{Compared, Limits, Status, StepError, StepReport, run_page};
use super::tutorial::{
    Bench, Plan, Studio, Tutorial, TutorialReport, TutorialResult, film, list, print_result, tutorial_status,
    write_report,
};
use super::{Misuse, Options};

/// Exit code of a run in which every tutorial still works and a picture has changed.
pub const EXIT_CHANGED: u8 = 3;
/// Exit code of a run with a broken tutorial.
pub const EXIT_BROKEN: u8 = 1;
/// The report folder when none is given, in the current folder.
pub const OUT_FOLDER: &str = "tutorial-rerun";
/// Error code of a published page this release's reader refuses.
pub const PAGE_REFUSED: &str = "page_refused";
/// Error code of a tutorial the runner could not run.
pub const RUNNER_FAILED: &str = "runner_failed";

/// What kind of failure a failed step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// What the step names is not there: a control, a node, a menu entry, a method.
    ControlGone,
    /// A check read another text than the page expects.
    TextChanged,
    /// A check read another value that is not text.
    ValueDiffers,
    /// The step took longer than its limit, or what it waits for never came.
    Timeout,
    /// The editor ended or stopped answering its connection.
    Crashed,
    /// A `regia` command of the page failed.
    CommandFailed,
    /// Any other error; its code says which.
    Other,
}

impl Cause {
    /// The name in the report.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ControlGone => "control_gone",
            Self::TextChanged => "text_changed",
            Self::ValueDiffers => "value_differs",
            Self::Timeout => "timeout",
            Self::Crashed => "crashed",
            Self::CommandFailed => "command_failed",
            Self::Other => "other",
        }
    }

    /// The kind of `error`. The editor's codes for a missing thing are many and name the thing
    /// (`unknown_control`, `widget_not_found`, `no_game_widget`), so they are told by their words.
    #[must_use]
    pub fn of(error: &StepError) -> Self {
        /// The editor's code for a method it does not have.
        const NO_METHOD: &str = "F0008";
        let code = error.code.as_str();
        match code {
            "step_timeout" | "until_timeout" | "wait_unsatisfied" => return Self::Timeout,
            "editor_exited" | "connection_failed" => return Self::Crashed,
            "cli_failed" => return Self::CommandFailed,
            // The page never made a project, which is a fault of its commands.
            "no_project" => return Self::Other,
            NO_METHOD => return Self::ControlGone,
            _ => {}
        }
        match error.compared {
            Some(Compared::Texts) => return Self::TextChanged,
            Some(Compared::Values) => return Self::ValueDiffers,
            None if code == "expect_failed" => return Self::ValueDiffers,
            None => {}
        }
        let missing = code.contains("not_found")
            || code.starts_with("no_")
            || code.ends_with("_gone")
            || code.split('_').any(|word| word == "unknown");
        if missing { Self::ControlGone } else { Self::Other }
    }
}

/// Whether `error` is of the filming and not of the tutorial. A crash or a hang counts for the
/// tutorial also while it is filmed.
fn is_of_filming(error: &StepError) -> bool {
    let called = error
        .method
        .as_deref()
        .is_some_and(|m| m.starts_with("presenter."));
    (called || error.code.starts_with("record_"))
        && !matches!(Cause::of(error), Cause::Crashed | Cause::Timeout)
}

/// The names of the two pictures kept for a changed step. Step ids have no dot, so they are never the
/// name of a failed step's screenshot.
fn picture_names(tutorial: &str, step: &str) -> [String; 2] {
    ["recorded", "rerun"].map(|which| format!("{tutorial}-{step}.{which}.png"))
}

/// Compares the last picture of each passed step in `footage` with the one in `film`, in the region the
/// published step points at. A step whose picture differs by more than `limit` becomes
/// [`Status::Changed`], and both pictures are written into `out`.
///
/// # Errors
///
/// Why the videos cannot be compared, or not to the end. The steps compared before keep their result.
pub fn compare_steps(
    tutorial: &Tutorial,
    film: &Film,
    footage: &Footage,
    steps: &mut [StepReport],
    limit: f64,
    out: &Path,
) -> Result<(), String> {
    let side = &film.side;
    if side.steps.iter().all(|step| step.highlight.is_none()) {
        return Err("the published recording points at no control in any step".to_owned());
    }
    if (footage.width, footage.height) != (side.width, side.height) {
        return Err(format!(
            "this release records {} x {} pixels, the published recording has {} x {}",
            footage.width, footage.height, side.width, side.height
        ));
    }
    let mut published = compare::Film::open(&film.video)?;
    let mut present = compare::Film::open(&footage.file)?;
    for (index, step) in tutorial.content.steps.iter().enumerate() {
        let Some(report) = steps
            .iter_mut()
            .find(|r| r.id == step.id && r.status == Status::Pass)
        else {
            continue;
        };
        let Some(before) = side.steps.iter().find(|s| s.id == step.id && s.filmed) else {
            continue;
        };
        let Some(region) = before.highlight else {
            continue;
        };
        let mut picture = PictureReport {
            region,
            difference: None,
            limit,
            recorded: None,
            rerun: None,
            reason: None,
        };
        let span = footage.steps.iter().find(|s| s.index == index && s.filmed);
        // The last picture has the step's result, and no moving pointer.
        let lasts = span.map(|s| (before.end_frame.checked_sub(1), s.end.checked_sub(1)));
        let Some((Some(old), Some(new))) = lasts else {
            picture.reason = Some("the step is not in both videos".to_owned());
            report.picture = Some(picture);
            continue;
        };
        let old = published
            .frame(old)
            .map_err(|e| format!("{}: {e}", film.video.display()))?;
        let new = present
            .frame(new)
            .map_err(|e| format!("the video of this run: {e}"))?;
        picture.difference = Some(compare::difference(&old, &new, region));
        if picture.changed() {
            report.status = Status::Changed;
            let [recorded, rerun] = picture_names(&tutorial.id, &step.id);
            let written = old
                .write_png(&out.join(&recorded))
                .and_then(|()| new.write_png(&out.join(&rerun)));
            match written {
                Ok(()) => {
                    picture.recorded = Some(recorded);
                    picture.rerun = Some(rerun);
                }
                Err(e) => picture.reason = Some(format!("the pictures were not written: {e}")),
            }
        }
        report.picture = Some(picture);
    }
    Ok(())
}

/// Runs `tutorial` as it was published. The result says why its pictures were not compared.
fn play(
    tutorial: &Tutorial,
    published: &Published,
    bench: &Bench<'_>,
    private: &[Private],
    manifest: &Manifest,
) -> Result<TutorialResult> {
    let limits = Limits::default();
    let unfilmed = |folder: &str, why: String| -> Result<TutorialResult> {
        let (mut result, ()) = bench.run(tutorial, folder, |driver, place| {
            let shots = Some((place.out, tutorial.id.as_str()));
            Ok((run_page(&tutorial.content, driver, &limits, shots), None, ()))
        })?;
        result.not_compared = Some(why);
        Ok(result)
    };
    let Some(recording) = &published.film else {
        return unfilmed(
            &tutorial.id,
            "the tutorial was published without a recording".to_owned(),
        );
    };
    if bench.no_gpu() {
        return unfilmed(
            &tutorial.id,
            "--no-gpu: there is no adapter to draw pictures with".to_owned(),
        );
    }
    let studio = Studio {
        take: recording.take.clone(),
        private: private.to_vec(),
    };
    let (mut result, not_compared) = bench.run(tutorial, &tutorial.id, |driver, place| {
        driver.end_editor_with_us();
        let (mut steps, footage, error) = film(tutorial, &studio, Plan::whole(), driver, &limits, place.out);
        let compared = match &footage {
            Some(footage) => {
                let limit = manifest.picture_limit;
                compare_steps(tutorial, recording, footage, &mut steps, limit, place.out)
            }
            None => Err(error.as_ref().map_or_else(
                || "a step failed, so there is no whole video".to_owned(),
                |e| format!("{}: {}", e.code, e.message),
            )),
        };
        // The tutorial has run to its end without what only the filming lacks.
        let error = error.filter(|e| !is_of_filming(e));
        Ok((steps, error, compared.err()))
    })?;
    let stopped = result
        .steps
        .iter()
        .filter(|step| step.status == Status::Fail)
        .find_map(|step| step.error.as_ref().filter(|e| is_of_filming(e)));
    if let Some(error) = stopped {
        let why = format!("{}: {}", error.code, error.message);
        return unfilmed(&format!("{}-unfilmed", tutorial.id), why);
    }
    result.not_compared = not_compared;
    Ok(result)
}

/// Runs one entry of the manifest. Whatever goes wrong is in the result.
fn run_one(entry: &Published, bench: &Bench<'_>, private: &[Private], manifest: &Manifest) -> TutorialResult {
    let refused = |title: &str, code: &str, message: String| TutorialResult {
        status: Status::Fail,
        error: Some(StepError::new(code, message)),
        ..TutorialResult::empty(&entry.id, &entry.page, title)
    };
    let mut result = match &entry.tutorial {
        Err(problem) => refused("", PAGE_REFUSED, problem.clone()),
        Ok(tutorial) => {
            for step in &tutorial.content.steps {
                for name in picture_names(&tutorial.id, &step.id) {
                    let _ = std::fs::remove_file(bench.out().join(name));
                }
            }
            play(tutorial, entry, bench, private, manifest)
                .unwrap_or_else(|e| refused(&tutorial.content.title, RUNNER_FAILED, format!("{e:#}")))
        }
    };
    for step in &mut result.steps {
        step.cause = step.error.as_ref().map(Cause::of);
    }
    result.status = tutorial_status(&result.steps, result.error.as_ref());
    if result.status == Status::Pass && result.steps.iter().any(|s| s.status == Status::Changed) {
        result.status = Status::Changed;
    }
    result.published = Some(entry.release.clone());
    result
}

/// The release folder the running program is part of.
fn own_folder() -> Result<PathBuf> {
    let program = std::env::current_exe().context("finding the folder of the running program")?;
    let folder = program.parent().map(Path::to_path_buf);
    folder.with_context(|| format!("{} has no folder", program.display()))
}

/// Runs the tutorials of the manifest at `path` against the release `args` names, or the one this
/// program is part of, and writes the report into `out`. `caller` is the environment the programs'
/// clean one is made from.
///
/// # Errors
///
/// [`Misuse`], before any tutorial has run, or an IO error of the report. A tutorial that fails or
/// cannot be run is in the report.
pub fn run_with(
    path: &Path,
    args: &Options,
    out: &Path,
    caller: &BTreeMap<String, String>,
) -> Result<TutorialReport> {
    let manifest = published::load(path, &args.tutorials)?;
    let private = footage::private_texts(caller, footage::host_name().as_deref());
    let folder = args.release.clone().map_or_else(own_folder, Ok)?;
    let bench = Bench::open(&folder, args, None, out, caller)?;
    let mut report = TutorialReport::new(bench.release.id.clone());
    println!(
        "walkthrough: Regia {} ({}), {} published tutorial(s)",
        report.release.version,
        report.release.commit.as_deref().unwrap_or("commit unknown"),
        manifest.tutorials.len()
    );
    // Written before the first tutorial and after each one: a stopped run leaves what it finished.
    write_report(out, &report)?;
    for entry in &manifest.tutorials {
        let result = run_one(entry, &bench, &private, &manifest);
        print_result(&result);
        report.add(result);
        write_report(out, &report)?;
    }
    report.finish();
    write_report(out, &report)?;
    Ok(report)
}

/// The exit code of a finished run: [`EXIT_BROKEN`] when a tutorial failed, [`EXIT_CHANGED`] when none
/// failed and a picture changed, 0 when all passed.
#[must_use]
pub fn exit_code(report: &TutorialReport) -> u8 {
    if report.summary.tutorials_failed > 0 {
        EXIT_BROKEN
    } else if report.summary.tutorials_changed > 0 {
        EXIT_CHANGED
    } else {
        0
    }
}

/// `regia walkthrough`: the exit code of the run.
///
/// # Errors
///
/// As [`run_with`].
pub fn run(path: &Path, args: &Options) -> Result<u8> {
    if args.list {
        for entry in published::load(path, &args.tutorials)?.tutorials {
            match entry.tutorial {
                Ok(tutorial) => list(&[tutorial]),
                Err(problem) => println!("{} ({}): {PAGE_REFUSED}: {problem}", entry.id, entry.page),
            }
        }
        return Ok(0);
    }
    let out = args.out.clone().unwrap_or_else(|| PathBuf::from(OUT_FOLDER));
    let report = run_with(path, args, &out, &caller_env())?;
    let counts = report.summary;
    println!(
        "walkthrough: {} of {} tutorial(s) passed, {} changed, {} broken; {}",
        counts.tutorials_passed,
        report.tutorials.len(),
        counts.tutorials_changed,
        counts.tutorials_failed,
        out.join("report.json").display()
    );
    Ok(exit_code(&report))
}

/// Whether `error` is about how the command was called, which has its own exit code.
#[must_use]
pub fn is_misuse(error: &anyhow::Error) -> bool {
    error.is::<Misuse>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_named_by_its_code() {
        let cases = [
            ("unknown_control", Cause::ControlGone),
            ("widget_not_found", Cause::ControlGone),
            ("menu_unknown_path", Cause::ControlGone),
            ("no_game_widget", Cause::ControlGone),
            ("collab_gone", Cause::ControlGone),
            ("F0008", Cause::ControlGone),
            ("expect_failed", Cause::ValueDiffers),
            ("until_timeout", Cause::Timeout),
            ("step_timeout", Cause::Timeout),
            ("wait_unsatisfied", Cause::Timeout),
            ("editor_exited", Cause::Crashed),
            ("connection_failed", Cause::Crashed),
            ("cli_failed", Cause::CommandFailed),
            ("bad_params", Cause::Other),
            ("no_project", Cause::Other),
        ];
        for (code, cause) in cases {
            assert_eq!(Cause::of(&StepError::new(code, "")), cause, "{code}");
            let named = serde_json::to_value(cause).expect("a name");
            assert_eq!(named, cause.name());
        }
        let mut error = StepError::new("expect_failed", "");
        error.compared = Some(Compared::Texts);
        assert_eq!(Cause::of(&error), Cause::TextChanged);
    }

    #[test]
    fn exit_codes_tell_broken_from_changed() {
        let release = super::super::release::ReleaseId {
            folder: "release".to_owned(),
            version: "9.8.7".to_owned(),
            commit: None,
            stamp_source: "none".to_owned(),
            editor: "regia-editor".to_owned(),
            regia: "regia".to_owned(),
        };
        let cases: [(&[Status], u8, bool); 5] = [
            (&[Status::Pass, Status::Pass], 0, true),
            (&[Status::Pass, Status::Changed], EXIT_CHANGED, false),
            (&[Status::Fail, Status::Pass], EXIT_BROKEN, false),
            (&[Status::Changed, Status::Fail], EXIT_BROKEN, false),
            (&[Status::Fail, Status::Changed], EXIT_BROKEN, false),
        ];
        for (statuses, code, ok) in cases {
            let mut report = TutorialReport::new(release.clone());
            for status in statuses {
                report.add(TutorialResult {
                    status: *status,
                    ..TutorialResult::empty("demo", "demo.md", "Demo")
                });
            }
            report.finish();
            assert_eq!((exit_code(&report), report.ok), (code, ok), "{statuses:?}");
        }
        assert!(![0, EXIT_BROKEN, super::super::EXIT_MISUSE].contains(&EXIT_CHANGED));
    }

    #[test]
    fn a_crash_while_filming_is_the_tutorials() {
        let mut error = StepError::new("editor_exited", "");
        error.method = Some("presenter.record_hold".to_owned());
        assert!(!is_of_filming(&error));
        error.code = "bad_state".to_owned();
        assert!(is_of_filming(&error));
        assert!(is_of_filming(&StepError::new("record_failed", "")));
        assert!(!is_of_filming(&StepError::new("unknown_control", "")));
    }
}
