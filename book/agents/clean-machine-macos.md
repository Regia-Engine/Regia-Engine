# A clean Mac, from the book (agents)

`scripts/clean-machine-macos-agent.sh` (ADR-12491) checks that the book alone gets an agent from a Mac user
with no Rust and no engine tools to an unsigned macOS `.app` of a new project. It does what an agent with a
shell does after reading [Installing Regia Engine](../start/install.md) and
[Your first project](../getting-started.md). It reads the commands from the book's own code fences, runs them
in order and creates a project from a template. Then it starts the headless editor, packages the project for
macOS through the agent protocol and checks the bundle. Nothing in the script repeats a book command: a changed
fence changes the run, and a missing fence stops the run before anything is installed.

The `.app` is the one [`regia package --platform macos`](../user-guide/macos.md#package-a-game) writes: arm64
only, ad-hoc signed (`codesign --sign -`) and not notarized. The script never signs with an identity and never
notarizes. It checks that the bundle carries no team and no stapled ticket.

The [game-developer walkthrough](walkthrough.md) rehearses the same pages on a machine that already has Rust.

A person runs the same steps by hand from [A clean Mac, from the book (a person)](../start/clean-machine-macos-person.md),
a checklist keyed row by row to this script's `--dry-run` plan (ADR-12529).

## Running it

On an Apple Silicon Mac with macOS 13 or later and the Xcode command-line tools installed:

```sh
regia engine package --out dist             # in the engine checkout; then make the archive
tar -czf regia-engine-0.9.0.tar.gz -C dist regia-engine-0.9.0
scripts/clean-machine-macos-agent.sh --home ~/clean-mac --archive regia-engine-0.9.0.tar.gz --out clean-run
```

`--home` is an empty folder that becomes the clean user's home. The script restarts itself under `env -i` with
that `HOME`, `PATH=/usr/bin:/bin:/usr/sbin:/sbin` and `TMPDIR=$HOME/tmp`, and nothing else is inherited. A Mac
user that already has rustup, Homebrew or an engine build therefore runs the book as a new account would:
`CARGO_HOME`, `RUSTUP_HOME`, Homebrew's `PATH` and the old `~/.cargo` are out of reach. rustup, the toolchain,
the engine build and the project all land under `--home`. Delete that folder afterward.

The run holds `caffeinate -s -i -w <its pid>` for its whole life, so the Mac does not sleep during the builds.
The assertion ends when the run ends.

`--dry-run` prints the plan on any host, Linux included, and installs nothing. The plan lists the book's
commands in the order they run.

## What it runs

| Step | Source | Command |
|---|---|---|
| host | the script | Refuses a real run unless the machine is an Apple Silicon Mac, `--home` is empty, and the disk has at least `--min-free-gb` free. Records the host: short host name, model, chip, memory, macOS version and build. |
| 0 | the script | In the clean environment, refuses `cargo`, `rustc`, `rustup`, `regia`, `regia-editor` or `brew` on `PATH`, `~/.cargo` and `~/.rustup` (`--allow-dirty` runs anyway). Without the Xcode command-line tools (`xcode-select -p`) it stops. |
| book | the archive | The book is read from the archive (`regia-engine-<version>/book`) before anything is installed. |
| 1 | install.md § 0, `sh,walkthrough=install` | `tar -xzf` and `cd` into the engine folder, `<version>` taken from the archive name. The archive is first copied to `~/Downloads`. |
| 2 | install.md § 1, `sh,clean-machine=rustup` | rustup's installer, then `. "$HOME/.cargo/env"`. |
| 3 | install.md § 2, `sh,clean-machine=macos-tools` | `xcode-select --install` (see below), `rustup target add aarch64-apple-darwin`. |
| 4 | install.md § 3, `sh,walkthrough=install` | `cargo build --release -p regia_cli -p regia_editor` and the `PATH` line. |
| 5 | install.md § 3, `sh,walkthrough=verify` | `regia engine verify .` |
| 6 | install.md § 4, `sh,clean-machine=macos-doctor` | `regia doctor --platform macos` |
| 7 | getting-started.md § 1, `sh,walkthrough=new,template=<id>` | `regia new` in the home folder. |
| 8 | [Cook and package](cook-package.md), [Safety](safety.md) | Grants `build` in the project's `.regia/agent.toml`. |
| 9 | [Headless editor](headless-editor.md) | `regia editor --headless --project`, waiting on the ready line. |
| 10 | [Cook and package](cook-package.md), [Jobs](jobs.md) | `agent.package` with `{"platform": "macos", "profile": P, "confirm": true}`, then `agent.job_status` with the answer's `next` until the job is finished; the result must be `ok`. |
| 11 | [macOS](../user-guide/macos.md) | The bundle under `dist/macos`: `Info.plist`'s executable is arm64 only (`lipo -archs`), `codesign --verify --strict` passes, `codesign -dv` says `Signature=adhoc` with no `TeamIdentifier`, and there is no stapled ticket. The `spctl --assess` verdict is recorded, not judged: an app that is not notarized is rejected. |
| 12 | [Headless editor](headless-editor.md) | `agent.shutdown` and the editor's exit line. |

`xcode-select --install` opens a dialog that only a person at the Mac can approve, so an unattended run cannot
start it. The tools must be installed before the run. The run then replaces that one line with `xcode-select -p`
and logs it next to the book's line, and the tools' folder goes into the report.

## Options

| Option | Meaning |
|---|---|
| `--home DIR` | The clean user's home: an empty folder (required). |
| `--archive FILE` | The engine archive, named `regia-engine-<version>.tar.gz` (required). |
| `--template ID` | The project template (default `first_person`); the book must have its `regia new` fence. |
| `--profile NAME` | The package profile (default `dev`). `shipping` builds with fat LTO and one codegen unit, so it takes much longer. |
| `--book DIR` | Read the book from `DIR` (dry runs default to the book next to the script). |
| `--out DIR` | Output folder (default `./clean-machine-out`). |
| `--min-free-gb N` | Free space the home folder's disk must have at the start (default 40). |
| `--editor-timeout S`, `--package-timeout S` | Upper bounds on the editor's ready line (600) and the package job (7200). They stop a stuck run. The run's timings are recorded, never asserted. |
| `--allow-dirty`, `--dry-run` | Run with tools present or a non-empty home; print the plan. |

## Output

The output folder holds these files:

- `clean-machine.log`: every command and its output.
- `clean-machine.json`: the report.
- `editor.out` and `editor.err`: the editor's ready and exit lines.
- `package-job.log`: every `agent.job_status` answer.
- `codesign.txt`: the bundle's `codesign -dv` lines.

`clean-machine.json` has this shape:

```text
{ schema: 1, ok, failure, template, profile, version,
  host: { name, model, chip, memory_bytes, os, arch }, xcode_tools, pre_state, caffeinate,
  project, package_job, artifact,
  app: { path, arch, signature, team, notarized, gatekeeper },
  editor_exit, steps: [{ step, command, status, seconds }] }
```

## Exit status and errors

The script exits 0 when every step passed, 1 when one failed and 2 for usage. Each error starts a line on stderr
with its code:

| Code | When |
|---|---|
| `clean_machine_usage` | A bad or missing option; the archive is not named `regia-engine-<version>.tar.gz`. |
| `clean_machine_needs_macos` | A real run on anything but an Apple Silicon Mac. |
| `clean_machine_archive_missing` | The archive is not there. |
| `clean_machine_not_clean` | A non-empty `--home`, or Rust or engine tools in the clean environment. |
| `clean_machine_disk_low` | The home folder's disk has less than `--min-free-gb` free. |
| `clean_machine_xcode_missing` | No Xcode command-line tools: run `xcode-select --install` at the Mac, approve the dialog, run again. |
| `clean_machine_book_fence_missing` | The book has no fence the run needs (or the archive has no book). |
| `clean_machine_step_failed` | A book command failed; the log has its output. `regia doctor` failures are reported at the end, after the rest has run. |
| `clean_machine_editor_not_ready` | The editor exited, or printed no ready line in `--editor-timeout` seconds. |
| `clean_machine_package_failed` | `agent.package` was refused or did not finish `done` with `ok: true`. |
| `clean_machine_package_timeout` | The package job ran past `--package-timeout`; the script cancels it. |
| `clean_machine_app_missing` | No `.app` under `dist/macos`, no executable in it, an executable that is not arm64 only, or a signature `codesign --verify` rejects. |
| `clean_machine_app_signed` | The bundle carries a team, a signature other than the ad-hoc one, or a stapled ticket. |

## Tests

```sh
cargo test -p regia_cli --test clean_machine_macos_agent_script
```

The test runs on any host. It checks these things:

- `sh -n` parses the script.
- The dry-run plan holds the book's commands in order and ends in `agent.package` for macOS and the
  unsigned-app checks, and `--profile` reaches the package call.
- A changed book fence changes the plan. A removed `macos-tools` or `macos-doctor` fence is refused with
  `clean_machine_book_fence_missing`.
- Usage errors use the codes above, and a real run off an Apple Silicon Mac is refused with
  `clean_machine_needs_macos` before it creates anything.
- The script names no notarization or signing-identity tool.
- The script holds no secret (keys, tokens, private-key headers, e-mail addresses, IP addresses) and no
  absolute owner path.

The run on a Mac is the acceptance, and its record is in the release notes.
