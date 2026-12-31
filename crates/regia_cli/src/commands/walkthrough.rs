// SPDX-License-Identifier: MPL-2.0
//! `regia walkthrough MANIFEST` (ADR-16989): published tutorials run again against an installed release,
//! and each outdated step is named. The runner is [`regia_cli::walkthrough`], which `cargo xtask
//! walkthrough` uses for the book's own pages.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use regia_cli::walkthrough::rerun::{self, EXIT_BROKEN};
use regia_cli::walkthrough::{EXIT_MISUSE, Options};

/// `regia walkthrough`.
#[derive(Debug, Args)]
#[command(after_help = "\
Examples:
    regia walkthrough published/tutorials.published.json
    regia walkthrough published/tutorials.published.json --release ~/regia-next --out rerun --tutorial first-level

Exit codes:
    0  every tutorial still works and looks as it was published
    1  a tutorial is broken: report.json names the step and why
    2  usage error, or a manifest or release folder that cannot be used
    3  every tutorial still works, and a picture has changed
")]
pub struct WalkthroughArgs {
    /// The manifest of published tutorials (JSON); the pages and recordings lie beside it.
    #[arg(value_name = "MANIFEST")]
    pub manifest: PathBuf,
    /// The release folder to test; the one this `regia` is part of when left out.
    #[arg(long, value_name = "DIR")]
    pub release: Option<PathBuf>,
    /// The report folder.
    #[arg(long, value_name = "DIR", default_value = rerun::OUT_FOLDER)]
    pub out: PathBuf,
    /// Only this tutorial of the manifest; may be given more than once.
    #[arg(long = "tutorial", value_name = "ID")]
    pub tutorials: Vec<String>,
    /// The commit the release was built from, for a folder that carries no stamp.
    #[arg(long, value_name = "SHA")]
    pub commit: Option<String>,
    /// Start the editor without a GPU adapter. No picture is compared then.
    #[arg(long)]
    pub no_gpu: bool,
    /// The folder the run's own work folder is made in; the system's temporary folder when left out.
    #[arg(long, value_name = "DIR")]
    pub work: Option<PathBuf>,
    /// Keep the work folder with the tutorials' projects.
    #[arg(long)]
    pub keep: bool,
    /// Print the steps and run nothing.
    #[arg(long)]
    pub list: bool,
}

/// Runs the command and returns its exit status.
pub fn run(args: &WalkthroughArgs) -> ExitCode {
    let options = Options {
        release: args.release.clone(),
        tutorials: args.tutorials.clone(),
        commit: args.commit.clone(),
        no_gpu: args.no_gpu,
        out: Some(args.out.clone()),
        keep: args.keep,
        work: args.work.clone(),
        list: args.list,
        ..Options::default()
    };
    match rerun::run(&args.manifest, &options) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(if rerun::is_misuse(&error) {
                EXIT_MISUSE
            } else {
                EXIT_BROKEN
            })
        }
    }
}
