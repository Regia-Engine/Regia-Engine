// SPDX-License-Identifier: MPL-2.0
//! The tutorial runner: the pages of the book as checked walkthroughs of a release folder
//! (ADR-16894, ADR-16955, ADR-16989, `book/agents/walkthrough.md`).
//!
//! Two commands share it. `cargo xtask walkthrough --release DIR` runs the pages of a repository's
//! book ([`tutorial`]). `regia walkthrough MANIFEST` runs published pages again, from an installed
//! release and without a repository ([`rerun`]).
//!
//! | Module | What it holds |
//! |---|---|
//! | [`release`] | finding the programs of a release folder and what it is |
//! | [`steps`] | the steps of a page, their checks and their results |
//! | [`editor`] | the driver that starts the release's programs |
//! | [`record`], [`footage`], [`retake`] | filming a run, the files beside the video, one step again |
//! | [`published`] | the manifest of published tutorials |
//! | [`compare`] | two recordings of one step, compared in the region the step points at |

use std::path::PathBuf;

pub mod compare;
pub mod editor;
pub mod env;
pub mod footage;
pub mod picture;
pub mod published;
pub mod record;
pub mod release;
pub mod rerun;
pub mod retake;
pub mod steps;
pub mod tutorial;

/// Exit code of a run that could not start because of how it was called.
pub const EXIT_MISUSE: u8 = 2;

/// The tool was called wrongly: an unknown name, flags that do not go together, or a folder that is
/// not a release. Ends the run with exit code [`EXIT_MISUSE`] before anything is run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misuse(pub String);

impl std::fmt::Display for Misuse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Misuse {}

/// What a command asks of a tutorial run, whichever command it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// The release folder to test.
    pub release: Option<PathBuf>,
    /// Only these tutorials; empty for all.
    pub tutorials: Vec<String>,
    /// The commit the release was built from, for a folder that carries no stamp.
    pub commit: Option<String>,
    /// Start the editor without a GPU adapter.
    pub no_gpu: bool,
    /// The report folder.
    pub out: Option<PathBuf>,
    /// Keep the work folder.
    pub keep: bool,
    /// The folder the run's own work folder is made in.
    pub work: Option<PathBuf>,
    /// Print the steps and run nothing.
    pub list: bool,
    /// Film each tutorial.
    pub record: bool,
    /// The picture size: `1080p`, `1440p` or `4k`.
    pub size: Option<String>,
    /// An upright 9:16 picture.
    pub vertical: bool,
    /// Frames per second.
    pub fps: Option<u32>,
    /// Words per minute the steps' texts are read at.
    pub reading_speed: Option<u32>,
    /// Leave captions and pressed keys out of the picture.
    pub no_overlay: bool,
    /// Film only this step.
    pub retake: Option<String>,
}
