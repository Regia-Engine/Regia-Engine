// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask walkthrough`: the getting-started path, run as a stranger would (ADR-2954).
//!
//! The rehearsal of the v1.0 row "an outside tester goes from the book to a packaged template". It
//! is **not** that proof: it runs on an engine machine with the engine team's toolchain and caches,
//! and the real outside tester is arranged outside this tool.
//!
//! The commands come from the book. A shell fence whose info string carries `walkthrough=<stage>`
//! (```` ```sh,walkthrough=install ````, optionally `,template=<id>`) is extracted from the pages in
//! [`PAGES`] and run literally by `sh`, with only the substitutions in [`substitutions`] (the
//! archive version placeholder). Every stage runs in a stranger's environment: a temporary `HOME`, a
//! working directory outside the repository, no `REGIA_*` or `FERRITE_*` variables and no repository
//! path on `PATH`. A terminal session is modelled per template: the environment and the working
//! directory a stage leaves behind are what the next stage of that template starts with, as in one
//! terminal window (the `export PATH=…` of the install page reaches later stages that way).
//!
//! Stages, in order (`--stage` runs only the named ones against the state a `--keep` run left):
//!
//! | Stage | Source | What runs |
//! |---|---|---|
//! | `engine-package` | harness | `regia engine package` of this checkout, archived as `regia-engine-<version>.tar.gz` |
//! | `install` | `book/start/install.md` | unpack the archive, build the tools, put them on `PATH` |
//! | `verify` | `book/start/install.md` | `regia engine verify` of the unpacked copy |
//! | `doctor` | `book/start/install.md` | `regia doctor` |
//! | `new` | getting-started, quick start, tutorials | `regia new` for every template |
//! | `smoke` | running, quick start, networked game | the game runs a few frames headless and exits |
//! | `cook` | running | `regia cook` |
//! | `package` | getting-started | `regia package --platform linux` |
//! | `run-package` | harness | unpack the package elsewhere, run its binary with `--exit-after-frames` |
//! | `upgrade` | running | `regia upgrade-project`, which must change no project file |
//! | `android` | running | `cargo ndk -t arm64-v8a check` of the `blank` project's Android crate |
//!
//! Output: `target/walkthrough/report.json` and one log per stage (and template). One
//! `CARGO_TARGET_DIR` is shared by the generated projects; the report lists that and every other
//! difference from a clean machine.
//!
//! With `--release DIR` the tool runs the book's tutorials against the packaged editor and `regia` of
//! that folder instead ([`tutorial`], ADR-16894; the runner is `regia_cli::walkthrough`) and writes
//! `target/tutorials/report.json`. `--record` also films them ([`record`], ADR-16955).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use clap::Args as ClapArgs;

mod env;
mod fences;
mod findings;
#[cfg(test)]
mod record_tests;
mod report;
mod stages;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tutorial_tests;

pub use env::*;
pub use fences::*;
pub use findings::*;
pub use regia_cli::walkthrough::env::{caller_env, clean_env};
pub use regia_cli::walkthrough::{
    EXIT_MISUSE, Misuse, Options, footage, record, release, retake, steps, tutorial,
};
pub use report::*;
pub use stages::{desktop_exec, release_binary_name, snapshot_changes};

/// Arguments of `cargo xtask walkthrough`.
#[derive(ClapArgs, Debug, Clone, Default)]
pub struct Args {
    /// Run only these stages (repeatable), against the state a `--keep` run left in `--work`.
    #[arg(long = "stage")]
    pub stages: Vec<String>,
    /// Only these templates (repeatable); default: all of them.
    #[arg(long = "template")]
    pub templates: Vec<String>,
    /// Keep the work directory (temporary home, engine copy or logs, projects, shared target).
    #[arg(long)]
    pub keep: bool,
    /// Work directory (default: `regia-walkthrough` under the system temp directory). A tutorial run
    /// makes a new folder in it and leaves the rest alone.
    #[arg(long)]
    pub work: Option<PathBuf>,
    /// Print the commands each stage or step would run, and check the fences; run nothing.
    #[arg(long)]
    pub list: bool,
    /// A `regia` binary built from this checkout for the `engine-package` stage (default:
    /// `cargo run -p regia_cli`, which may rebuild the engine under the CLI's own feature set).
    #[arg(long)]
    pub regia: Option<PathBuf>,
    /// Run the book's tutorials against the packaged editor and `regia` in this release folder.
    #[arg(long, value_name = "DIR")]
    pub release: Option<PathBuf>,
    /// With `--release`: only these tutorials (repeatable; the page's file name without `.md`).
    #[arg(long = "tutorial", value_name = "ID")]
    pub tutorials: Vec<String>,
    /// With `--release`: the commit the release was built from, for a folder that carries no stamp.
    #[arg(long, value_name = "SHA")]
    pub commit: Option<String>,
    /// With `--release`: start the editor without a GPU adapter; screenshot checks are not made.
    #[arg(long)]
    pub no_gpu: bool,
    /// With `--release`: the report folder (default: `target/tutorials`).
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
    /// With `--release`: film each tutorial. Writes a WebM video, a JSON file with each step's times
    /// and a WebVTT caption file into the report folder.
    #[arg(long)]
    pub record: bool,
    /// With `--record`: `1080p` (default), `1440p` or `4k`.
    #[arg(long, value_name = "SIZE")]
    pub size: Option<String>,
    /// With `--record`: an upright 9:16 picture instead of 16:9.
    #[arg(long)]
    pub vertical: bool,
    /// With `--record`: frames per second, 1 to 60 (default: 30).
    #[arg(long, value_name = "N")]
    pub fps: Option<u32>,
    /// With `--record`: words per minute, 60 to 400 (default: 150). A step lasts at least as long as
    /// its text takes to read at this speed.
    #[arg(long, value_name = "WPM")]
    pub reading_speed: Option<u32>,
    /// With `--record`: leave captions and pressed keys out of the picture. The steps keep their
    /// times, so the video can be laid over one that has them.
    #[arg(long)]
    pub no_overlay: bool,
    /// With `--record` and one `--tutorial`: film only this step, from the project as an earlier
    /// `--record` run into the same report folder left it.
    #[arg(long, value_name = "STEP")]
    pub retake: Option<String>,
}

impl Args {
    /// What the tutorial mode needs of the flags.
    #[must_use]
    pub fn options(&self) -> Options {
        Options {
            release: self.release.clone(),
            tutorials: self.tutorials.clone(),
            commit: self.commit.clone(),
            no_gpu: self.no_gpu,
            out: self.out.clone(),
            keep: self.keep,
            work: self.work.clone(),
            list: self.list,
            record: self.record,
            size: self.size.clone(),
            vertical: self.vertical,
            fps: self.fps,
            reading_speed: self.reading_speed,
            no_overlay: self.no_overlay,
            retake: self.retake.clone(),
        }
    }

    /// The first flag that belongs to the other mode, if any.
    fn wrong_mode_flag(&self) -> Option<&'static str> {
        if self.release.is_some() || (self.list && !self.tutorials.is_empty()) {
            [
                (!self.stages.is_empty(), "--stage"),
                (!self.templates.is_empty(), "--template"),
                (self.regia.is_some(), "--regia"),
            ]
            .into_iter()
            .find_map(|(set, flag)| set.then_some(flag))
        } else {
            [
                (!self.tutorials.is_empty(), "--tutorial"),
                (self.commit.is_some(), "--commit"),
                (self.no_gpu, "--no-gpu"),
                (self.out.is_some(), "--out"),
                (self.record, "--record"),
                (self.size.is_some(), "--size"),
                (self.vertical, "--vertical"),
                (self.fps.is_some(), "--fps"),
                (self.reading_speed.is_some(), "--reading-speed"),
                (self.no_overlay, "--no-overlay"),
                (self.retake.is_some(), "--retake"),
            ]
            .into_iter()
            .find_map(|(set, flag)| set.then_some(flag))
        }
    }
}

/// Runs `cargo xtask walkthrough`: exit code 0 when everything passed, 1 when a stage or a tutorial
/// failed, [`EXIT_MISUSE`] when the tool was called wrongly.
///
/// # Errors
///
/// A malformed fence of the shell stages, or an IO error of the harness itself.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let tutorials = args.release.is_some() || (args.list && !args.tutorials.is_empty());
    let result = match args.wrong_mode_flag() {
        Some(flag) if tutorials => Err(Misuse(format!(
            "{flag} belongs to the shell stages; a tutorial run (--release, --tutorial) does not take it"
        ))
        .into()),
        Some(flag) => Err(Misuse(format!("{flag} needs --release DIR (the release folder to test)")).into()),
        None if tutorials => tutorial::run_tutorials(root, &args.options()),
        None => stages::run_stages(root, args),
    };
    match result {
        Err(e) if e.is::<Misuse>() => {
            eprintln!("walkthrough: {e}");
            Ok(ExitCode::from(EXIT_MISUSE))
        }
        other => other,
    }
}
