// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask editor-soak`: the M18 editor stability check in two blocks (ADR-11339).
//!
//! - **Block 1, editor soak**: `crates/regia_editor/tests/editor_soak.rs` replays one fixed input
//!   script for `--iterations` passes and counts crashes and invariant failures.
//! - **Block 2, monkey run**: `crates/regia_editor/tests/monkey.rs` (ADR-3290) runs `--monkey-seeds`
//!   deterministic seeds of `--monkey-steps` random steps and counts crashes and failed checks.
//!
//! Both blocks always run (unless `--only` picks one), each in its own release build process, and
//! each gets its own row: a failure in one block never hides the other's result. A block passes
//! only when its process exited 0 *and* it printed its result line with `crashes=0` and
//! `invariant_failures=0`; a block that printed no result line is `NO RESULT`, a failure.
//!
//! ```text
//! cargo xtask editor-soak                                   # 200 iterations + 50 seeds x 5,000 steps
//! cargo xtask editor-soak --iterations 20 --monkey-seeds 4 --monkey-steps 300
//! cargo xtask editor-soak --only monkey --first-seed 0x5eed0001
//! ```
//!
//! Writes `summary.md`, `result.json`, `soak.log` and `monkey.log` in `--out` (default
//! `target/editor-soak/<UTC time>/`). Exit 0 when both blocks pass, 1 otherwise, 2 on a CLI parse error.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::Args as ClapArgs;
use serde_json::{Value, json};

/// Arguments of `cargo xtask editor-soak`.
#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Block 1: passes of the fixed editor script.
    #[arg(long, default_value_t = 200)]
    pub iterations: u32,
    /// Block 2: monkey seeds, counted from `--first-seed`.
    #[arg(long, default_value_t = 50)]
    pub monkey_seeds: u64,
    /// Block 2: random steps per monkey seed.
    #[arg(long, default_value_t = 5000)]
    pub monkey_steps: u32,
    /// Block 2: the first monkey seed (decimal or `0x` hex; the monkey's default is 1).
    #[arg(long)]
    pub first_seed: Option<String>,
    /// Run one block only: `soak` or `monkey`.
    #[arg(long, value_parser = ["soak", "monkey"])]
    pub only: Option<String>,
    /// Build in the dev profile instead of release.
    #[arg(long)]
    pub debug: bool,
    /// Output folder (default `target/editor-soak/<UTC time>`).
    #[arg(long)]
    pub out: Option<PathBuf>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            iterations: 200,
            monkey_seeds: 50,
            monkey_steps: 5000,
            first_seed: None,
            only: None,
            debug: false,
            out: None,
        }
    }
}

/// One block of the run: what it runs and how its result line starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// `soak` or `monkey`.
    pub key: &'static str,
    /// The row title.
    pub title: &'static str,
    /// The prefix of the test's result line (`editor-soak: result:` / `monkey: result:`).
    pub prefix: &'static str,
    /// The `cargo` arguments.
    pub cargo: Vec<String>,
}

/// The blocks `args` selects, in run order.
///
/// # Errors
///
/// `--only` names no block, a selected block requests no work, or a monkey seed range is invalid.
pub fn blocks(args: &Args) -> Result<Vec<Block>> {
    if args.only.as_deref() != Some("monkey") && args.iterations == 0 {
        bail!("--iterations must be greater than zero");
    }
    if args.only.as_deref() != Some("soak") {
        if args.monkey_seeds == 0 || args.monkey_steps == 0 {
            bail!("--monkey-seeds and --monkey-steps must be greater than zero");
        }
        let first = match args.first_seed.as_deref() {
            None => 1,
            Some(text) => {
                let normalized = text.trim().replace('_', "");
                let parsed = if let Some(hex) = normalized
                    .strip_prefix("0x")
                    .or_else(|| normalized.strip_prefix("0X"))
                {
                    u64::from_str_radix(hex, 16)
                } else {
                    normalized.parse::<u64>()
                };
                parsed.with_context(|| format!("invalid --first-seed {text:?}"))?
            }
        };
        first
            .checked_add(args.monkey_seeds)
            .context("monkey seed range exclusive end overflows u64")?;
    }
    let profile = |cargo: &mut Vec<String>| {
        if !args.debug {
            cargo.push("--release".into());
        }
    };
    let mut soak: Vec<String> = vec!["test".into(), "-p".into(), "regia_editor".into()];
    profile(&mut soak);
    soak.extend([
        "--test".into(),
        "editor_soak".into(),
        "--".into(),
        "--iterations".into(),
        args.iterations.to_string(),
    ]);
    let mut monkey: Vec<String> = vec!["test".into(), "-p".into(), "regia_editor".into()];
    profile(&mut monkey);
    monkey.extend([
        "--test".into(),
        "monkey".into(),
        "--".into(),
        "--seeds".into(),
        args.monkey_seeds.to_string(),
    ]);
    if let Some(first) = &args.first_seed {
        monkey.extend(["--first-seed".into(), first.clone()]);
    }
    monkey.extend(["--steps".into(), args.monkey_steps.to_string()]);
    let all = vec![
        Block {
            key: "soak",
            title: "Block 1: editor soak (fixed input script)",
            prefix: "editor-soak: result:",
            cargo: soak,
        },
        Block {
            key: "monkey",
            title: "Block 2: monkey run (deterministic seeds)",
            prefix: "monkey: result:",
            cargo: monkey,
        },
    ];
    match args.only.as_deref() {
        None => Ok(all),
        Some(only) => {
            let picked: Vec<Block> = all.into_iter().filter(|b| b.key == only).collect();
            if picked.is_empty() {
                bail!("--only {only}: expected soak or monkey");
            }
            Ok(picked)
        }
    }
}

/// The counters of a block's result line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    /// Runs or steps that panicked.
    pub crashes: u64,
    /// Failed checks.
    pub invariant_failures: u64,
}

/// The last line of `output` that starts with `prefix`, with its `crashes=` and
/// `invariant_failures=` counters. `None` when there is no such line or a counter is missing.
#[must_use]
pub fn parse_result(output: &str, prefix: &str) -> Option<(Counters, String)> {
    let line = output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with(prefix))?;
    let field = |name: &str| {
        line.split_whitespace()
            .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
            .and_then(|value| value.parse::<u64>().ok())
    };
    Some((
        Counters {
            crashes: field("crashes")?,
            invariant_failures: field("invariant_failures")?,
        },
        line.to_owned(),
    ))
}

/// What one block did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockResult {
    /// `soak` or `monkey`.
    pub key: String,
    /// The row title.
    pub title: String,
    /// The command line.
    pub command: String,
    /// The process's exit code (`None`: killed by a signal or never started).
    pub exit: Option<i32>,
    /// The parsed result line (`None`: the block printed none).
    pub counters: Option<Counters>,
    /// The result line as printed.
    pub line: Option<String>,
}

impl BlockResult {
    /// The block from its exit code and its output.
    #[must_use]
    pub fn from_output(block: &Block, exit: Option<i32>, output: &str) -> Self {
        let (counters, line) = parse_result(output, block.prefix).unzip();
        Self {
            key: block.key.to_owned(),
            title: block.title.to_owned(),
            command: format!("cargo {}", block.cargo.join(" ")),
            exit,
            counters,
            line,
        }
    }

    /// `PASS`, `FAIL` or `NO RESULT` (no result line: a failure too).
    #[must_use]
    pub fn verdict(&self) -> &'static str {
        match self.counters {
            None => "NO RESULT",
            Some(c) if self.exit == Some(0) && c.crashes == 0 && c.invariant_failures == 0 => "PASS",
            Some(_) => "FAIL",
        }
    }

    /// Whether the block passed.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.verdict() == "PASS"
    }
}

/// `summary.md`: one row per block, then the overall verdict.
#[must_use]
pub fn summary_md(stamp: &str, results: &[BlockResult]) -> String {
    let mut out = format!("# Editor soak and monkey run ({stamp})\n\n");
    out.push_str("| Block | Verdict | Crashes | Invariant failures | Exit | Command |\n");
    out.push_str("|---|---|---|---|---|---|\n");
    for result in results {
        let count = |value: Option<u64>| value.map_or_else(|| "-".to_owned(), |n| n.to_string());
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | `{}` |\n",
            result.title,
            result.verdict(),
            count(result.counters.map(|c| c.crashes)),
            count(result.counters.map(|c| c.invariant_failures)),
            result
                .exit
                .map_or_else(|| "signal".to_owned(), |code| code.to_string()),
            result.command
        ));
    }
    out.push('\n');
    for result in results {
        out.push_str(&format!(
            "- {}: {}\n",
            result.key,
            result.line.as_deref().unwrap_or("no result line (see the log)")
        ));
    }
    let overall = if results.iter().all(BlockResult::passed) {
        "PASS"
    } else {
        "FAIL"
    };
    out.push_str(&format!("\nOverall: {overall}\n"));
    out
}

/// `result.json`.
#[must_use]
pub fn result_json(stamp: &str, results: &[BlockResult]) -> Value {
    json!({
        "stamp": stamp,
        "passed": results.iter().all(BlockResult::passed),
        "blocks": results.iter().map(|r| json!({
            "key": r.key,
            "title": r.title,
            "verdict": r.verdict(),
            "exit": r.exit,
            "crashes": r.counters.map(|c| c.crashes),
            "invariant_failures": r.counters.map(|c| c.invariant_failures),
            "line": r.line,
            "command": r.command,
        })).collect::<Vec<_>>(),
    })
}

/// Runs `cargo` with `args`, echoing its output, and returns the exit code and the whole output.
fn run_block(root: &Path, block: &Block, log: &Path) -> (Option<i32>, String) {
    let cargo_bin = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    println!("editor-soak: {}: cargo {}", block.title, block.cargo.join(" "));
    let child = Command::new(&cargo_bin)
        .current_dir(root)
        .args(&block.cargo)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => {
            let text = format!("editor-soak: cannot start cargo: {e}\n");
            eprint!("{text}");
            let _ = std::fs::write(log, &text);
            return (None, text);
        }
    };
    let stderr = child.stderr.take().map(|pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let mut reader = BufReader::new(pipe);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                eprint!("{line}");
                text.push_str(&line);
                line.clear();
            }
            text
        })
    });
    let mut output = String::new();
    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            print!("{line}");
            output.push_str(&line);
            line.clear();
        }
    }
    let exit = child.wait().ok().and_then(|status| status.code());
    if let Some(handle) = stderr {
        output.push_str(&handle.join().unwrap_or_default());
    }
    if let Err(e) = std::fs::write(log, &output) {
        eprintln!("editor-soak: cannot write {}: {e}", log.display());
    }
    (exit, output)
}

/// Runs the selected blocks (every one, whatever an earlier one did) and writes the summary.
///
/// # Errors
///
/// A block selection, size or seed range is invalid, or the output folder cannot be written.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let blocks = blocks(args)?;
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let stamp = crate::net_soak::utc_stamp(secs);
    let out = args
        .out
        .clone()
        .unwrap_or_else(|| root.join("target/editor-soak").join(&stamp));
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let mut results = Vec::new();
    for block in &blocks {
        let log = out.join(format!("{}.log", block.key));
        let (exit, output) = run_block(root, block, &log);
        let result = BlockResult::from_output(block, exit, &output);
        println!("editor-soak: {}: {}", block.title, result.verdict());
        results.push(result);
    }
    let summary = summary_md(&stamp, &results);
    std::fs::write(out.join("summary.md"), &summary)
        .with_context(|| format!("writing {}", out.join("summary.md").display()))?;
    let json = serde_json::to_string_pretty(&result_json(&stamp, &results))?;
    std::fs::write(out.join("result.json"), json)
        .with_context(|| format!("writing {}", out.join("result.json").display()))?;
    print!("{summary}");
    println!("editor-soak: results in {}", out.display());
    Ok(if results.iter().all(BlockResult::passed) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(key: &str) -> Block {
        blocks(&Args::default())
            .ok()
            .and_then(|all| all.into_iter().find(|b| b.key == key))
            .unwrap_or_else(|| panic!("no {key} block"))
    }

    #[test]
    fn the_cli_rejects_an_unknown_block_with_usage_exit_two() {
        use clap::Parser as _;

        #[derive(Debug, clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: Args,
        }

        let Err(error) = Cli::try_parse_from(["editor-soak", "--only", "unknown"]) else {
            panic!("unknown block was accepted");
        };
        assert_eq!(error.exit_code(), 2);
        for block in ["soak", "monkey"] {
            let cli = Cli::try_parse_from(["editor-soak", "--only", block])
                .unwrap_or_else(|error| panic!("valid block rejected: {error}"));
            assert_eq!(cli.args.only.as_deref(), Some(block));
        }
    }

    #[test]
    fn empty_work_and_wrapping_seed_ranges_are_not_soak_proofs() {
        for args in [
            Args {
                iterations: 0,
                ..Args::default()
            },
            Args {
                monkey_seeds: 0,
                ..Args::default()
            },
            Args {
                monkey_steps: 0,
                ..Args::default()
            },
            Args {
                first_seed: Some(u64::MAX.to_string()),
                ..Args::default()
            },
            Args {
                first_seed: Some((u64::MAX - 1).to_string()),
                monkey_seeds: 2,
                ..Args::default()
            },
            Args {
                first_seed: Some("not-a-seed".into()),
                ..Args::default()
            },
        ] {
            assert!(blocks(&args).is_err(), "invalid run accepted: {args:?}");
        }
        assert!(
            blocks(&Args {
                first_seed: Some((u64::MAX - 1).to_string()),
                monkey_seeds: 1,
                ..Args::default()
            })
            .is_ok()
        );
        assert!(
            blocks(&Args {
                first_seed: Some("0XFF_FF".into()),
                ..Args::default()
            })
            .is_ok()
        );
        // Arguments of an unselected block do not invalidate the selected one.
        assert!(
            blocks(&Args {
                only: Some("soak".into()),
                monkey_seeds: 0,
                monkey_steps: 0,
                first_seed: Some("unused".into()),
                ..Args::default()
            })
            .is_ok()
        );
        assert!(
            blocks(&Args {
                only: Some("monkey".into()),
                iterations: 0,
                ..Args::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn the_default_run_is_both_blocks_in_release_at_the_m18_size() {
        let all = blocks(&Args::default()).unwrap_or_default();
        let commands: Vec<String> = all.iter().map(|b| b.cargo.join(" ")).collect();
        assert_eq!(
            commands,
            vec![
                "test -p regia_editor --release --test editor_soak -- --iterations 200".to_string(),
                "test -p regia_editor --release --test monkey -- --seeds 50 --steps 5000".to_string(),
            ]
        );
        let only = blocks(&Args {
            only: Some("monkey".into()),
            first_seed: Some("0x10".into()),
            debug: true,
            ..Args::default()
        })
        .unwrap_or_default();
        assert_eq!(only.len(), 1);
        assert_eq!(
            only[0].cargo.join(" "),
            "test -p regia_editor --test monkey -- --seeds 50 --first-seed 0x10 --steps 5000"
        );
        assert!(
            blocks(&Args {
                only: Some("both".into()),
                ..Args::default()
            })
            .is_err()
        );
    }

    #[test]
    fn the_result_line_gives_both_counters() {
        let output = "editor-soak: iteration 0: ok\neditor-soak: result: crashes=2 invariant_failures=1 iterations=5 clean=2\neditor-soak: test result: FAILED\n";
        let (counters, line) =
            parse_result(output, "editor-soak: result:").unwrap_or_else(|| panic!("no line"));
        assert_eq!(
            counters,
            Counters {
                crashes: 2,
                invariant_failures: 1
            }
        );
        assert!(line.starts_with("editor-soak: result: crashes=2"));
        assert_eq!(parse_result("monkey: test result: ok\n", "monkey: result:"), None);
        assert_eq!(
            parse_result("monkey: result: crashes=0 runs=4\n", "monkey: result:"),
            None,
            "a line without both counters is no result"
        );
        // Both uniform-step (`steps=5000 total_steps=250000`) and mixed-step gate lines
        // (`runs=9 total_steps=1980`, no single `steps=`) parse cleanly.
        let (uniform, _) = parse_result(
            "monkey: result: crashes=0 invariant_failures=0 runs=50 steps=5000 total_steps=250000\n",
            "monkey: result:",
        )
        .unwrap_or_else(|| panic!("uniform monkey result line"));
        assert_eq!(
            uniform,
            Counters {
                crashes: 0,
                invariant_failures: 0
            }
        );
        let (mixed, _) = parse_result(
            "monkey: result: crashes=0 invariant_failures=1 runs=9 total_steps=1980\n",
            "monkey: result:",
        )
        .unwrap_or_else(|| panic!("mixed-step monkey result line"));
        assert_eq!(
            mixed,
            Counters {
                crashes: 0,
                invariant_failures: 1
            }
        );
    }

    #[test]
    fn a_failing_block_does_not_hide_the_other_one() {
        let soak = BlockResult::from_output(
            &block("soak"),
            Some(1),
            "editor-soak: result: crashes=1 invariant_failures=0 iterations=3 clean=2\n",
        );
        let monkey = BlockResult::from_output(
            &block("monkey"),
            Some(0),
            "monkey: result: crashes=0 invariant_failures=0 runs=50 steps=5000\nmonkey: test result: ok\n",
        );
        assert_eq!(soak.verdict(), "FAIL");
        assert_eq!(monkey.verdict(), "PASS");
        let summary = summary_md("20261127T000000Z", &[soak.clone(), monkey.clone()]);
        assert!(summary.contains("| Block 1: editor soak (fixed input script) | FAIL | 1 | 0 | 1 |"));
        assert!(summary.contains("| Block 2: monkey run (deterministic seeds) | PASS | 0 | 0 | 0 |"));
        assert!(summary.ends_with("Overall: FAIL\n"));
        let json = result_json("t", &[soak, monkey]);
        assert_eq!(json["passed"], json!(false));
        assert_eq!(json["blocks"][0]["verdict"], json!("FAIL"));
        assert_eq!(json["blocks"][1]["verdict"], json!("PASS"));
    }

    #[test]
    fn a_block_without_a_result_line_or_with_a_bad_exit_fails() {
        // Exit 0 but no counter line (the test was filtered out or never ran): not a pass.
        let silent = BlockResult::from_output(&block("soak"), Some(0), "running 0 tests\n");
        assert_eq!(silent.verdict(), "NO RESULT");
        assert!(!silent.passed());
        // Zero counters but a non-zero exit (e.g. a planted-fault self check failed first).
        let exited = BlockResult::from_output(
            &block("monkey"),
            Some(101),
            "monkey: result: crashes=0 invariant_failures=0 runs=1 steps=5\n",
        );
        assert_eq!(exited.verdict(), "FAIL");
        // Killed by a signal.
        let killed = BlockResult::from_output(
            &block("monkey"),
            None,
            "monkey: result: crashes=0 invariant_failures=0 runs=1 steps=5\n",
        );
        assert_eq!(killed.verdict(), "FAIL");
        let summary = summary_md("t", &[silent, killed]);
        assert!(summary.contains("| NO RESULT | - | - | 0 |"));
        assert!(summary.contains("| signal |"));
    }
}
