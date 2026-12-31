# Command-line conventions

What a script or an agent can rely on when it runs `regia` (ADR-16920).

## Exit codes

| Code | Name | Meaning |
|---|---|---|
| 0 | `success` | The command did what it was asked. `--help` and `--version` also exit 0 |
| 1 | `failure` | The command ran and failed; stderr has a line that starts with `error:` |
| 2 | `usage` | The command line was refused: an unknown command or flag, a missing or a bad value. Nothing ran |

A refused command line writes its message to stderr and nothing to stdout. An unknown flag is never ignored.

These commands use the codes for more:

| Command | Codes |
|---|---|
| `regia audio`, `regia input` | 0 no finding, 1 findings, 2 a bad argument or an unreadable file |
| `regia bake-gi` | 2 also: `--from-scene --check` found the description stale |
| `regia bench` | 2 also: an unknown, missing or restricted scene |
| `regia contact-sheet` | 0 written, 2 every refusal |
| `regia doctor` | 0 ready, 1 a check failed, 2 usage, 3 a check could not run |
| `regia licence` | 1 not found or unreadable, 3 a person has to answer |
| `regia logs` | 1 `perf-gate` missed its limits or `rss-trend` found a leak, 2 bad input |
| `regia package parity` | 0 equal, 1 a difference, 2 a run or image that cannot be read |
| `regia prepare` | 2 also: `--check` found that a prepare is needed |
| `regia release` | 1 `verify` or `evidence check` found problems, 2 an input was refused |
| `regia render` | 1 no app or a failed call, 2 refused, 3 the job failed, 4 cancelled |
| `regia setup` | 1 a step failed, 3 a step only the user can run is left |
| `regia terrain overview-bake` | 2 also: the map cannot be used |
| `regia test` | 1 a test failed, 2 aborted or undecided, 3 no test matched, 4 the tests could not run |

`regia editor` ends with the editor's own exit code.

## Agent method

`cli.commands { command? }` (tool `cli_commands`, read-only, editor host) answers the same as data. It runs nothing.

```json
{"method": "cli.commands", "params": {}}
{"method": "cli.commands", "params": {"command": "logs triage"}}
```

- Without `command`: `commands` is an array of names, such as `package` and `logs triage`.
- With `command`: `commands` is an array of `{command, usage, flags, exit_codes}`, one for that command and one for
  each command below it. `flags` holds the long names; `--help` is left out.
- `exit_codes` is always the general table: `{code, name, meaning}`.

Error: `cli_command_unknown` when `regia` has no such command. Pass the words after `regia`, without flags.

```text
cli.commands {"command": "<words>"}
```

## Shell completions

`regia completions <SHELL>` prints a completion script for `bash`, `zsh`, `fish`, `powershell` or `elvish`:

```bash
regia completions bash > ~/.local/share/bash-completion/completions/regia
regia completions zsh > ~/.zfunc/_regia
regia completions fish > ~/.config/fish/completions/regia.fish
```

In PowerShell, add the script to the profile: `regia completions powershell >> $PROFILE`. The script is made from the
parser, so make it again after an engine update.

## Add a command

A command writes through the `println!` and `eprintln!` of `regia_project_upgrade::console` and returns its exit code. The tests
then run it in-process with captured output. A new command needs:

1. a row in the `CALLS` table of `crates/regia_cli/src/conventions_tests.rs`: one real call and its exit code;
2. a new snapshot: `REGIA_BLESS=1 cargo test -p regia_cli --bin regia the_command_reference_is_the_live_parser`;
3. a row in `COMMAND_EXIT_CODES` (`crates/regia_project_upgrade/src/cli_reference.rs`) and in the table above when its
   codes mean more than the general ones.
