// SPDX-License-Identifier: MPL-2.0
//! What a script or an agent can know about `regia` without running it: every command with its usage
//! and flags, and the exit codes (ADR-16920, `docs/specs/21-tooling-and-packaging.md` § 11).
//!
//! The command list is `cli_commands.json` beside this file, a snapshot of the parser that
//! `regia_cli` compares with the live one in its tests. It is data here, in a crate both the CLI and
//! the editor use, because the Tools-layer crates may not depend on each other.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The exit codes every `regia` command keeps to.
pub mod exit_code {
    /// The command did what it was asked.
    pub const SUCCESS: u8 = 0;
    /// The command ran and failed.
    pub const FAILURE: u8 = 1;
    /// The command line was refused before anything ran.
    pub const USAGE: u8 = 2;
}

/// One exit code and what it means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ExitCodeMeaning {
    /// The process exit code.
    pub code: u8,
    /// A stable name for the code.
    pub name: &'static str,
    /// What a caller may conclude from it.
    pub meaning: &'static str,
}

const fn exit(code: u8, name: &'static str, meaning: &'static str) -> ExitCodeMeaning {
    ExitCodeMeaning { code, name, meaning }
}

/// The codes of a command without a row in [`COMMAND_EXIT_CODES`]. A command line the parser refuses
/// exits with [`exit_code::USAGE`] for every command.
pub const EXIT_CODES: &[ExitCodeMeaning] = &[
    exit(
        exit_code::SUCCESS,
        "success",
        "The command did what it was asked. Help and the version also exit 0.",
    ),
    exit(
        exit_code::FAILURE,
        "failure",
        "The command ran and failed; stderr has a line that starts with `error:`.",
    ),
    exit(
        exit_code::USAGE,
        "usage",
        "The command line was refused: an unknown flag or command, a missing or a bad value. Nothing ran.",
    ),
];

/// The commands whose codes mean more than [`EXIT_CODES`]. A row also covers the commands below it.
pub const COMMAND_EXIT_CODES: &[(&str, &[ExitCodeMeaning])] = &[
    (
        "audio",
        &[
            exit(0, "clean", "No finding."),
            exit(1, "findings", "At least one finding."),
            exit(2, "usage", "A bad argument or a file that cannot be read."),
        ],
    ),
    (
        "bake-gi",
        &[
            exit(0, "done", "Baked, or `--check` found the description current."),
            exit(1, "failure", "The bake or the check failed."),
            exit(
                2,
                "stale",
                "`--from-scene --check`: the description is stale. Otherwise a usage error.",
            ),
        ],
    ),
    (
        "bench",
        &[
            exit(0, "done", "The benchmark ran."),
            exit(1, "failure", "The benchmark failed."),
            exit(
                2,
                "refused",
                "An unknown, missing or restricted scene, or a bad argument.",
            ),
        ],
    ),
    (
        "contact-sheet",
        &[
            exit(0, "done", "The sheet was written."),
            exit(
                2,
                "refused",
                "A bad argument, a missing file or an unreadable image.",
            ),
        ],
    ),
    (
        "doctor",
        &[
            exit(0, "ready", "Every check passed."),
            exit(1, "failure", "A check failed."),
            exit(2, "usage", "An unknown platform or another usage error."),
            exit(3, "incomplete", "Nothing failed, but a check could not run."),
        ],
    ),
    (
        "input",
        &[
            exit(0, "clean", "No finding."),
            exit(1, "findings", "At least one finding."),
            exit(2, "usage", "A bad argument or a file that cannot be read."),
        ],
    ),
    (
        "licence",
        &[
            exit(0, "done", "Done."),
            exit(1, "failure", "The licence was not found or could not be read."),
            exit(2, "usage", "A usage error."),
            exit(3, "needs_user", "A person has to answer in a terminal."),
        ],
    ),
    (
        "logs",
        &[
            exit(
                0,
                "done",
                "The command finished; a triage exits 0 for an unhealthy session too.",
            ),
            exit(
                1,
                "finding",
                "`perf-gate` missed its limits, `rss-trend` found a leak.",
            ),
            exit(2, "refused", "A bad argument or input."),
        ],
    ),
    (
        "package parity",
        &[
            exit(
                0,
                "equal",
                "The package accounts for every file and still image of the dev run.",
            ),
            exit(
                1,
                "difference",
                "A file is missing from the package or a still image differs.",
            ),
            exit(
                2,
                "usage",
                "A bad argument, or a run or an image that cannot be read.",
            ),
        ],
    ),
    (
        "prepare",
        &[
            exit(0, "ready", "The shader cache is ready."),
            exit(1, "failure", "The prepare failed."),
            exit(
                2,
                "needed",
                "`--check`: a prepare is needed. Otherwise a usage error.",
            ),
        ],
    ),
    (
        "release",
        &[
            exit(0, "done", "Done. A `diff` exits 0 when the releases differ too."),
            exit(1, "problems", "`verify` or `evidence check` found problems."),
            exit(
                2,
                "refused",
                "An input cannot be used, or the release evidence was refused.",
            ),
        ],
    ),
    (
        "render",
        &[
            exit(0, "done", "The render finished."),
            exit(1, "failure", "There is no app, or a call to it failed."),
            exit(2, "refused", "The job was refused, or a usage error."),
            exit(3, "job_failed", "The job started and failed."),
            exit(4, "cancelled", "The job was cancelled."),
        ],
    ),
    (
        "setup",
        &[
            exit(0, "done", "Done."),
            exit(1, "failure", "A step failed."),
            exit(2, "usage", "A usage error."),
            exit(3, "needs_user", "A step only the user can run is left."),
        ],
    ),
    (
        "terrain overview-bake",
        &[
            exit(0, "done", "The overview was written."),
            exit(1, "failure", "The bake failed."),
            exit(2, "bad_map", "The map cannot be used, or a usage error."),
        ],
    ),
    (
        "test",
        &[
            exit(0, "passed", "Every test passed."),
            exit(1, "failed", "A test failed."),
            exit(
                2,
                "aborted",
                "The run was aborted or a test is undecided. Also a usage error.",
            ),
            exit(3, "no_tests", "No test matched."),
            exit(4, "harness", "The tests could not be run."),
        ],
    ),
];

/// One `regia` command as the parser accepts it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandLine {
    /// The words after `regia`, for example `package` or `logs triage`.
    pub command: String,
    /// The usage line: `<X>` is a value the command needs, `[X]` one it can take.
    pub usage: String,
    /// Every flag by its long name (the short one when it has no long name), sorted. `--help` is not
    /// listed.
    pub flags: Vec<String>,
}

/// The committed snapshot, one command per line.
pub const COMMANDS_JSON: &str = include_str!("cli_commands.json");

static COMMANDS: LazyLock<Vec<CommandLine>> =
    LazyLock::new(|| serde_json::from_str(COMMANDS_JSON).expect("cli_commands.json is checked by the tests"));

/// Every command, sorted by its words.
#[must_use]
pub fn commands() -> &'static [CommandLine] {
    &COMMANDS
}

/// Whether `command` is `parent` or one of the commands below it.
fn within(command: &str, parent: &str) -> bool {
    command
        .strip_prefix(parent)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// The exit codes of a command: its own row, the row of a command above it, or [`EXIT_CODES`].
#[must_use]
pub fn exit_codes(command: &str) -> &'static [ExitCodeMeaning] {
    COMMAND_EXIT_CODES
        .iter()
        .filter(|(parent, _)| within(command, parent))
        .max_by_key(|(parent, _)| parent.len())
        .map_or(EXIT_CODES, |(_, codes)| *codes)
}

/// The commands as an agent reads them: without `command` the names and the general exit codes, with
/// one the usage, flags and exit codes of that command and of those below it. `None` when `regia` has
/// no such command.
#[must_use]
pub fn describe(command: Option<&str>) -> Option<Value> {
    let Some(command) = command else {
        let names: Vec<&str> = commands().iter().map(|row| row.command.as_str()).collect();
        return Some(json!({ "commands": names, "exit_codes": EXIT_CODES }));
    };
    let words = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let rows: Vec<Value> = commands()
        .iter()
        .filter(|row| within(&row.command, &words))
        .map(|row| {
            json!({
                "command": row.command,
                "usage": row.usage,
                "flags": row.flags,
                "exit_codes": exit_codes(&row.command),
            })
        })
        .collect();
    (!words.is_empty() && !rows.is_empty()).then(|| json!({ "commands": rows, "exit_codes": EXIT_CODES }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_snapshot_is_sorted_and_every_exit_code_row_names_a_command() {
        let names: Vec<&str> = commands().iter().map(|row| row.command.as_str()).collect();
        assert!(names.is_sorted(), "sorted by command");
        assert!(names.contains(&"completions"));
        for (command, codes) in COMMAND_EXIT_CODES {
            assert!(names.contains(command), "{command} is no regia command");
            assert!(codes.is_sorted_by_key(|row| row.code), "{command}");
            // 0 is a good answer and 2 covers a refused command line for every command.
            assert_eq!(codes[0].code, exit_code::SUCCESS, "{command}");
            assert!(codes.iter().any(|row| row.code == exit_code::USAGE), "{command}");
        }
        assert!(COMMAND_EXIT_CODES.is_sorted_by_key(|(command, _)| *command));
    }

    #[test]
    fn a_command_takes_the_codes_of_the_nearest_row() {
        assert_eq!(exit_codes("package"), EXIT_CODES);
        assert_eq!(exit_codes("package parity")[1].name, "difference");
        assert_eq!(exit_codes("logs triage")[2].name, "refused");
        // A shared first word is not a parent: `log` is another command than `logs`.
        assert_eq!(exit_codes("log"), EXIT_CODES);
    }

    #[test]
    fn describe_answers_the_list_one_command_and_nothing_for_an_unknown_one() {
        let list = describe(None).expect("list");
        assert_eq!(list["commands"].as_array().map(Vec::len), Some(commands().len()));
        assert_eq!(list["exit_codes"][2]["name"], "usage");
        let logs = describe(Some(" logs  ")).expect("logs");
        let rows = logs["commands"].as_array().expect("rows");
        assert!(rows.len() > 1, "the commands below `logs` too");
        assert!(
            rows.iter()
                .all(|row| row["command"].as_str().is_some_and(|name| within(name, "logs")))
        );
        for unknown in ["", " ", "log s", "--json", "warp"] {
            assert!(describe(Some(unknown)).is_none(), "{unknown:?}");
        }
    }
}
