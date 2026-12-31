// SPDX-License-Identifier: MPL-2.0
//! `regia completions <shell>`: the shell's completion script, generated from the command line itself
//! (`docs/specs/21-tooling-and-packaging.md` § 11, ADR-16920).

use std::io::Write as _;

use anyhow::{Context, Result};
use clap::Args;
use clap_complete::Shell;

/// Arguments of `regia completions`.
#[derive(Debug, Args)]
#[command(after_help = "\
Examples:
    regia completions bash > ~/.local/share/bash-completion/completions/regia
    regia completions zsh > ~/.zfunc/_regia
    regia completions fish > ~/.config/fish/completions/regia.fish
    regia completions powershell >> $PROFILE

Exit codes:
    0  printed the script
    1  stdout could not be written
    2  no shell, or an unknown one
")]
pub struct CompletionsArgs {
    /// The shell to print the script for.
    #[arg(value_enum)]
    pub shell: Shell,
}

/// Every command of `regia` for a reader: `command`, the parser's own tree, plus `package parity`,
/// which reads its own arguments before the parser (ADR-8428).
pub fn tree(command: clap::Command) -> clap::Command {
    command.mut_subcommand("package", |package| {
        package.subcommand(super::package_parity::reference())
    })
}

/// The completion script of `shell` for `command`.
pub fn script(shell: Shell, command: clap::Command) -> Vec<u8> {
    let mut command = tree(command);
    let mut script = Vec::new();
    // `generate` panics when its writer fails: it writes to memory, never to stdout.
    clap_complete::generate(shell, &mut command, "regia", &mut script);
    if shell == Shell::Fish {
        let mut lines = String::new();
        fish_deep_flags(&command, &mut Vec::new(), &mut lines);
        script.extend_from_slice(lines.as_bytes());
    }
    script
}

/// Adds to `lines` the flags of every command three or more words deep (`regia engine chunk cut`):
/// `clap_complete`'s fish generator stops at two words. `path` holds the words above `command`.
fn fish_deep_flags<'a>(command: &'a clap::Command, path: &mut Vec<&'a str>, lines: &mut String) {
    if let [first, rest @ ..] = path.as_slice()
        && rest.len() >= 2
    {
        let mut when = format!("__fish_regia_using_subcommand {first}");
        for word in rest {
            when.push_str("; and __fish_seen_subcommand_from ");
            when.push_str(word);
        }
        for arg in command.get_arguments() {
            if arg.is_positional() || arg.is_hide_set() {
                continue;
            }
            lines.push_str(&format!("complete -c regia -n \"{when}\""));
            if let Some(short) = arg.get_short() {
                lines.push_str(&format!(" -s {short}"));
            }
            if let Some(long) = arg.get_long() {
                lines.push_str(&format!(" -l {long}"));
            }
            if let Some(help) = arg.get_help() {
                lines.push_str(&format!(" -d '{}'", fish_quoted(&help.to_string())));
            }
            if arg.get_action().takes_values() {
                lines.push_str(" -r");
                let values: Vec<String> = arg
                    .get_possible_values()
                    .iter()
                    .filter(|value| !value.is_hide_set())
                    .map(|value| fish_quoted(value.get_name()))
                    .collect();
                if !values.is_empty() {
                    lines.push_str(&format!(" -f -a '{}'", values.join(" ")));
                }
            }
            lines.push('\n');
        }
    }
    for sub in command.get_subcommands() {
        // `help` repeats the whole tree and takes no flags.
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        path.push(sub.get_name());
        fish_deep_flags(sub, path, lines);
        path.pop();
    }
}

/// `text` for the inside of a single-quoted fish string, on one line.
fn fish_quoted(text: &str) -> String {
    text.replace('\\', "\\\\").replace('\'', "\\'").replace('\n', " ")
}

/// Runs `regia completions`; `command` is the whole command line.
///
/// # Errors
///
/// Stdout could not be written.
pub fn run(args: &CompletionsArgs, command: clap::Command) -> Result<()> {
    let mut out = regia_cli::console::stdout();
    out.write_all(&script(args.shell, command))
        .and_then(|()| out.flush())
        .context("writing the completion script")
}
