// SPDX-License-Identifier: MPL-2.0
//! How many compilers a cargo build started by the engine's tools runs at once.
//!
//! Cargo starts one per processor thread and does not look at the memory. A first build compiles
//! several large engine crates side by side, so a computer with 16 threads and 16 GB ran out of it.

use std::path::Path;
use std::process::Command;

/// The memory one compiler gets.
const JOB_BYTES: u64 = 2 << 30;
/// What stays free for the system, the editor and other programs.
const RESERVED_BYTES: u64 = 4 << 30;

/// The jobs that fit into `ram_bytes`, when these are fewer than `threads`.
fn jobs_for(threads: usize, ram_bytes: u64) -> Option<usize> {
    let fit = usize::try_from(ram_bytes.saturating_sub(RESERVED_BYTES) / JOB_BYTES)
        .ok()?
        .max(1);
    (ram_bytes > 0 && fit < threads).then_some(fit)
}

/// Whether a cargo config `text` sets `build.jobs`.
fn sets_jobs(text: &str) -> bool {
    let mut section = "";
    text.lines().map(str::trim).any(|line| {
        if line.starts_with('[') {
            section = line;
        }
        let key = line.split('=').next().unwrap_or_default().trim();
        (section == "[build]" && key == "jobs") || (section.is_empty() && key == "build.jobs")
    })
}

/// Whether the user chose a number: in the environment, or in a config cargo reads for `project`.
fn chosen(project: &Path) -> bool {
    if std::env::var_os("CARGO_BUILD_JOBS").is_some() {
        return true;
    }
    let home = std::env::var_os("CARGO_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")));
    project
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(home)
        .flat_map(|dir| [dir.join("config.toml"), dir.join("config")])
        .any(|file| std::fs::read_to_string(file).is_ok_and(|text| sets_jobs(&text)))
}

/// Limits a `cargo` build of `project` to the jobs the memory holds. Nothing changes where the
/// memory is enough for every thread or the user has set `CARGO_BUILD_JOBS` or `build.jobs`.
pub fn limit(cargo: &mut Command, project: &Path) {
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    if let Some(jobs) = jobs_for(threads, crate::OsInfo::detect().total_ram_bytes)
        && !chosen(project)
    {
        tracing::info!(target: "regia_platform", "building with {jobs} compilers at once: the memory limits them");
        cargo.env("CARGO_BUILD_JOBS", jobs.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_memory_limits_the_jobs_and_enough_does_not() {
        const GIB: u64 = 1 << 30;
        assert_eq!(jobs_for(16, 16 * GIB), Some(6));
        assert_eq!(jobs_for(16, 32 * GIB), Some(14));
        assert_eq!(jobs_for(16, 36 * GIB), None);
        assert_eq!(jobs_for(4, 16 * GIB), None);
        assert_eq!(jobs_for(8, GIB), Some(1), "never zero");
        assert_eq!(jobs_for(8, 0), None, "an unknown size changes nothing");
    }

    #[test]
    fn only_a_build_jobs_key_counts_as_chosen() {
        assert!(sets_jobs("[build]\njobs = 3\n"));
        assert!(sets_jobs("build.jobs = 3\n[env]\n"));
        assert!(!sets_jobs("[build]\ntarget-dir = \"t\"\n[other]\njobs = 3\n"));
        assert!(!sets_jobs("# jobs = 3\n[build]\n#jobs = 3\n"));
    }
}
