# A clean Linux machine, from the book (agents)

`scripts/clean-machine-linux-agent.sh` (ADR-12415) is the check that the book alone gets an agent from an
empty Linux machine to a project built in the editor. It does what an agent with a shell does after reading
[Installing Regia Engine](../start/install.md) and [Your first project](../getting-started.md): it reads the
commands out of the book's own code fences, runs them in order, creates a project from a template, starts the
headless editor and builds the project through the agent protocol. Nothing in the script repeats a book
command: a changed fence changes the run, and a missing fence stops it before anything is installed.

The [game-developer walkthrough](walkthrough.md) rehearses the same pages on a machine that already has
Rust. This script is the other half: a machine with nothing on it.

## Running it

In a fresh container (the usual way; Podman or Docker):

```sh
regia engine package --out dist             # in the engine checkout; then make the archive
tar -czf regia-engine-0.9.0.tar.gz -C dist regia-engine-0.9.0
scripts/clean-machine-linux-agent.sh --container debian:bookworm \
    --archive regia-engine-0.9.0.tar.gz --cpus 16 --memory 48g --out clean-run
```

On a fresh VM or a new user account that has no Rust and no engine tools (the account needs `sudo`
without a password prompt, because the run is unattended):

```sh
scripts/clean-machine-linux-agent.sh --here --archive ~/Downloads/regia-engine-0.9.0.tar.gz
```

`--dry-run` prints the plan, the book's commands in the order they run, on any host and installs nothing.

## What it runs

| Step | Source | Command |
|---|---|---|
| 0 | the script | Refuses a machine that already has `cargo`, `rustc`, `rustup`, `regia`, `regia-editor`, `~/.cargo` or `~/.rustup` (`--allow-dirty` runs anyway). |
| prep | the script, containers only | `apt-get update` and `curl`, `ca-certificates` (a container image lacks the package lists and tools a desktop install has). |
| book | the archive | The book is read from the archive (`regia-engine-<version>/book`) before anything is installed. |
| 1 | install.md § 0, `sh,walkthrough=install` | `tar -xzf` and `cd` into the engine folder, `<version>` taken from the archive name. |
| 2 | install.md § 1, `sh,clean-machine=rustup` | rustup's installer, then `. "$HOME/.cargo/env"`. |
| 3 | install.md § 2, the `Distribution` table | The row for the machine's distribution (`/etc/os-release`). |
| 4 | install.md § 3, `sh,walkthrough=install` | `cargo build --release -p regia_cli -p regia_editor` and the `PATH` line. |
| 5 | install.md § 3, `sh,walkthrough=verify` | `regia engine verify .` |
| 6 | install.md § 4, `sh,walkthrough=doctor` | `regia doctor --platform linux` |
| 7 | getting-started.md § 1, `sh,walkthrough=new,template=<id>` | `regia new` in the home folder. |
| 8 | [Code](code.md), [Safety](safety.md) | Grants `build` in the project's `.regia/agent.toml`. |
| 9 | [Headless editor](headless-editor.md) | `regia editor --headless --project`, waiting on the ready line. |
| 10 | [Code](code.md), [Jobs](jobs.md) | `agent.build_game`, then `agent.job_status` with the answer's `next` until the job is finished; the result must be `ok`. `regia new` has fetched the project's crates, so the default offline build is expected to pass; if it fails, the run builds once more with `"offline": false`. |
| 11 | [Headless editor](headless-editor.md) | `agent.shutdown` and the editor's exit line. |

Two changes make a book line run unattended, and the log shows the book's line next to the one that ran:
`sudo` is dropped when the run is already root, and the package manager gets its assume-yes flag (`apt install
-y`, `dnf install -y`, `pacman -S --noconfirm`). Starting the run is the approval a person gives at the prompt.

## Options

| Option | Meaning |
|---|---|
| `--container IMAGE` | Run in a fresh container of `IMAGE` (`debian:bookworm`, `ubuntu:24.04`, `fedora:41`, `archlinux:latest`). |
| `--here` | This machine is the clean machine. |
| `--archive FILE` | The engine archive, named `regia-engine-<version>.tar.gz`. |
| `--template ID` | The project template (default `first_person`); the book must have its `regia new` fence. |
| `--profile NAME` | The cargo profile `agent.build_game` builds (default `debug`). |
| `--distro NAME` | `debian`, `fedora` or `arch`: the package-table row (default: from `/etc/os-release` or the image name). |
| `--book DIR` | Read the book from `DIR` (dry runs default to the book next to the script). |
| `--out DIR` | Output folder (default `./clean-machine-out`). |
| `--runtime`, `--cpus`, `--cpuset`, `--memory`, `--home DIR` | Container runtime and caps; `--home` mounts an empty host folder as the container's home. Rootless Podman often lacks the `cpuset` cgroup controller and refuses `--cpuset`; start the script under `taskset -c LIST` instead, because the container inherits the CPU affinity. |
| `--editor-timeout S`, `--build-timeout S` | Upper bounds on the editor's ready line (600) and the build job (7200). They stop a stuck run; the run's timings are recorded, never asserted. |
| `--keep`, `--allow-dirty`, `--dry-run` | Keep the container; run on a machine with tools; print the plan. |

## Output

With rootless Podman, `tar` run as the container's root keeps the archive's owner ids. Those land on sub-ids
that the host user cannot remove, so after the run the script hands the output folder and `--home` back with
`podman unshare chown -R 0:0`. Files left by a stopped run can be removed with `podman unshare rm -rf DIR`.

The output folder holds `clean-machine.log` (every command and its output), `clean-machine.json`, `editor.out`
and `editor.err` (the editor's ready and exit lines), and `build-job.log` (every `agent.job_status` answer).
`clean-machine.json` is `{ schema: 1, ok, failure, distro, template, profile, version, os, pre_state, project,
build_job, build_offline_retry, editor_exit, steps: [{ step, command, status, seconds }] }`.

## Exit status and errors

The script exits 0 when every step passed, 1 when one failed and 2 for usage. Each error starts a line on stderr
with its code:

| Code | When |
|---|---|
| `clean_machine_usage` | A bad or missing option; the archive is not named `regia-engine-<version>.tar.gz`. |
| `clean_machine_archive_missing` | The archive is not there. |
| `clean_machine_not_clean` | `--here` on a machine that has Rust or engine tools, or a non-empty `--home`. |
| `clean_machine_book_fence_missing` | The book has no fence the run needs (or the archive has no book). |
| `clean_machine_book_row_missing` | The install page's package table has no row for the distribution. |
| `clean_machine_unsupported_distro` | `/etc/os-release` names no Debian, Ubuntu, Fedora or Arch system and no `--distro` was given. |
| `clean_machine_runtime_missing` | Neither the chosen container runtime nor a default one is installed. |
| `clean_machine_step_failed` | A book command failed; the log has its output. `regia doctor` failures are reported at the end, after the rest has run. |
| `clean_machine_editor_not_ready` | The editor exited, or printed no ready line in `--editor-timeout` seconds. |
| `clean_machine_build_failed` | `agent.build_game` did not finish `done` with `ok: true`, offline or online. |
| `clean_machine_build_timeout` | The build job ran past `--build-timeout`; the script cancels it. |

## Tests

```sh
cargo test -p regia_cli --test clean_machine_linux_agent_script
```

The test parses the script with `sh -n`, checks that the dry-run plan holds the book's commands in order, that
a changed book fence changes the plan and a removed one is refused with `clean_machine_book_fence_missing`,
that the container plan carries its caps and reruns the script inside, that usage errors use the codes above,
and that the script holds no secret (keys, tokens, private-key headers, e-mail addresses, IP addresses) and no
absolute owner path. The container run itself is the acceptance; its record is in the release notes.

The engine's release build does not fetch every crate a new project resolves, so `regia new` runs `cargo fetch` in
the project. Expect `build_offline_retry: false` in `clean-machine.json`; `true` means that fetch failed or was
skipped (`--no-fetch`), and the log of step 7 has its warning.
