// SPDX-License-Identifier: MPL-2.0
//! Every command of `regia` run in this process through [`crate::run`] (ADR-16920): the usage code of
//! an unknown flag, a real call of each command with its captured text, and the lists generated from
//! the parser (the completion scripts and `cli_reference`).

use std::process::ExitCode;

use clap::ValueEnum as _;
use clap_complete::Shell;
use regia_cli::cli_reference::{self, CommandLine};
use regia_cli::exit_code;
use regia_test_utils::unique_temp_dir;

use crate::commands::completions;

/// The exit code, stdout and stderr of `regia <args>`.
fn regia<S: AsRef<str>>(args: &[S]) -> (ExitCode, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let words = std::iter::once("regia").chain(args.iter().map(AsRef::as_ref));
    let code = crate::run(words, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).expect("stdout is UTF-8"),
        String::from_utf8(err).expect("stderr is UTF-8"),
    )
}

/// The path of every command below `command`, the parents too. clap's own `help` is not a command of
/// `regia`.
fn paths(command: &clap::Command, above: &[String], into: &mut Vec<Vec<String>>) {
    for sub in command.get_subcommands().filter(|sub| sub.get_name() != "help") {
        let mut path = above.to_vec();
        path.push(sub.get_name().to_owned());
        into.push(path.clone());
        paths(sub, &path, into);
    }
}

fn every_command() -> Vec<Vec<String>> {
    let mut all = vec![Vec::new()];
    paths(&completions::tree(crate::command_line()), &[], &mut all);
    all
}

#[test]
fn every_command_refuses_an_unknown_flag_with_the_usage_code() {
    let all = every_command();
    assert!(all.len() > 100, "only {} commands", all.len());
    for mut path in all {
        path.push("--no-such-flag".to_owned());
        let (code, out, err) = regia(&path);
        assert_eq!(code, ExitCode::from(exit_code::USAGE), "{path:?}: {err}");
        assert!(err.contains("--no-such-flag"), "{path:?}: {err}");
        assert_eq!(out, "", "{path:?}");
    }
}

#[test]
fn every_command_prints_its_help_on_stdout() {
    for mut path in every_command() {
        path.push("--help".to_owned());
        let (code, out, err) = regia(&path);
        assert_eq!(code, ExitCode::from(exit_code::SUCCESS), "{path:?}: {err}");
        assert!(out.to_lowercase().contains("usage"), "{path:?}: {out}");
        assert_eq!(err, "", "{path:?}");
    }
}

/// One call per command that reaches the command's own code and starts no other program, window or
/// transport: `MISSING` is a path that does not exist, in an empty folder. With the exit code.
const CALLS: &[(&[&str], u8)] = &[
    (&["agent", "call", "agent.hello", "--project", "MISSING"], 1),
    (
        &[
            "package",
            "--platform",
            "linux",
            "--dry-run",
            "--project",
            "MISSING",
        ],
        1,
    ),
    (&["build-env", "--project", "MISSING"], 1),
    (
        &[
            "runtime-files",
            "--platform",
            "linux",
            "--project",
            "MISSING",
            "--out",
            "MISSING",
        ],
        1,
    ),
    (&["install-android", "--project", "MISSING"], 1),
    (&["install-ios", "--project", "MISSING"], 1),
    (&["steam", "layout", "--project", "MISSING"], 1),
    (&["net", "telemetry-summary", "MISSING"], 1),
    (&["mcp", "--project", "MISSING"], 1),
    (&["cook", "--project", "MISSING"], 1),
    (&["upgrade-project", "--project", "MISSING"], 1),
    (&["preview", "--project", "MISSING", "models/a.glb"], 1),
    (&["run", "--project", "MISSING"], 1),
    (&["server", "--project", "MISSING"], 1),
    (&["render", "--job", "MISSING", "--project", "MISSING"], 2),
    (&["bake-gi", "--from-scene", "MISSING", "--check"], 1),
    (&["bench", "no-such-scene"], 2),
    (&["clean", "--project", "MISSING"], 2),
    (&["doctor", "--platform", "warp"], 2),
    (&["setup", "--plan", "status"], 2),
    (&["licence", "--summary"], 0),
    (
        &[
            "prepare",
            "--check",
            "--project",
            "MISSING",
            "--cache-dir",
            "MISSING",
            // Refused before a device is opened, so a host with and without a GPU answers the same.
            "--scene",
            "MISSING",
        ],
        1,
    ),
    (&["new", "--list-templates"], 0),
    (&["bake-lightmaps", "MISSING"], 1),
    (&["apk-size", "MISSING"], 1),
    (&["table", "validate", "MISSING"], 1),
    (&["rules", "check", "MISSING"], 1),
    (&["feel", "compare", "MISSING", "MISSING", "--tol", "MISSING"], 1),
    (&["terrain", "source-inspect", "MISSING"], 1),
    (&["dcc-feed", "dump", "MISSING"], 1),
    (&["procgen", "graph", "check", "MISSING"], 1),
    (&["assets", "tags", "--project", "MISSING"], 1),
    (&["update", "verify", "MISSING", "--public-key", "ed25519:00"], 1),
    (
        &[
            "content",
            "dlc",
            "--project",
            "MISSING",
            "--name",
            "a",
            "--against",
            "MISSING",
        ],
        1,
    ),
    (&["loc", "validate", "--project", "MISSING"], 1),
    (&["atlas", "MISSING"], 1),
    (&["media", "encode", "MISSING", "--out", "MISSING"], 1),
    (&["tiled-autotile", "MISSING"], 1),
    (&["import", "MISSING"], 1),
    (&["export", "glb", "--level", "MISSING", "--out", "MISSING"], 1),
    (&["fracture", "MISSING", "--out", "MISSING"], 1),
    (&["foliage", "adopt", "MISSING"], 1),
    (&["plugin", "list", "--project", "MISSING"], 1),
    (&["level", "validate", "MISSING"], 1),
    (&["trace", "export", "MISSING"], 1),
    (&["test", "MISSING"], 4),
    (&["engine", "info", "--json", "--project", "MISSING"], 0),
    (&["editor", "MISSING"], 1),
    (&["gen", "list", "--project", "MISSING"], 1),
    (&["viewer", "verify", "MISSING"], 1),
    (&["walkthrough", "MISSING"], 2),
    (&["describe", "--project", "MISSING"], 1),
    (&["preflight", "--project", "MISSING"], 0),
    (&["golden", "list", "--project", "MISSING"], 0),
    (
        &["bake-captures", "--check", "MISSING", "--project", "MISSING"],
        1,
    ),
    (&["hooks", "status", "--project", "MISSING"], 1),
    (&["play-gate", "check", "MISSING"], 2),
    (&["logs", "triage", "MISSING"], 2),
    (&["contact-sheet", "--frames", "MISSING", "--out", "MISSING"], 2),
    (&["release", "verify", "MISSING"], 1),
    (&["match", "info", "MISSING"], 1),
    (&["nav", "bake", "MISSING"], 1),
    (
        &[
            "anim",
            "synth",
            "MISSING",
            "--database",
            "a",
            "--request",
            "MISSING",
        ],
        1,
    ),
    (&["log", "status", "--root", "MISSING"], 1),
    (&["input", "lint", "MISSING"], 2),
    (&["audio", "levels", "MISSING"], 2),
    (&["bake-mesh-maps", "MISSING"], 1),
    (&["crowd", "check", "MISSING"], 1),
    (&["project", "seat", "off", "--project", "MISSING"], 1),
    (&["voxel", "hash", "MISSING"], 1),
    (&["cloth", "evaluate", "MISSING"], 1),
    (&["completions", "bash"], 0),
];

#[test]
fn every_command_runs_in_process_with_its_text_captured() {
    let missing = unique_temp_dir("cli_conventions").join("missing");
    let missing = missing.to_str().expect("temp paths are UTF-8");
    let mut wrong = Vec::new();
    for (args, expected) in CALLS {
        let args: Vec<&str> = args
            .iter()
            .map(|arg| if *arg == "MISSING" { missing } else { *arg })
            .collect();
        let (code, out, err) = regia(&args);
        // Success speaks on stdout. A failure says why, on stderr or in the report on stdout.
        let said = if *expected == exit_code::SUCCESS {
            !out.is_empty()
        } else {
            !out.is_empty() || !err.is_empty()
        };
        if code != ExitCode::from(*expected) || !said {
            wrong.push(format!(
                "{args:?}: {code:?}, expected {expected}\n  out: {out}\n  err: {err}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(
        !std::path::Path::new(missing).exists(),
        "a refused call wrote a file"
    );
}

#[test]
fn the_calls_cover_every_command() {
    let mut called: Vec<&str> = CALLS.iter().map(|(args, _)| args[0]).collect();
    called.sort_unstable();
    let command = crate::command_line();
    let mut names: Vec<&str> = command.get_subcommands().map(clap::Command::get_name).collect();
    names.sort_unstable();
    assert_eq!(called, names);
}

/// The live parser as [`cli_reference`] lists it.
fn live_reference() -> Vec<CommandLine> {
    fn collect(command: &mut clap::Command, words: &str, into: &mut Vec<CommandLine>) {
        if !words.is_empty() {
            let mut flags: Vec<String> = command
                .get_arguments()
                .filter(|arg| !arg.is_hide_set() && arg.get_id() != "help")
                .filter_map(|arg| {
                    arg.get_long()
                        .map(|long| format!("--{long}"))
                        .or_else(|| arg.get_short().map(|short| format!("-{short}")))
                })
                .collect();
            flags.sort_unstable();
            let usage = command.render_usage().to_string();
            into.push(CommandLine {
                command: words.to_owned(),
                usage: usage
                    .trim_start_matches("Usage:")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                flags,
            });
        }
        for sub in command.get_subcommands_mut() {
            let name = sub.get_name().to_owned();
            if name != "help" && !sub.is_hide_set() {
                collect(sub, format!("{words} {name}").trim_start(), into);
            }
        }
    }
    let mut command = completions::tree(crate::command_line());
    command.build();
    let mut all = Vec::new();
    collect(&mut command, "", &mut all);
    all.sort_by(|a, b| a.command.cmp(&b.command));
    all
}

/// `cli_commands.json`: one command per line, so a changed flag is one changed line in a diff.
fn snapshot_text(commands: &[CommandLine]) -> String {
    let rows: Vec<String> = commands
        .iter()
        .map(|row| serde_json::to_string(row).expect("strings only"))
        .collect();
    format!("[\n{}\n]\n", rows.join(",\n"))
}

/// The committed command list is the parser's. `REGIA_BLESS=1` writes it after a command or a flag
/// changed on purpose.
#[test]
fn the_command_reference_is_the_live_parser() {
    let live = snapshot_text(&live_reference());
    if std::env::var_os("REGIA_BLESS").is_some() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_project_upgrade/src/cli_commands.json");
        std::fs::write(&path, &live).expect("write the snapshot");
        return;
    }
    // A Windows checkout may end the lines with CRLF.
    let committed = cli_reference::COMMANDS_JSON.replace('\r', "");
    let changed: Vec<String> = live
        .lines()
        .filter(|line| !committed.lines().any(|old| old == *line))
        .map(|line| format!("+ {line}"))
        .chain(
            committed
                .lines()
                .filter(|line| !live.lines().any(|new| new == *line))
                .map(|line| format!("- {line}")),
        )
        .collect();
    assert!(
        live == committed,
        "crates/regia_project_upgrade/src/cli_commands.json is not the command line; REGIA_BLESS=1 writes it:\n{}",
        changed.join("\n")
    );
}

#[test]
fn every_shell_script_lists_every_command_and_flag() {
    for shell in Shell::value_variants() {
        let script = completions::script(*shell, crate::command_line());
        let script = String::from_utf8(script).expect("UTF-8");
        for row in cli_reference::commands() {
            let name = row.command.rsplit(' ').next().expect("a name");
            assert!(script.contains(name), "{shell}: {}", row.command);
            for flag in &row.flags {
                // fish writes a long flag as `-l name`.
                let word = flag.trim_start_matches('-');
                assert!(script.contains(word), "{shell}: {} {flag}", row.command);
            }
        }
    }
}

/// `package parity` reads its own arguments, so its row in the reference is written by hand.
#[test]
fn the_reference_of_package_parity_names_the_flags_it_takes() {
    let row = cli_reference::commands()
        .iter()
        .find(|row| row.command == "package parity")
        .expect("package parity");
    let (_, help, _) = regia(&["package", "parity", "--help"]);
    let words: Vec<&str> = help
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .filter(|word| word.starts_with("--") && word.len() > 2 && *word != "--help")
        .collect();
    assert!(!words.is_empty());
    for word in words {
        assert!(row.flags.iter().any(|flag| flag == word), "{word}");
    }
}

/// A child's text joins the captured text of the command that started it.
#[cfg(unix)]
#[test]
fn a_child_started_by_a_captured_command_is_captured_too() {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let status = crate::console::capture(&mut out, &mut err, || {
        crate::process::status(
            std::process::Command::new("/bin/sh").args(["-c", "echo to-out; echo to-err >&2; exit 3"]),
        )
    })
    .expect("a Vec takes every byte")
    .expect("sh starts");
    assert_eq!(status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&out), "to-out\n");
    assert_eq!(String::from_utf8_lossy(&err), "to-err\n");
}
